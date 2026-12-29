//! Download a resolved transfer to disk.
//!
//! Per-file (default): mint a presigned URL per file and download concurrently,
//! writing each file as it completes, verifying size, isolating per-file
//! failures. Zip: download the server-generated archive as a single `.zip`
//! (no unzip yet).
//!
//! Unzip / dedupe / CRC-32 integrity are the deferred `extract` stage.

use std::path::{Component, Path, PathBuf};

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::api::{ApiClient, ApiError, FileEntry, TransferMeta};

/// Errors surfaced while downloading.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("api error: {0}")]
    Api(#[from] ApiError),
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("size mismatch: expected {expected} bytes, got {actual}")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("download returned HTTP {0}")]
    HttpStatus(u16),
    #[error("unsafe file path: {0}")]
    InvalidPath(String),
}

/// Tuning for a download run.
#[derive(Debug, Clone)]
pub struct FetchOptions {
    /// Max files downloaded concurrently (per-file mode).
    pub concurrency: usize,
    /// Retry attempts per file after the first try.
    pub retries: u32,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            concurrency: 8,
            retries: 3,
        }
    }
}

/// Per-file outcome in a download report.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Outcome {
    Ok { dest: String, bytes: u64 },
    Failed { error: String },
}

/// One file's result in a [`DownloadReport`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileResult {
    pub path: String,
    #[serde(flatten)]
    pub outcome: Outcome,
}

/// Serializable summary of a per-file download run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadReport {
    pub results: Vec<FileResult>,
}

impl DownloadReport {
    pub fn succeeded(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, Outcome::Ok { .. }))
            .count()
    }

    pub fn failed(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, Outcome::Failed { .. }))
            .count()
    }
}

/// Downloads a resolved transfer to disk.
pub struct Fetcher {
    api: ApiClient,
    http: reqwest::Client,
    opts: FetchOptions,
}

impl Fetcher {
    pub fn new(api: ApiClient, opts: FetchOptions) -> Self {
        Self {
            api,
            http: reqwest::Client::new(),
            opts,
        }
    }

    /// Download every file concurrently (per-file mode), isolating failures.
    pub async fn fetch_transfer(
        &self,
        meta: &TransferMeta,
        files: &[FileEntry],
        out_dir: &Path,
    ) -> DownloadReport {
        self.fetch_transfer_with_progress(meta, files, out_dir, |_| {})
            .await
    }

    /// Like [`fetch_transfer`](Self::fetch_transfer), but calls `on_result` as
    /// each file completes (for progress reporting).
    pub async fn fetch_transfer_with_progress(
        &self,
        meta: &TransferMeta,
        files: &[FileEntry],
        out_dir: &Path,
        on_result: impl Fn(&FileResult) + Send + Sync,
    ) -> DownloadReport {
        let on_result = &on_result;
        let results = futures::stream::iter(files.iter().cloned())
            .map(|file| async move {
                let path = file.path.clone();
                let size = file.size;
                let result = match self.fetch_file(meta, &file, out_dir).await {
                    Ok(dest) => FileResult {
                        path,
                        outcome: Outcome::Ok {
                            dest: dest.display().to_string(),
                            bytes: size,
                        },
                    },
                    Err(e) => FileResult {
                        path,
                        outcome: Outcome::Failed {
                            error: e.to_string(),
                        },
                    },
                };
                on_result(&result);
                result
            })
            .buffer_unordered(self.opts.concurrency.max(1))
            .collect::<Vec<_>>()
            .await;
        DownloadReport { results }
    }

    /// Download one file to `out_dir/file.path`, verifying size, with retries.
    pub async fn fetch_file(
        &self,
        meta: &TransferMeta,
        file: &FileEntry,
        out_dir: &Path,
    ) -> Result<PathBuf, FetchError> {
        let dest = safe_dest(out_dir, &file.path)?;
        let mut result = Err(FetchError::HttpStatus(0));
        for attempt in 0..=self.opts.retries {
            if attempt > 0 {
                tokio::time::sleep(backoff(attempt)).await;
            }
            result = match self.fetch_file_once(meta, file, &dest).await {
                Ok(bytes) if bytes == file.size => return Ok(dest),
                Ok(bytes) => Err(FetchError::SizeMismatch {
                    expected: file.size,
                    actual: bytes,
                }),
                Err(e) => Err(e),
            };
        }
        // Don't leave a partial / wrong-size file behind on failure.
        tokio::fs::remove_file(&dest).await.ok();
        result
    }

