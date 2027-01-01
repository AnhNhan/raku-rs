//! The MCP server: share-link tools wrapping the `rakuten-drive` core.
//!
//! Plain async/sync helpers (`meta_json`, `files_json`, `start_download`,
//! `job_json`) carry the logic and are unit-testable against a mock API; the
//! `#[tool]` methods wrap them as MCP `CallToolResult`s over stdio.

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::{schemars, tool, tool_handler, tool_router, ErrorData as McpError, ServerHandler};
use serde_json::json;

use rakuten_drive::api::{ApiClient, TransferMeta};
use rakuten_drive::config::Config;
use rakuten_drive::fetch::{FetchOptions, Fetcher, Outcome};
use rakuten_drive::stream::{self, EntryOutcome};

use crate::jobs::{JobManager, Mode};

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct LinkArgs {
    /// Rakuten Drive share link (`https://www.rakuten-drive.com/dl/{code}`) or bare code.
    pub link: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DownloadArgs {
    /// Rakuten Drive share link or bare code.
    pub link: String,
    /// Output directory (default: the server's working directory).
    #[serde(default)]
    pub out_dir: Option<String>,
    /// "per-file" (default), "zip", or "zip-extract".
    #[serde(default)]
    pub mode: Option<String>,
    /// Concurrent files in per-file mode (default 8).
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// Resume: leave files already on disk at the expected size untouched
    /// (per-file mode, default false).
    #[serde(default)]
    pub skip_existing: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct JobArgs {
    /// The job id returned by `download`.
    pub job_id: String,
}

/// MCP server state: the API client, default output directory, and shared job registry.
#[derive(Clone)]
pub struct RakutenMcp {
    api: ApiClient,
    jobs: Arc<JobManager>,
    default_out_dir: Option<PathBuf>,
}

impl RakutenMcp {
    pub fn new() -> Self {
        let default_out_dir = Config::load().ok().and_then(|c| c.target_dir());
        Self {
            api: ApiClient::new(),
            jobs: Arc::new(JobManager::new()),
            default_out_dir,
        }
    }

    #[cfg(test)]
    fn with_api(api: ApiClient) -> Self {
        Self {
            api,
            jobs: Arc::new(JobManager::new()),
            default_out_dir: None,
        }
    }

    // ---- logic (mock-testable) --------------------------------------------------

    async fn meta_json(&self, link: &str) -> Result<serde_json::Value, String> {
        let meta = self
            .api
            .resolve_meta(link)
            .await
            .map_err(|e| e.to_string())?;
        serde_json::to_value(meta).map_err(|e| e.to_string())
    }

    async fn files_json(&self, link: &str) -> Result<serde_json::Value, String> {
        let meta = self
            .api
            .resolve_meta(link)
            .await
            .map_err(|e| e.to_string())?;
        let files = self
            .api
            .list_all_files(&meta)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "meta": meta, "files": files }))
    }

    /// Resolve now (so a bad link errors immediately), then spawn the download.
    async fn start_download(&self, args: &DownloadArgs) -> Result<serde_json::Value, String> {
        let mode = Mode::parse(args.mode.as_deref().unwrap_or("per-file"))?;
        let meta = self
            .api
            .resolve_meta(&args.link)
            .await
            .map_err(|e| e.to_string())?;
        let out_dir = args
            .out_dir
            .clone()
            .map(PathBuf::from)
            .or_else(|| self.default_out_dir.clone())
            .unwrap_or_else(|| PathBuf::from("."));
        let concurrency = args.concurrency.unwrap_or(8);
        let skip_existing = args.skip_existing.unwrap_or(false);

        let id = self.jobs.create(&args.link, mode);
        let jobs = self.jobs.clone();
        let api = self.api.clone();
        let jid = id.clone();
        let spec = JobSpec {
            mode,
            out_dir,
            concurrency,
            skip_existing,
        };
        tokio::spawn(async move {
            let result = run_job(&jobs, &jid, &api, meta, spec).await;
            match result {
                Ok(value) => jobs.complete(&jid, value),
                Err(error) => jobs.fail(&jid, error),
            }
        });
        Ok(json!({ "job_id": id, "status": "running", "mode": mode.as_str() }))
    }

    fn job_json(&self, job_id: &str) -> Result<serde_json::Value, String> {
        let job = self
            .jobs
            .snapshot(job_id)
            .ok_or_else(|| format!("unknown job {job_id:?}"))?;
        serde_json::to_value(job).map_err(|e| e.to_string())
    }
}

