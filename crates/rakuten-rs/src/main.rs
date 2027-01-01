//! CLI front-end for the `rakuten-drive` core: intake share links, resolve and
//! download them, report results with meaningful exit codes.

use std::collections::HashSet;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use rakuten_drive::api::{ApiClient, ApiError, OUTAGE_PREFIX};
use rakuten_drive::config::Config;
use rakuten_drive::extract::ExtractError;
use rakuten_drive::fetch::{FetchError, FetchOptions, Fetcher, Outcome};
use rakuten_drive::stream::{self, EntryOutcome, ZipStreamError};

/// Exit codes (distinct per error class); a batch returns the max across links.
mod exit {
    pub const OK: u8 = 0;
    pub const INCOMPLETE: u8 = 1;
    pub const USAGE: u8 = 2;
    pub const INVALID: u8 = 3;
    pub const EXPIRED: u8 = 4;
    pub const PROTECTED: u8 = 5;
    pub const NETWORK: u8 = 6;
}

#[derive(Parser)]
#[command(
    name = "rakuten-rs",
    version = rakuten_drive::VERSION_WITH_DISCLAIMER,
    about = "Unofficial CLI for downloading public Rakuten Drive share links",
    after_help = rakuten_drive::DISCLAIMER,
)]
struct Cli {
    /// Share links (full URL or bare code). If none, read --links-file or stdin.
    links: Vec<String>,

    /// Output directory (defaults to configured target_dir, else ".").
    #[arg(long)]
    out: Option<PathBuf>,

    /// Zip mode: bare --zip saves the raw .zip; --zip=extract unzips as it downloads.
    #[arg(long, value_enum, num_args(0..=1), default_missing_value = "raw")]
    zip: Option<ZipMode>,

    /// Concurrent files per transfer (per-file mode).
    #[arg(long, default_value_t = 8)]
    concurrency: usize,

    /// Retry attempts per file after the first try (per-file mode).
    #[arg(long, default_value_t = 3)]
    retries: u32,

    /// Restart attempts for --zip=extract after the first try.
    #[arg(long, default_value_t = 2)]
    zip_retries: u32,

    /// Resume: leave files already on disk at the expected size untouched.
    #[arg(long)]
    skip_existing: bool,

    /// Read links from a file (one per line).
    #[arg(long)]
    links_file: Option<PathBuf>,

    /// Silence progress output.
    #[arg(long)]
    quiet: bool,

    /// Print a machine-readable JSON report to stdout (implies --quiet).
    #[arg(long)]
    json: bool,
}

impl Cli {
    /// Human progress goes to stderr only when not quiet and not in JSON mode
    /// (stdout must stay pure JSON for scripting).
    fn verbose(&self) -> bool {
        !self.quiet && !self.json
    }

    /// Resolve effective output directory: `--out` > layered config > `.`.
    fn resolve_out(&self, config: &Config) -> PathBuf {
        self.out
            .clone()
            .or_else(|| config.target_dir())
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum ZipMode {
    Raw,
    Extract,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    let links = match gather_links(&cli) {
        Ok(l) if !l.is_empty() => l,
        Ok(_) => {
            eprintln!("no links provided (pass links, --links-file, or pipe via stdin)");
            return ExitCode::from(exit::USAGE);
        }
        Err(e) => {
            eprintln!("error reading links: {e}");
            return ExitCode::from(exit::USAGE);
        }
    };

    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("warning: ignoring invalid config ({e})");
            Config::default()
        }
    };
    let out_dir = cli.resolve_out(&config);

    let api = ApiClient::new();
    let fetcher = Fetcher::new(
        api.clone(),
        FetchOptions {
            concurrency: cli.concurrency,
            retries: cli.retries,
            zip_retries: cli.zip_retries,
            skip_existing: cli.skip_existing,
            ..Default::default()
        },
    );

    let mut worst = exit::OK;
    let mut details = Vec::new();
    for link in &links {
        let (code, detail) = process_link(&api, &fetcher, link, &cli, &out_dir).await;
        worst = worst.max(code);
        if cli.json {
            details.push(serde_json::json!({ "link": link, "exit": code, "detail": detail }));
        }
    }
    if cli.json {
        let report = serde_json::json!({ "exit": worst, "results": details });
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("report is valid JSON")
        );
    }
    ExitCode::from(worst)
}