    async fn fetch_file_once(
        &self,
        meta: &TransferMeta,
        file: &FileEntry,
        dest: &Path,
    ) -> Result<u64, FetchError> {
        let url = self.api.view_url(meta, file).await?;
        download_to_file(&self.http, &url, dest).await
    }

    /// Download the whole transfer as a single `.zip` (no unzip yet), with retries.
    pub async fn fetch_zip(
        &self,
        meta: &TransferMeta,
        out_dir: &Path,
    ) -> Result<PathBuf, FetchError> {
        let dest = out_dir.join(format!("{}.zip", meta.code));
        let mut result = Err(FetchError::HttpStatus(0));
        for attempt in 0..=self.opts.retries {
            if attempt > 0 {
                tokio::time::sleep(backoff(attempt)).await;
            }
            result = match self.fetch_zip_once(meta, &dest).await {
                Ok(()) => return Ok(dest),
                Err(e) => Err(e),
            };
        }
        tokio::fs::remove_file(&dest).await.ok();
        result
    }

    async fn fetch_zip_once(&self, meta: &TransferMeta, dest: &Path) -> Result<(), FetchError> {
        let url = self.api.zip_url(meta).await?;
        download_to_file(&self.http, &url, dest).await?;
        Ok(())
    }
}

/// Stream a URL to a file, creating parent dirs; returns bytes written.
async fn download_to_file(
    http: &reqwest::Client,
    url: &str,
    dest: &Path,
) -> Result<u64, FetchError> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut resp = http.get(url).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(FetchError::HttpStatus(status.as_u16()));
    }
    let mut file = tokio::fs::File::create(dest).await?;
    let mut bytes = 0u64;
    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk).await?;
        bytes += chunk.len() as u64;
    }
    file.flush().await?;
    Ok(bytes)
}

/// Join a transfer-relative path under `out_dir`, rejecting traversal / absolute
/// paths so a malicious entry can't escape the output directory.
fn safe_dest(out_dir: &Path, rel: &str) -> Result<PathBuf, FetchError> {
    let p = Path::new(rel);
    if rel.is_empty()
        || p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(FetchError::InvalidPath(rel.to_string()));
    }
    Ok(out_dir.join(p))
}