impl Default for RakutenMcp {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_router]
impl RakutenMcp {
    #[tool(
        description = "Resolve a Rakuten Drive share link to transfer metadata (JSON: file_count, file_size, expires_at, summary)."
    )]
    async fn resolve_link(
        &self,
        Parameters(args): Parameters<LinkArgs>,
    ) -> Result<CallToolResult, McpError> {
        Ok(json_result(self.meta_json(&args.link).await))
    }

    #[tool(
        description = "List every file in a Rakuten Drive share-link transfer (JSON: transfer metadata + path/size per file)."
    )]
    async fn list_files(
        &self,
        Parameters(args): Parameters<LinkArgs>,
    ) -> Result<CallToolResult, McpError> {
        Ok(json_result(self.files_json(&args.link).await))
    }

    #[tool(
        description = "Start downloading a Rakuten Drive transfer in the background. mode: per-file (parallel, default) | zip (save archive) | zip-extract (unzip as bytes arrive, CRC-32 verified). Returns a job_id for job_status."
    )]
    async fn download(
        &self,
        Parameters(args): Parameters<DownloadArgs>,
    ) -> Result<CallToolResult, McpError> {
        Ok(json_result(self.start_download(&args).await))
    }

    #[tool(
        description = "Poll a download job's status (JSON: running/completed/failed, progress counts, result or error)."
    )]
    async fn job_status(
        &self,
        Parameters(args): Parameters<JobArgs>,
    ) -> Result<CallToolResult, McpError> {
        Ok(json_result(self.job_json(&args.job_id)))
    }
}

fn json_result(r: Result<serde_json::Value, String>) -> CallToolResult {
    match r {
        Ok(v) => CallToolResult::success(vec![ContentBlock::text(v.to_string())]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(e)]),
    }
}

/// How a job should run, decided at `download` time and carried to the worker.
#[derive(Debug, Clone)]
struct JobSpec {
    mode: Mode,
    out_dir: PathBuf,
    concurrency: usize,
    skip_existing: bool,
}

/// Drive one download job to completion, keeping the shared registry updated.
async fn run_job(
    jobs: &Arc<JobManager>,
    id: &str,
    api: &ApiClient,
    meta: TransferMeta,
    spec: JobSpec,
) -> Result<serde_json::Value, String> {
    let JobSpec {
        mode,
        out_dir,
        concurrency,
        skip_existing,
    } = spec;
    let fetcher = Fetcher::new(
        api.clone(),
        FetchOptions {
            concurrency,
            skip_existing,
            ..Default::default()
        },
    );
    match mode {
        Mode::PerFile => {
            let files = api.list_all_files(&meta).await.map_err(|e| e.to_string())?;
            jobs.update(id, |j| j.total = files.len());
            let dest = out_dir.join(&meta.code);
            let js = jobs.clone();
            let jid = id.to_string();
            let report = fetcher
                .fetch_transfer_with_progress(&meta, &files, &dest, move |r| {
                    let js = &js;
                    js.update(&jid, |j| match r.outcome {
                        Outcome::Ok { .. } | Outcome::Skipped { .. } => j.done += 1,
                        Outcome::Failed { .. } => j.failed += 1,
                    });
                })
                .await;
            let failures: Vec<_> = report
                .results
                .iter()
                .filter_map(|f| match &f.outcome {
                    Outcome::Failed { error } => Some(json!({ "path": f.path, "error": error })),
                    _ => None,
                })
                .collect();
            Ok(json!({
                "succeeded": report.succeeded(),
                "skipped": report.skipped(),
                "failed": report.failed(),
                // Failures that are Rakuten refusing us, not the files: `retry_later` tells
                // the caller that another attempt now is pointless.
                "outages": report.outages(),
                "retry_later": report.outages() > 0,
                "out_dir": dest.display().to_string(),
                "failures": failures,
            }))
        }
        Mode::Zip => {
            let js = jobs.clone();
            let jid = id.to_string();
            let path = fetcher
                .fetch_zip_with_progress(&meta, &out_dir, move |written, total| {
                    let js = &js;
                    js.update(&jid, |j| {
                        j.bytes_done = written;
                        if let Some(t) = total {
                            j.total = t as usize;
                        }
                    });
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "zip": path.display().to_string() }))
        }
        Mode::ZipExtract => {
            let dest = out_dir.join(&meta.code);
            let js = jobs.clone();
            let jid = id.to_string();
            let jb = jobs.clone();
            let jidb = id.to_string();
            let mut counted: std::collections::HashMap<String, EntryOutcome> =
                std::collections::HashMap::new();
            let resume = if fetcher.skip_existing() {
                api.list_all_files(&meta)
                    .await
                    .map(|files| stream::ResumeIndex::from_files(&files))
                    .unwrap_or_default()
            } else {
                stream::ResumeIndex::new()
            };
            let report = stream::extract_zip_stream_with(
                &fetcher,
                &meta,
                &dest,
                Box::new(move |ev| {
                    let js = &js;
                    // A restarted pass re-reports the entries it skipped: count each name
                    // once, and let a later word about it replace the earlier one.
                    let prior = counted.insert(ev.name.clone(), ev.outcome);
                    let was_bad = matches!(
                        prior,
                        Some(EntryOutcome::CrcFailed) | Some(EntryOutcome::SkippedUnsafe)
                    );
                    let is_bad = matches!(
                        ev.outcome,
                        EntryOutcome::CrcFailed | EntryOutcome::SkippedUnsafe
                    );
                    let is_dir = matches!(ev.outcome, EntryOutcome::Directory);
                    js.update(&jid, |j| {
                        if prior.is_none() && !is_dir {
                            j.total += 1;
                        }
                        match (prior.is_none(), is_dir, was_bad, is_bad) {
                            (true, false, false, true) => j.failed += 1,
                            (true, false, _, false) => j.done += 1,
                            (false, _, true, false) => {
                                j.failed = j.failed.saturating_sub(1);
                                j.done += 1;
                            }
                            (false, _, false, true) => {
                                j.done = j.done.saturating_sub(1);
                                j.failed += 1;
                            }
                            _ => {}
                        }
                    });
                }),
                move |bytes| {
                    let jb = &jb;
                    // `bytes` goes negative when a restarted pass rewinds the counter.
                    jb.update(&jidb, |j| {
                        j.bytes_done = (j.bytes_done as i64 + bytes).max(0) as u64;
                    });
                },
                resume,
            )
            .await
            .map_err(|e| e.to_string())?;
            let cc = report.check_against(&meta);
            let mut result = serde_json::to_value(&report).map_err(|e| e.to_string())?;
            if let Some(obj) = result.as_object_mut() {
                obj.insert(
                    "count_check".into(),
                    serde_json::to_value(cc).map_err(|e| e.to_string())?,
                );
                if !cc.ok() {
                    obj.insert(
                        "warning".into(),
                        serde_json::json!(format!(
                            "expected {} files / {} bytes, got {} / {}",
                            cc.expected_files, cc.expected_bytes, cc.actual_files, cc.actual_bytes
                        )),
                    );
                }
            }
            Ok(result)
        }
    }
}

