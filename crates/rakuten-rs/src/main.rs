//! CLI front-end for the `rakuten-drive` core: intake share links, resolve and
//! download them, report results with meaningful exit codes.

use std::collections::HashSet;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use rakuten_drive::api::{ApiClient, ApiError};
use rakuten_drive::extract::extract_zip;
use rakuten_drive::fetch::{FetchError, FetchOptions, Fetcher, Outcome};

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
    version,
    about = "Download Rakuten Drive share links"
)]
struct Cli {
    /// Share links (full URL or bare code). If none, read --links-file or stdin.
    links: Vec<String>,

    /// Output directory.
    #[arg(long, default_value = ".")]
    out: PathBuf,

    /// Zip mode: bare --zip saves the raw .zip; --zip=extract extracts it.
    #[arg(long, value_enum, num_args(0..=1), default_missing_value = "raw")]
    zip: Option<ZipMode>,

    /// Concurrent files per transfer (per-file mode).
    #[arg(long, default_value_t = 8)]
    concurrency: usize,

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

    let api = ApiClient::new();
    let fetcher = Fetcher::new(
        api.clone(),
        FetchOptions {
            concurrency: cli.concurrency,
            ..Default::default()
        },
    );

    let mut worst = exit::OK;
    let mut details = Vec::new();
    for link in &links {
        let (code, detail) = process_link(&api, &fetcher, link, &cli).await;
        worst = worst.max(code);
        if cli.json {
            details.push(serde_json::json!({ "link": link, "exit": code, "detail": detail }));
        }
    }
    if cli.json {
        let report = serde_json::json!({ "exit": worst, "results": details });
        println!("{}", serde_json::to_string_pretty(&report).expect("report is valid JSON"));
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
        Some(ZipMode::Raw) => match fetcher.fetch_zip(&meta, &cli.out).await {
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
            let tmp = match tempfile::tempdir() {
                Ok(t) => t,
                Err(e) => {
                    if verbose {
                        eprintln!("  {link}: {e}");
                    }
                    return (
                        exit::INCOMPLETE,
                        serde_json::json!({ "error": e.to_string() }),
                    );
                }
            };
            let zip_path = match fetcher.fetch_zip(&meta, tmp.path()).await {
                Ok(p) => p,
                Err(e) => {
                    if verbose {
                        eprintln!("  {link}: {e}");
                    }
                    return (
                        fetch_error_code(&e),
                        serde_json::json!({ "error": e.to_string() }),
                    );
                }
            };
            let dest = cli.out.join(&meta.code);
            let joined = tokio::task::spawn_blocking(move || extract_zip(&zip_path, &dest)).await;
            match joined {
                Ok(Ok(r)) => {
                    if verbose {
                        eprintln!(
                            "  extracted {} ({} deduped, {} renamed, {} crc-failed)",
                            r.extracted,
                            r.deduped,
                            r.renamed,
                            r.crc_failed.len()
                        );
                    }
                    let code = if r.crc_failed.is_empty() {
                        exit::OK
                    } else {
                        exit::INCOMPLETE
                    };
                    (
                        code,
                        serde_json::to_value(&r).unwrap_or(serde_json::Value::Null),
                    )
                }
                Ok(Err(e)) => {
                    if verbose {
                        eprintln!("  {link}: {e}");
                    }
                    (
                        exit::INCOMPLETE,
                        serde_json::json!({ "error": e.to_string() }),
                    )
                }
                Err(e) => {
                    if verbose {
                        eprintln!("  {link}: extract task failed: {e}");
                    }
                    (
                        exit::INCOMPLETE,
                        serde_json::json!({ "error": format!("extract task failed: {e}") }),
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
            let dest = cli.out.join(&meta.code);
            let report = fetcher
                .fetch_transfer_with_progress(&meta, &files, &dest, move |r| {
                    if !verbose {
                        return;
                    }
                    match &r.outcome {
                        Outcome::Ok { .. } => eprintln!("  ok {}", r.path),
                        Outcome::Failed { error } => {
                            eprintln!("  FAILED {}: {error}", r.path)
                        }
                    }
                })
                .await;
            if verbose {
                eprintln!("  {} ok, {} failed", report.succeeded(), report.failed());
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
            } else {
                exit::INCOMPLETE
            };
            (
                code,
                serde_json::json!({
                    "succeeded": report.succeeded(),
                    "failed": report.failed(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use rakuten_drive::api::TransferMeta;
    use wiremock::matchers::{method, path, query_param};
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
        let (code, detail) = process_link(&api, &fetcher, CODE, &cli).await;
        assert_eq!(code, exit::INVALID);
        assert!(detail["error"].as_str().unwrap().contains("invalid"));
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