/// Exponential backoff for retry attempt N (1-based), capped.
fn backoff(attempt: u32) -> std::time::Duration {
    let ms = 250u64.saturating_mul(1 << attempt.min(5));
    std::time::Duration::from_millis(ms.min(4000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CODE: &str = "TESTCODE123";

    fn meta_for(server_uri: &str) -> TransferMeta {
        TransferMeta {
            code: CODE.into(),
            transfer_id: "tid".into(),
            server: server_uri.into(),
            file_count: 1,
            file_size: 100,
            expires_at: 4_102_444_800,
            has_password: false,
            summary: None,
        }
    }

    fn file_entry(path: &str, size: u64) -> FileEntry {
        FileEntry {
            path: path.into(),
            name: String::new(),
            size,
            prefix: String::new(),
            key: "k".into(),
            downloadable: true,
            group: CODE.into(),
        }
    }

    fn no_retry() -> FetchOptions {
        FetchOptions {
            retries: 0,
            ..Default::default()
        }
    }

    async fn mount_view(server: &MockServer, file_path: &str, dl_path: &str) {
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .and(body_partial_json(serde_json::json!({ "path": file_path })))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "url": format!("{}{}", server.uri(), dl_path) }),
            ))
            .mount(server)
            .await;
    }

    async fn mount_key_search(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/search/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(server)
            .await;
    }

    #[test]
    fn safe_dest_rejects_traversal() {
        let out = Path::new("/tmp/out");
        assert!(safe_dest(out, "folder/file.jpg").is_ok());
        assert!(safe_dest(out, "../evil").is_err());
        assert!(safe_dest(out, "/abs").is_err());
        assert!(safe_dest(out, "").is_err());
    }

    #[tokio::test]
    async fn view_url_mints() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        mount_view(&server, "a.jpg", "/dl/a.jpg").await;
        let api = ApiClient::with_api_base(server.uri());
        let url = api.view_url(&meta, &file_entry("a.jpg", 5)).await.unwrap();
        assert!(url.ends_with("/dl/a.jpg"));
    }

    #[tokio::test]
    async fn zip_url_mints() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        mount_key_search(&server).await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/download/web")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "url": format!("{}/zip", server.uri()) })),
            )
            .mount(&server)
            .await;
        let api = ApiClient::with_api_base(server.uri());
        let url = api.zip_url(&meta).await.unwrap();
        assert!(url.ends_with("/zip"));
    }

    #[tokio::test]
    async fn fetch_file_downloads_and_verifies() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        mount_view(&server, "a.jpg", "/dl/a.jpg").await;
        Mock::given(method("GET"))
            .and(path("/dl/a.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(ApiClient::with_api_base(server.uri()), no_retry());
        let dest = fetcher
            .fetch_file(&meta, &file_entry("a.jpg", 5), dir.path())
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"hello");
    }

    #[tokio::test]
    async fn fetch_file_size_mismatch_fails() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        mount_view(&server, "a.jpg", "/dl/a.jpg").await;
        Mock::given(method("GET"))
            .and(path("/dl/a.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hi".to_vec()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(ApiClient::with_api_base(server.uri()), no_retry());
        let err = fetcher
            .fetch_file(&meta, &file_entry("a.jpg", 5), dir.path())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            FetchError::SizeMismatch {
                expected: 5,
                actual: 2
            }
        ));
        // partial file cleaned up
        assert!(!dir.path().join("a.jpg").exists());
    }

    #[tokio::test]
    async fn fetch_file_retries_transient_failure() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        mount_view(&server, "a.jpg", "/dl/a.jpg").await;
        // First download attempt 500, second succeeds.
        Mock::given(method("GET"))
            .and(path("/dl/a.jpg"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/dl/a.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions {
                retries: 1,
                ..Default::default()
            },
        );
        let dest = fetcher
            .fetch_file(&meta, &file_entry("a.jpg", 5), dir.path())
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"hello");
    }

    #[tokio::test]
    async fn fetch_transfer_isolates_failures() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        mount_view(&server, "a.jpg", "/dl/a.jpg").await;
        mount_view(&server, "b.jpg", "/dl/b.jpg").await;
        Mock::given(method("GET"))
            .and(path("/dl/a.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/dl/b.jpg"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions {
                retries: 0,
                concurrency: 2,
            },
        );
        let report = fetcher
            .fetch_transfer(
                &meta,
                &[file_entry("a.jpg", 5), file_entry("b.jpg", 5)],
                dir.path(),
            )
            .await;
        assert_eq!(report.succeeded(), 1);
        assert_eq!(report.failed(), 1);
        assert!(dir.path().join("a.jpg").exists());
        assert!(!dir.path().join("b.jpg").exists());
    }

    #[tokio::test]
    async fn fetch_zip_saves_archive() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        mount_key_search(&server).await;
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
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"zipbytes".to_vec()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(ApiClient::with_api_base(server.uri()), no_retry());
        let dest = fetcher.fetch_zip(&meta, dir.path()).await.unwrap();
        assert_eq!(dest, dir.path().join(format!("{CODE}.zip")));
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"zipbytes");
    }

    #[tokio::test]
    #[ignore = "hits the live API and downloads real files; run with `cargo test -- --ignored`"]
    async fn live_fetch_files() {
        let api = ApiClient::new();
        let meta = api
            .resolve_meta("https://www.rakuten-drive.com/dl/8BWAL1V1HPBJ")
            .await
            .unwrap();
        let files = api.list_files(&meta, 0, 1).await.unwrap();
        // Mint the zip URL but don't download the multi-GB archive.
        let zip_url = api.zip_url(&meta).await.unwrap();
        assert!(!zip_url.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(api, FetchOptions::default());
        let report = fetcher.fetch_transfer(&meta, &files, dir.path()).await;
        assert_eq!(report.succeeded(), files.len());
        assert_eq!(report.failed(), 0);
        for f in &files {
            let p = dir.path().join(&f.path);
            assert!(p.exists());
            assert_eq!(std::fs::metadata(&p).unwrap().len(), f.size);
        }
    }
}