#[tool_handler]
impl ServerHandler for RakutenMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::from_build_env())
            .with_instructions(
                "Download Rakuten Drive share links. resolve_link / list_files are \
                 fast reads; download starts a background job (returns job_id) and \
                 job_status polls it. No login required.",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::{ClientHandler, ServiceExt};
    use tokio::io::duplex;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CODE: &str = "TESTCODE123";
    const FUTURE: i64 = 4_102_444_800; // year 2100

    #[derive(Clone)]
    struct TestClient;
    impl ClientHandler for TestClient {}

    async fn mock_api() -> (MockServer, ApiClient) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/relay/query/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": CODE,
                "transfer_id": "tid",
                "server": format!("{}/cloud/service/transfer/", server.uri()),
                "file_count": 2,
                "file_size": 10,
                "expires_at": FUTURE,
                "has_password": false,
                "summary": "mock transfer"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/cloud/service/transfer/v1/link/{CODE}/list"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [
                    {"path":"a.txt","name":"","size":5,"prefix":"","key":"k1","downloadable":true,"group":CODE},
                    {"path":"b.txt","name":"","size":5,"prefix":"","key":"k2","downloadable":true,"group":CODE}
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/cloud/service/transfer/v1/link/{CODE}/view")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "url": format!("{}/dl", server.uri())
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/dl"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello"))
            .mount(&server)
            .await;
        let api = ApiClient::with_api_base(server.uri());
        (server, api)
    }

    fn text_of(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|c| match c {
                ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    #[tokio::test]
    async fn meta_and_files_logic() {
        let (_s, api) = mock_api().await;
        let mcp = RakutenMcp::with_api(api);
        let meta = mcp.meta_json(CODE).await.unwrap();
        assert_eq!(meta["file_count"], 2);
        let files = mcp.files_json(CODE).await.unwrap();
        assert_eq!(files["files"].as_array().unwrap().len(), 2);
        assert!(mcp.meta_json("BADCODE").await.is_err());
    }

    #[tokio::test]
    async fn download_job_completes() {
        let (_s, api) = mock_api().await;
        let mcp = RakutenMcp::with_api(api);
        let dir = tempfile::tempdir().unwrap();
        let start = mcp
            .start_download(&DownloadArgs {
                link: CODE.into(),
                out_dir: Some(dir.path().display().to_string()),
                mode: Some("per-file".into()),
                concurrency: Some(2),
                skip_existing: None,
            })
            .await
            .unwrap();
        let job_id = start["job_id"].as_str().unwrap().to_string();

        let mut snap = mcp.job_json(&job_id).unwrap();
        for _ in 0..100 {
            if snap["status"] != "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            snap = mcp.job_json(&job_id).unwrap();
        }
        assert_eq!(snap["status"], "completed", "job snapshot: {snap}");
        assert_eq!(snap["result"]["succeeded"], 2);
        assert_eq!(snap["result"]["failed"], 0);
        assert!(dir.path().join(CODE).join("a.txt").exists());
        assert!(dir.path().join(CODE).join("b.txt").exists());
    }

    #[tokio::test]
    async fn download_rejects_bad_mode_and_link() {
        let (_s, api) = mock_api().await;
        let mcp = RakutenMcp::with_api(api);
        let bad_mode = DownloadArgs {
            link: CODE.into(),
            out_dir: None,
            mode: Some("tar".into()),
            concurrency: None,
            skip_existing: None,
        };
        assert!(mcp
            .start_download(&bad_mode)
            .await
            .unwrap_err()
            .contains("unknown mode"));
        let bad_link = DownloadArgs {
            link: "NOPE123".into(),
            out_dir: None,
            mode: None,
            concurrency: None,
            skip_existing: None,
        };
        assert!(mcp.start_download(&bad_link).await.is_err());
        assert!(mcp.job_json("job-404").is_err());
    }

    #[tokio::test]
    async fn mcp_handshake_tools_over_duplex() {
        // In-process MCP transcript: the real handler over an in-memory pipe.
        let (_s, api) = mock_api().await;
        let (client_io, server_io) = duplex(64 * 1024);
        let server_task =
            tokio::spawn(async move { RakutenMcp::with_api(api).serve(server_io).await });
        let client = TestClient.serve(client_io).await.unwrap();

        let tools = client.list_tools(Default::default()).await.unwrap();
        let mut names: Vec<String> = tools.tools.iter().map(|t| t.name.to_string()).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["download", "job_status", "list_files", "resolve_link"]
        );

        let args = json!({ "link": CODE }).as_object().unwrap().clone();
        let result = client
            .call_tool(CallToolRequestParams::new("resolve_link").with_arguments(args))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false)); // success
        let body = text_of(&result);
        assert!(body.contains("\"file_count\":2"), "body: {body}");

        let args = json!({ "link": "BADCODE" }).as_object().unwrap().clone();
        let err = client
            .call_tool(CallToolRequestParams::new("resolve_link").with_arguments(args))
            .await
            .unwrap();
        assert_eq!(err.is_error, Some(true));

        client.cancel().await.unwrap();
        let _ = server_task.await;
    }

    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::{Cursor, Write};
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            w.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    #[tokio::test]
    async fn zip_extract_count_check_in_result() {
        let server = MockServer::start().await;
        let zip = make_zip(&[("a.jpg", b"hello"), ("b.jpg", b"world!")]);
        // relay claims 3 files; the archive holds 2 -> count_check mismatch + warning.
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/relay/query/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": CODE, "transfer_id": "tid", "server": server.uri(),
                "file_count": 3, "file_size": 11, "expires_at": FUTURE,
                "has_password": false, "summary": "mock"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/search/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/download/web")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "url": format!("{}/zip", server.uri())
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip))
            .mount(&server)
            .await;

        let api = ApiClient::with_api_base(server.uri());
        let mcp = RakutenMcp::with_api(api);
        let dir = tempfile::tempdir().unwrap();
        let start = mcp
            .start_download(&DownloadArgs {
                link: CODE.into(),
                out_dir: Some(dir.path().display().to_string()),
                mode: Some("zip-extract".into()),
                concurrency: None,
                skip_existing: None,
            })
            .await
            .unwrap();
        let job_id = start["job_id"].as_str().unwrap().to_string();
        let mut snap = mcp.job_json(&job_id).unwrap();
        for _ in 0..100 {
            if snap["status"] != "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            snap = mcp.job_json(&job_id).unwrap();
        }
        assert_eq!(snap["status"], "completed", "snapshot: {snap}");
        assert_eq!(snap["result"]["extracted"], 2);
        assert_eq!(snap["result"]["count_check"]["expected_files"], 3);
        assert_eq!(snap["result"]["count_check"]["actual_files"], 2);
        assert!(snap["result"]["warning"]
            .as_str()
            .unwrap()
            .contains("expected 3 files"));
    }
}