/// Collect links from positional args + --links-file, else stdin (when piped).
/// Dedupes preserving order.
fn gather_links(cli: &Cli) -> std::io::Result<Vec<String>> {
    let mut links: Vec<String> = cli.links.clone();
    if let Some(path) = &cli.links_file {
        let content = std::fs::read_to_string(path)?;
        links.extend(clean_lines(&content));
    }
    if links.is_empty() && !std::io::stdin().is_terminal() {
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        links.extend(clean_lines(&input));
    }
    let mut seen = HashSet::new();
    links.retain(|l| seen.insert(l.clone()));
    Ok(links)
}

fn clean_lines(s: &str) -> impl Iterator<Item = String> + '_ {
    s.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

/// Resolve + download one link; returns its exit code and a JSON detail object
/// (consumed by --json).
async fn process_link(
    api: &ApiClient,
    fetcher: &Fetcher,
    link: &str,
    cli: &Cli,
    out_dir: &std::path::Path,
) -> (u8, serde_json::Value) {
    let verbose = cli.verbose();
    if verbose {
        eprintln!("resolving {link}");
    }
    let meta = match api.resolve_meta(link).await {
        Ok(m) => m,
        Err(e) => {
            if verbose {
                eprintln!("  {link}: {e}");
            }
            return (
                api_error_code(&e),
                serde_json::json!({ "error": e.to_string() }),
            );
        }
    };

    match cli.zip {
        Some(ZipMode::Raw) => match fetcher.fetch_zip(&meta, out_dir).await {
            Ok(path) => {
                if verbose {
                    eprintln!("  saved {}", path.display());
                }
                (
                    exit::OK,
                    serde_json::json!({ "zip": path.display().to_string() }),
                )
            }
            Err(e) => {
                if verbose {
                    eprintln!("  {link}: {e}");
                }
                (
                    fetch_error_code(&e),
                    serde_json::json!({ "error": e.to_string() }),
                )
            }
        },
        Some(ZipMode::Extract) => {
            // Unzip-as-we-go: entries land in <out>/<code>/ as the bytes arrive; no temp
            // archive. A dropped stream restarts (see `FetchOptions::zip_retries`), skipping
            // the entries the dead pass already placed.
            let dest = out_dir.join(&meta.code);
            let verbose = cli.verbose();
            // `--skip-existing` also bridges *between* runs: the transfer's own file list
            // says which entries are already on disk at full size.
            let resume = if cli.skip_existing {
                match api.list_all_files(&meta).await {
                    Ok(files) => stream::ResumeIndex::from_files(&files),
                    Err(e) => {
                        if verbose {
                            eprintln!("  warning: cannot list files for resume ({e}); extracting everything");
                        }
                        stream::ResumeIndex::new()
                    }
                }
            } else {
                stream::ResumeIndex::new()
            };
            if verbose && !resume.is_empty() {
                eprintln!("  resuming: {} file(s) already on disk", resume.len());
            }
            let result = stream::extract_zip_stream_with(
                fetcher,
                &meta,
                &dest,
                Box::new(move |ev| {
                    if !verbose {
                        return;
                    }
                    match ev.outcome {
                        EntryOutcome::Extracted => eprintln!("  ok {}", ev.name),
                        EntryOutcome::Unchanged => eprintln!("  kept {}", ev.name),
                        EntryOutcome::Renamed => eprintln!("  renamed {}", ev.name),
                        EntryOutcome::Deduped => eprintln!("  deduped {}", ev.name),
                        EntryOutcome::CrcFailed => eprintln!("  CRC-FAILED {}", ev.name),
                        EntryOutcome::SkippedUnsafe => eprintln!("  UNSAFE {}", ev.name),
                        EntryOutcome::Directory => {}
                    }
                }),
                |_| {},
                resume,
            )
            .await;
            match result {
                Ok(r) => {
                    let cc = r.check_against(&meta);
                    if verbose {
                        if r.unchanged > 0 {
                            eprintln!(
                                "  extracted {} ({} kept, {} deduped, {} renamed, {} crc-failed)",
                                r.extracted,
                                r.unchanged,
                                r.deduped,
                                r.renamed,
                                r.crc_failed.len()
                            );
                        } else {
                            eprintln!(
                                "  extracted {} ({} deduped, {} renamed, {} crc-failed)",
                                r.extracted,
                                r.deduped,
                                r.renamed,
                                r.crc_failed.len()
                            );
                        }
                        if !r.central_directory_ok {
                            eprintln!("  warning: central directory disagrees with the stream");
                        }
                        if !cc.ok() {
                            eprintln!(
                                "  warning: expected {} files / {} bytes, got {} / {}",
                                cc.expected_files,
                                cc.expected_bytes,
                                cc.actual_files,
                                cc.actual_bytes
                            );
                        }
                    }
                    // A count/byte mismatch warns but does not fail the job.
                    let ok = r.crc_failed.is_empty() && r.central_directory_ok;
                    let mut detail = serde_json::to_value(&r).unwrap_or(serde_json::Value::Null);
                    if let Some(obj) = detail.as_object_mut() {
                        obj.insert(
                            "count_check".into(),
                            serde_json::to_value(cc).unwrap_or(serde_json::Value::Null),
                        );
                        if !cc.ok() {
                            obj.insert(
                                "warning".into(),
                                serde_json::json!(format!(
                                    "expected {} files / {} bytes, got {} / {}",
                                    cc.expected_files,
                                    cc.expected_bytes,
                                    cc.actual_files,
                                    cc.actual_bytes
                                )),
                            );
                        }
                    }
                    (if ok { exit::OK } else { exit::INCOMPLETE }, detail)
                }
                Err(e) => {
                    if verbose {
                        eprintln!("  {link}: {e}");
                    }
                    (
                        zip_stream_error_code(&e),
                        serde_json::json!({ "error": e.to_string() }),
                    )
                }
            }
        }
        None => {
            let files = match api.list_all_files(&meta).await {
                Ok(f) => f,
                Err(e) => {
                    if verbose {
                        eprintln!("  {link}: {e}");
                    }
                    return (
                        api_error_code(&e),
                        serde_json::json!({ "error": e.to_string() }),
                    );
                }
            };
            let dest = out_dir.join(&meta.code);
            // During a service outage every file fails the same way; one message plus a
            // count beats a thousand identical lines.
            let outage_lines = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let report = fetcher
                .fetch_transfer_with_progress(&meta, &files, &dest, move |r| {
                    if !verbose {
                        return;
                    }
                    match &r.outcome {
                        Outcome::Ok { .. } => eprintln!("  ok {}", r.path),
                        Outcome::Skipped { .. } => eprintln!("  skipped {}", r.path),
                        Outcome::Failed { error } => {
                            if error.contains(OUTAGE_PREFIX) {
                                let shown =
                                    outage_lines.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if shown < 3 {
                                    eprintln!("  FAILED {}: {error}", r.path);
                                }
                                if shown == 3 {
                                    eprintln!(
                                        "  … further files failing the same way (service outage)"
                                    );
                                }
                            } else {
                                eprintln!("  FAILED {}: {error}", r.path);
                            }
                        }
                    }
                })
                .await;
            if verbose {
                if report.skipped() > 0 {
                    eprintln!(
                        "  {} ok, {} skipped, {} failed",
                        report.succeeded(),
                        report.skipped(),
                        report.failed()
                    );
                } else {
                    eprintln!("  {} ok, {} failed", report.succeeded(), report.failed());
                }
                if report.outages() > 0 {
                    eprintln!(
                        concat!(
                            "  note: {} of those failures are Rakuten Drive refusing the ",
                            "download itself (their storage layer, not this link). Nothing ",
                            "more to gain now: re-run with --skip-existing once the service ",
                            "recovers."
                        ),
                        report.outages()
                    );
                }
            }
            let failures: Vec<_> = report
                .results
                .iter()
                .filter_map(|f| match &f.outcome {
                    Outcome::Failed { error } => {
                        Some(serde_json::json!({ "path": f.path, "error": error }))
                    }
                    _ => None,
                })
                .collect();
            let code = if report.failed() == 0 {
                exit::OK
            } else if report.outages() == report.failed() {
                // Every failure was the service, not the transfer: exit 6 (network/service).
                exit::NETWORK
            } else {
                exit::INCOMPLETE
            };
            (
                code,
                serde_json::json!({
                    "succeeded": report.succeeded(),
                    "skipped": report.skipped(),
                    "failed": report.failed(),
                    "outages": report.outages(),
                    "out_dir": dest.display().to_string(),
                    "failures": failures,
                }),
            )
        }
    }
}

fn api_error_code(e: &ApiError) -> u8 {
    match e {
        ApiError::InvalidKey => exit::INVALID,
        ApiError::Expired => exit::EXPIRED,
        ApiError::PasswordProtected => exit::PROTECTED,
        ApiError::Network(_) => exit::NETWORK,
        // Their service refusing us is a service condition, not an incomplete file: exit 6
        // so a script can distinguish "retry later" from "something about this link".
        ApiError::UpstreamDenied(_) | ApiError::OutageBackoff(..) => exit::NETWORK,
        ApiError::Unexpected(_) => exit::INCOMPLETE,
    }
}

fn fetch_error_code(e: &FetchError) -> u8 {
    match e {
        FetchError::Api(a) => api_error_code(a),
        FetchError::Network(_) => exit::NETWORK,
        FetchError::Io(_)
        | FetchError::SizeMismatch { .. }
        | FetchError::HttpStatus(_)
        | FetchError::InvalidPath(_) => exit::INCOMPLETE,
    }
}

fn zip_stream_error_code(e: &ZipStreamError) -> u8 {
    match e {
        ZipStreamError::Fetch(f) => fetch_error_code(f),
        // The stream ended before the archive's end record: a cut download.
        ZipStreamError::Extract(ExtractError::Truncated(_)) => exit::NETWORK,
        ZipStreamError::Extract(_) => exit::INCOMPLETE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakuten_drive::api::TransferMeta;
    use wiremock::matchers::{body_partial_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CODE: &str = "TESTCODE123";

    fn meta_for(server_uri: &str, file_count: u64) -> TransferMeta {
        TransferMeta {
            code: CODE.into(),
            transfer_id: "tid".into(),
            server: server_uri.into(),
            file_count,
            file_size: 100,
            expires_at: 4_102_444_800,
            has_password: false,
            summary: None,
        }
    }

    fn file(path: &str) -> serde_json::Value {
        serde_json::json!({
            "path": path, "name": "", "size": 1, "prefix": "",
            "key": "k", "downloadable": true, "group": CODE
        })
    }

    #[test]
    fn exit_code_mapping() {
        assert_eq!(api_error_code(&ApiError::InvalidKey), exit::INVALID);
        assert_eq!(api_error_code(&ApiError::Expired), exit::EXPIRED);
        assert_eq!(
            api_error_code(&ApiError::PasswordProtected),
            exit::PROTECTED
        );
        assert_eq!(
            api_error_code(&ApiError::Unexpected("x".into())),
            exit::INCOMPLETE
        );
        // A storage refusal is a service condition: exit 6, so a script can tell "retry
        // later" from "there is something wrong with this link".
        assert_eq!(
            api_error_code(&ApiError::UpstreamDenied("view …".into())),
            exit::NETWORK
        );
        assert_eq!(
            api_error_code(&ApiError::OutageBackoff("view …".into(), 20, 60)),
            exit::NETWORK
        );
        assert_eq!(
            fetch_error_code(&FetchError::HttpStatus(500)),
            exit::INCOMPLETE
        );
        assert_eq!(
            fetch_error_code(&FetchError::SizeMismatch {
                expected: 1,
                actual: 0
            }),
            exit::INCOMPLETE
        );
        assert_eq!(
            fetch_error_code(&FetchError::Api(ApiError::Expired)),
            exit::EXPIRED
        );
    }

    #[test]
    fn zip_stream_error_codes() {
        assert_eq!(
            zip_stream_error_code(&ZipStreamError::Fetch(FetchError::HttpStatus(500))),
            exit::INCOMPLETE
        );
        assert_eq!(
            zip_stream_error_code(&ZipStreamError::Extract(ExtractError::Truncated(
                "x".into()
            ))),
            exit::NETWORK
        );
        assert_eq!(
            zip_stream_error_code(&ZipStreamError::Extract(ExtractError::UnsafePath(
                "x".into()
            ))),
            exit::INCOMPLETE
        );
    }

    #[test]
    fn zip_flag_parses() {
        let raw = Cli::parse_from(["rakuten-rs", "CODE", "--zip"]);
        assert_eq!(raw.zip, Some(ZipMode::Raw));
        let extract = Cli::parse_from(["rakuten-rs", "CODE", "--zip=extract"]);
        assert_eq!(extract.zip, Some(ZipMode::Extract));
        let none = Cli::parse_from(["rakuten-rs", "CODE"]);
        assert_eq!(none.zip, None);
    }

    #[test]
    fn json_flag_and_verbosity() {
        let plain = Cli::parse_from(["rakuten-rs", "CODE"]);
        assert!(plain.verbose());
        let quiet = Cli::parse_from(["rakuten-rs", "CODE", "--quiet"]);
        assert!(!quiet.verbose());
        // JSON mode keeps stdout pure: human progress is suppressed.
        let json = Cli::parse_from(["rakuten-rs", "CODE", "--json"]);
        assert!(json.json);
        assert!(!json.verbose());
    }

    #[tokio::test]
    async fn process_link_reports_error_detail() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/relay/query/{CODE}")))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(serde_json::json!({"error": "invalid_key"})),
            )
            .mount(&server)
            .await;
        let api = ApiClient::with_api_base(server.uri());
        let fetcher = Fetcher::new(api.clone(), FetchOptions::default());
        let cli = Cli::parse_from(["rakuten-rs", CODE, "--json"]);
        let out_dir = cli.resolve_out(&Config::default());
        let (code, detail) = process_link(&api, &fetcher, CODE, &cli, &out_dir).await;
        assert_eq!(code, exit::INVALID);
        assert!(detail["error"].as_str().unwrap().contains("invalid"));
    }

    #[test]
    fn download_tuning_flags() {
        let plain = Cli::parse_from(["rakuten-rs", "CODE"]);
        assert_eq!(plain.retries, 3);
        assert_eq!(plain.zip_retries, 2);
        assert!(!plain.skip_existing);
        let tuned = Cli::parse_from([
            "rakuten-rs",
            "CODE",
            "--retries",
            "6",
            "--zip-retries",
            "0",
            "--skip-existing",
        ]);
        assert_eq!(tuned.retries, 6);
        assert_eq!(tuned.zip_retries, 0);
        assert!(tuned.skip_existing);
    }

    #[tokio::test]
    async fn per_file_run_resumes_with_skip_existing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/relay/query/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": CODE, "transfer_id": "tid", "server": server.uri(),
                "file_count": 2, "file_size": 2, "expires_at": 4_102_444_800u64
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/v1/link/{CODE}/list")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [file("a.jpg"), file("b.jpg")]
            })))
            .mount(&server)
            .await;
        // a.jpg is already complete; only b.jpg must be minted and downloaded.
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .and(body_partial_json(serde_json::json!({ "path": "b.jpg" })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({ "url": format!("{}/dl/b.jpg", server.uri()) }),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/dl/b.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"x".to_vec()))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(CODE)).unwrap();
        std::fs::write(dir.path().join(CODE).join("a.jpg"), b"x").unwrap();
        let cli = Cli::parse_from([
            "rakuten-rs",
            CODE,
            "--skip-existing",
            "--out",
            dir.path().to_str().unwrap(),
        ]);
        let api = ApiClient::with_api_base(server.uri());
        let fetcher = Fetcher::new(
            api.clone(),
            FetchOptions {
                retries: cli.retries,
                concurrency: cli.concurrency,
                zip_retries: cli.zip_retries,
                skip_existing: cli.skip_existing,
                ..Default::default()
            },
        );
        let out_dir = cli.resolve_out(&Config::default());
        let (code, detail) = process_link(&api, &fetcher, CODE, &cli, &out_dir).await;
        assert_eq!(code, exit::OK);
        assert_eq!(detail["succeeded"], 1);
        assert_eq!(detail["skipped"], 1);
        assert_eq!(detail["failed"], 0);
    }

    #[tokio::test]
    async fn list_all_walks_pages() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri(), 3);
        Mock::given(method("GET"))
            .and(path(format!("/v1/link/{CODE}/list")))
            .and(query_param("start_pos", "0"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "files": [file("a.jpg"), file("b.jpg")] })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/v1/link/{CODE}/list")))
            .and(query_param("start_pos", "200"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "files": [file("c.jpg")] })),
            )
            .mount(&server)
            .await;
        let api = ApiClient::with_api_base(server.uri());
        let files = api.list_all_files(&meta).await.unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[2].path, "c.jpg");
    }

    /// A minimal server-shaped zip: stored entries, flags 0x0808 (descriptor +
    /// UTF-8), zero CRC/sizes in the local headers, descriptors after the data,
    /// central directory at the end.
    fn server_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
                }
            }
            !crc
        }
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data) in entries {
            let crc = crc32(data);
            let offset = out.len() as u32;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0x0808u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // stored
            out.extend_from_slice(&[0; 4]); // time + date
            out.extend_from_slice(&[0; 12]); // crc + sizes unknown yet
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            out.extend_from_slice(b"PK\x07\x08");
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());

            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0x0808u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&[0; 4]);
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0; 8]); // extra, comment, disk, internal attrs
            cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[tokio::test]
    async fn zip_extract_unzips_as_it_downloads() {
        let server = MockServer::start().await;
        let zip = server_zip(&[("a.jpg", b"hello"), ("sub/b.jpg", b"world!")]);
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/relay/query/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": CODE, "transfer_id": "tid", "server": server.uri(),
                "file_count": 2, "file_size": 11, "expires_at": 4_102_444_800u64
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/search/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/download/web")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "url": format!("{}/zip", server.uri()) })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cli = Cli::parse_from([
            "rakuten-rs",
            CODE,
            "--zip=extract",
            "--out",
            dir.path().to_str().unwrap(),
        ]);
        let api = ApiClient::with_api_base(server.uri());
        let fetcher = Fetcher::new(api.clone(), FetchOptions::default());
        let out_dir = cli.resolve_out(&Config::default());
        assert_eq!(
            process_link(&api, &fetcher, CODE, &cli, &out_dir).await.0,
            exit::OK
        );

        let dest = dir.path().join(CODE);
        assert_eq!(std::fs::read(dest.join("a.jpg")).unwrap(), b"hello");
        assert_eq!(std::fs::read(dest.join("sub/b.jpg")).unwrap(), b"world!");
        // No temp archive and no part files anywhere under the output dir.
        fn walk(p: &std::path::Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(p).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        walk(dir.path(), &mut files);
        files.sort();
        assert_eq!(files, [dest.join("a.jpg"), dest.join("sub/b.jpg")]);
    }

    #[tokio::test]
    async fn zip_extract_count_mismatch_warns_but_succeeds() {
        let server = MockServer::start().await;
        let zip = server_zip(&[("a.jpg", b"hello"), ("sub/b.jpg", b"world!")]);
        // relay claims 3 files but the archive holds 2 -> count mismatch.
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/relay/query/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": CODE, "transfer_id": "tid", "server": server.uri(),
                "file_count": 3, "file_size": 11, "expires_at": 4_102_444_800u64
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/search/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/download/web")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "url": format!("{}/zip", server.uri()) })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cli = Cli::parse_from([
            "rakuten-rs",
            CODE,
            "--zip=extract",
            "--out",
            dir.path().to_str().unwrap(),
        ]);
        let api = ApiClient::with_api_base(server.uri());
        let fetcher = Fetcher::new(api.clone(), FetchOptions::default());
        let out_dir = cli.resolve_out(&Config::default());
        let (code, detail) = process_link(&api, &fetcher, CODE, &cli, &out_dir).await;
        // Warn, but still succeed.
        assert_eq!(code, exit::OK);
        assert_eq!(detail["extracted"], 2);
        assert_eq!(detail["count_check"]["expected_files"], 3);
        assert_eq!(detail["count_check"]["actual_files"], 2);
        assert!(detail["warning"]
            .as_str()
            .unwrap()
            .contains("expected 3 files"));
    }

    #[test]
    fn version_and_help_include_disclaimer() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let ver = cmd.render_version();
        assert!(ver.contains(rakuten_drive::VERSION));
        assert!(ver.contains("Unofficial client"));
        assert!(ver.contains("solely responsible"));

        let mut cmd_help = Cli::command();
        let help = cmd_help.render_help().to_string();
        assert!(help.contains("solely responsible"));
    }

    #[tokio::test]
    #[ignore = "hits the live API; run with `cargo test -- --ignored`"]
    async fn live_end_to_end() {
        let api = ApiClient::new();
        let meta = api
            .resolve_meta("https://www.rakuten-drive.com/dl/8BWAL1V1HPBJ")
            .await
            .unwrap();
        let files = api.list_all_files(&meta).await.unwrap();
        assert_eq!(files.len() as u64, meta.file_count);
        // Download only the first two files (the full transfer is multi-GB).
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(api.clone(), FetchOptions::default());
        let report = fetcher.fetch_transfer(&meta, &files[..2], dir.path()).await;
        assert_eq!(report.succeeded(), 2);
        assert_eq!(report.failed(), 0);
    }
}
