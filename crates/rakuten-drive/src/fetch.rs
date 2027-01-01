//! Download a resolved transfer to disk.
//!
//! Per-file (default): mint a presigned URL per file and download concurrently,
//! writing each file as it completes, verifying size, isolating per-file
//! failures. Minting is retried harder than the bytes (see [`crate::api::MintPolicy`]),
//! because the transfer service fails it intermittently. [`FetchOptions::skip_existing`]
//! turns a re-run into a resume. Zip: save the server-generated archive as a
//! single `.zip` (`fetch_zip`), or stream its bytes to a consumer
//! (`fetch_zip_chunks`) — the transport for [`crate::stream`]'s unzip-as-we-go.
//!
//! Unzip / dedupe / CRC-32 integrity live in `extract` (finished archives)
//! and `stream` (as bytes arrive).

use std::future::Future;
use std::path::{Component, Path, PathBuf};

use bytes::Bytes;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::api::{ApiClient, ApiError, FileEntry, TransferMeta, OUTAGE_PREFIX};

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

impl FetchError {
    /// The failure is Rakuten refusing us (their storage layer), not the file or the link.
    /// Retrying *now* cannot help and each attempt costs a re-mint plus a re-transfer, so the
    /// retry loops stop instead of grinding the budget out over a thousand files.
    pub fn is_outage(&self) -> bool {
        match self {
            FetchError::Api(a) => a.is_outage(),
            _ => false,
        }
    }
}

/// Tuning for a download run.
#[derive(Debug, Clone)]
pub struct FetchOptions {
    /// Max files downloaded concurrently (per-file mode).
    pub concurrency: usize,
    /// Retry attempts per file after the first try.
    pub retries: u32,
    /// Restart attempts for a streamed zip (`--zip=extract`) after the first try.
    ///
    /// Safe because [`crate::stream::extract_zip_stream_with`] indexes what a dead pass
    /// already placed, so the new pass receives those bytes without rewriting them. The
    /// stream cannot resume mid-archive (the endpoint ignores `Range`), so a restart costs
    /// the full re-download and saves the disk writes.
    pub zip_retries: u32,
    /// Fail a stream whose body stops delivering bytes for this long.
    ///
    /// Multi-GB transfers legitimately run for a long time, so there is no *total* timeout;
    /// without an idle one a half-open stream hangs the run forever instead of retrying.
    pub stream_idle_timeout: std::time::Duration,
    /// Skip a file already on disk at the exact expected size (resume a run).
    ///
    /// A file only survives here if a previous attempt verified its size —
    /// partial writes are removed on failure — so a match means "already done".
    /// Applies to per-file mode and, through a [`crate::stream::ResumeIndex`], to
    /// streamed extraction.
    pub skip_existing: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            concurrency: 8,
            retries: 3,
            zip_retries: 2,
            stream_idle_timeout: std::time::Duration::from_secs(30),
            skip_existing: false,
        }
    }
}

/// Per-file outcome in a download report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Outcome {
    Ok {
        dest: String,
        bytes: u64,
    },
    /// Not fetched: `dest` already held the expected number of bytes.
    Skipped {
        dest: String,
    },
    Failed {
        error: String,
    },
}

/// One file's result in a [`DownloadReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileResult {
    pub path: String,
    #[serde(flatten)]
    pub outcome: Outcome,
}

/// Serializable summary of a per-file download run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

    /// How many failures were a Rakuten-side outage (their storage refusing the request)
    /// rather than something wrong with the file. Detected through [`OUTAGE_PREFIX`] in the
    /// message — that prefix is public and stable precisely so front-ends (and scripts) can
    /// tell "retry later" from "this link is bad".
    pub fn outages(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(&r.outcome, Outcome::Failed { error } if error.contains(OUTAGE_PREFIX)))
            .count()
    }

    /// Files left untouched because they were already complete.
    pub fn skipped(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, Outcome::Skipped { .. }))
            .count()
    }

    /// Files now present on disk (freshly downloaded + already complete).
    pub fn placed(&self) -> usize {
        self.results
            .iter()
            .filter(|r| matches!(r.outcome, Outcome::Ok { .. } | Outcome::Skipped { .. }))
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
        let http = reqwest::Client::builder()
            // Bounds a *stalled* body, not the whole transfer.
            .read_timeout(opts.stream_idle_timeout)
            .build()
            .unwrap_or_default();
        Self { api, http, opts }
    }

    /// Restart attempts for a streamed zip (see [`FetchOptions::zip_retries`]).
    pub fn zip_restarts(&self) -> u32 {
        self.opts.zip_retries
    }

    /// Whether to leave already-complete files alone (see [`FetchOptions::skip_existing`]).
    pub fn skip_existing(&self) -> bool {
        self.opts.skip_existing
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
        self.fetch_transfer_with_events(meta, files, out_dir, |_| {}, on_result)
            .await
    }

    /// Like [`fetch_transfer_with_progress`](Self::fetch_transfer_with_progress),
    /// additionally calling `on_bytes(delta)` as chunks stream to disk (`delta`
    /// is negative when a failed attempt is rolled back before retrying).
    pub async fn fetch_transfer_with_events(
        &self,
        meta: &TransferMeta,
        files: &[FileEntry],
        out_dir: &Path,
        on_bytes: impl Fn(i64) + Send + Sync,
        on_result: impl Fn(&FileResult) + Send + Sync,
    ) -> DownloadReport {
        let on_bytes = &on_bytes;
        let on_result = &on_result;
        let results = futures::stream::iter(files.iter().cloned())
            .map(|file| async move {
                let path = file.path.clone();
                let size = file.size;
                let result = match self
                    .fetch_file_with_bytes(meta, &file, out_dir, on_bytes)
                    .await
                {
                    Ok((dest, skipped)) => {
                        let dest = dest.display().to_string();
                        FileResult {
                            path,
                            outcome: if skipped {
                                Outcome::Skipped { dest }
                            } else {
                                Outcome::Ok { dest, bytes: size }
                            },
                        }
                    }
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
        let (dest, _) = self
            .fetch_file_with_bytes(meta, file, out_dir, &|_| {})
            .await?;
        Ok(dest)
    }

    /// Fetch one file; the boolean is `true` when the file was skipped because
    /// it was already on disk complete ([`FetchOptions::skip_existing`]).
    async fn fetch_file_with_bytes(
        &self,
        meta: &TransferMeta,
        file: &FileEntry,
        out_dir: &Path,
        on_bytes: &(impl Fn(i64) + Send + Sync),
    ) -> Result<(PathBuf, bool), FetchError> {
        let dest = safe_dest(out_dir, &file.path)?;
        if self.opts.skip_existing && complete_on_disk(&dest, file.size).await {
            return Ok((dest, true));
        }
        let mut result = Err(FetchError::HttpStatus(0));
        for attempt in 0..=self.opts.retries {
            if attempt > 0 {
                tokio::time::sleep(backoff(attempt)).await;
            }
            let mut attempt_bytes = 0u64;
            result = match self
                .fetch_file_once(meta, file, &dest, |chunk_len| {
                    attempt_bytes += chunk_len;
                    on_bytes(chunk_len as i64);
                })
                .await
            {
                Ok(bytes) if bytes == file.size => return Ok((dest, false)),
                Ok(bytes) => Err(FetchError::SizeMismatch {
                    expected: file.size,
                    actual: bytes,
                }),
                Err(e) => Err(e),
            };
            if attempt_bytes > 0 {
                on_bytes(-(attempt_bytes as i64));
            }
            // An outage will not clear inside this file's retry window; the breaker already
            // knows, so stop burning attempts here and let the run finish reporting.
            if result.as_ref().err().is_some_and(FetchError::is_outage) {
                break;
            }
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
        mut on_chunk: impl FnMut(u64),
    ) -> Result<u64, FetchError> {
        let url = self.api.view_url(meta, file).await?;
        let (bytes, _) = download_to_file(&self.http, &url, dest, |chunk_len, _, _| {
            if chunk_len > 0 {
                on_chunk(chunk_len);
            }
        })
        .await?;
        Ok(bytes)
    }

    /// Download the whole transfer as a single `.zip` (no unzip yet), with retries.
    pub async fn fetch_zip(
        &self,
        meta: &TransferMeta,
        out_dir: &Path,
    ) -> Result<PathBuf, FetchError> {
        self.fetch_zip_with_progress(meta, out_dir, |_, _| {}).await
    }

    /// Like [`fetch_zip`](Self::fetch_zip), calling `on_progress(written, total)`
    /// as bytes stream in (`written` resets to `0` if a transient retry restarts).
    pub async fn fetch_zip_with_progress(
        &self,
        meta: &TransferMeta,
        out_dir: &Path,
        on_progress: impl Fn(u64, Option<u64>) + Send + Sync,
    ) -> Result<PathBuf, FetchError> {
        let dest = out_dir.join(format!("{}.zip", meta.code));
        let mut result = Err(FetchError::HttpStatus(0));
        for attempt in 0..=self.opts.retries {
            if attempt > 0 {
                tokio::time::sleep(backoff(attempt)).await;
            }
            result = match self.fetch_zip_once(meta, &dest, &on_progress).await {
                Ok(()) => return Ok(dest),
                Err(e) => Err(e),
            };
            if result.as_ref().err().is_some_and(FetchError::is_outage) {
                break;
            }
        }
        tokio::fs::remove_file(&dest).await.ok();
        result
    }

    async fn fetch_zip_once(
        &self,
        meta: &TransferMeta,
        dest: &Path,
        on_progress: &(impl Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<(), FetchError> {
        let url = self.api.zip_url(meta).await?;
        download_to_file(&self.http, &url, dest, |_, written, total| {
            on_progress(written, total);
        })
        .await?;
        Ok(())
    }

    /// Stream the server zip's bytes to `on_chunk` without writing any file —
    /// the transport for [`crate::stream::extract_zip_stream`]'s unzip-as-we-go.
    ///
    /// Fail-fast: **no retries here** and no size check (the server sends no
    /// `Content-Length`; truncation is caught by the archive's end record). Restarting a
    /// dropped stream is [`crate::stream`]'s job: it owns the entry index that makes a
    /// second pass idempotent, so retrying here would re-extract over placed files.
    /// The callback returns `false` to stop streaming early without error.
    pub async fn fetch_zip_chunks<F, Fut>(
        &self,
        meta: &TransferMeta,
        mut on_chunk: F,
    ) -> Result<(), FetchError>
    where
        F: FnMut(Bytes) -> Fut + Send,
        Fut: Future<Output = bool> + Send,
    {
        let url = self.api.zip_url(meta).await?;
        let mut resp = self.http.get(&url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(FetchError::HttpStatus(status.as_u16()));
        }
        while let Some(chunk) = resp.chunk().await? {
            if !on_chunk(chunk).await {
                break;
            }
        }
        Ok(())
    }
}

/// Stream a URL to a file, creating parent dirs; returns `(bytes_written, content_length)`.
async fn download_to_file(
    http: &reqwest::Client,
    url: &str,
    dest: &Path,
    mut on_progress: impl FnMut(u64, u64, Option<u64>),
) -> Result<(u64, Option<u64>), FetchError> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut resp = http.get(url).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(FetchError::HttpStatus(status.as_u16()));
    }
    let total = resp.content_length();
    on_progress(0, 0, total);
    let mut file = tokio::fs::File::create(dest).await?;
    let mut bytes = 0u64;
    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk).await?;
        let n = chunk.len() as u64;
        bytes += n;
        on_progress(n, bytes, total);
    }
    file.flush().await?;
    Ok((bytes, total))
}

/// Whether `dest` already holds exactly `size` bytes (skip-existing check).
async fn complete_on_disk(dest: &Path, size: u64) -> bool {
    tokio::fs::metadata(dest)
        .await
        .map(|m| m.is_file() && m.len() == size)
        .unwrap_or(false)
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
                ..Default::default()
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
    async fn fetch_zip_chunks_streams_without_writing_a_file() {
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
        let mut got = Vec::new();
        fetcher
            .fetch_zip_chunks(&meta, |chunk| {
                got.extend_from_slice(&chunk);
                async { true }
            })
            .await
            .unwrap();
        assert_eq!(got, b"zipbytes");
        // Nothing was written to disk.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn fetch_zip_chunks_fails_fast_without_retrying() {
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
        // expect(1): even with retries configured, the streaming path tries once.
        Mock::given(method("GET"))
            .and(path("/zip"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions::default(),
        );
        let err = fetcher
            .fetch_zip_chunks(&meta, |_| async { true })
            .await
            .unwrap_err();
        assert!(matches!(err, FetchError::HttpStatus(500)), "{err:?}");
    }

    #[tokio::test]
    async fn fetch_events_roll_back_retried_bytes() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        mount_view(&server, "a.jpg", "/dl/a.jpg").await;
        // First attempt returns truncated 2-byte body (SizeMismatch), second returns 5 bytes.
        Mock::given(method("GET"))
            .and(path("/dl/a.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hi".to_vec()))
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
                concurrency: 1,
                ..Default::default()
            },
        );
        let net_bytes = AtomicI64::new(0);
        let report = fetcher
            .fetch_transfer_with_events(
                &meta,
                &[file_entry("a.jpg", 5)],
                dir.path(),
                |delta| {
                    net_bytes.fetch_add(delta, Ordering::Relaxed);
                },
                |_| {},
            )
            .await;
        assert_eq!(report.succeeded(), 1);
        assert_eq!(net_bytes.load(Ordering::Relaxed), 5);
    }

    #[tokio::test]
    async fn fetch_file_survives_a_transient_mint_failure() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        // The live symptom: `view` intermittently answers 400 {"error":"403 Forbidden"}.
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .respond_with(
                ResponseTemplate::new(400).set_body_bytes(br#"{"error":"403 Forbidden"}"#),
            )
            .up_to_n_times(2)
            .mount(&server)
            .await;
        mount_view(&server, "a.jpg", "/dl/a.jpg").await;
        Mock::given(method("GET"))
            .and(path("/dl/a.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let api = ApiClient::with_api_base(server.uri()).with_mint_policy(
            // Retries, but in the millisecond range so the test stays fast.
            crate::api::MintPolicy {
                attempts: 6,
                base_backoff: std::time::Duration::from_millis(1),
                max_backoff: std::time::Duration::from_millis(2),
                ..Default::default()
            },
        );
        let fetcher = Fetcher::new(api, no_retry());
        let dest = fetcher
            .fetch_file(&meta, &file_entry("a.jpg", 5), dir.path())
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"hello");
    }

    #[tokio::test]
    async fn skip_existing_leaves_complete_files_alone() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        // No mint mock at all: expecting a request here would hang the test.
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(&dir.path().join("a.jpg"), b"hello")
            .await
            .unwrap();
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions {
                skip_existing: true,
                ..Default::default()
            },
        );
        let report = fetcher
            .fetch_transfer(&meta, &[file_entry("a.jpg", 5)], dir.path())
            .await;
        assert_eq!(report.placed(), 1);
        assert_eq!(report.succeeded(), 0);
        assert_eq!(report.skipped(), 1);
        assert_eq!(report.failed(), 0);
        assert!(matches!(report.results[0].outcome, Outcome::Skipped { .. }));
        // Positive proof, not just an absent mock: the skip happens before minting, so a
        // resumed file costs the endpoint nothing at all.
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "a skipped file must not mint a URL"
        );
    }

    /// What the resume flag is for: during a service outage the already-downloaded half of
    /// a transfer costs nothing — no mint, no backoff, no outage entry — and only the
    /// missing files touch the (refusing) endpoint.
    #[tokio::test]
    async fn skip_existing_spares_complete_files_during_an_outage() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .respond_with(
                ResponseTemplate::new(400).set_body_bytes(br#"{"error":"403 Forbidden"}"#),
            )
            .expect(1) // only the missing file is ever minted
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(&dir.path().join("done.jpg"), b"hello")
            .await
            .unwrap();
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()).with_mint_policy(crate::api::MintPolicy {
                attempts: 1,
                ..Default::default()
            }),
            FetchOptions {
                skip_existing: true,
                retries: 3,
                ..Default::default()
            },
        );
        let report = fetcher
            .fetch_transfer(
                &meta,
                &[file_entry("done.jpg", 5), file_entry("missing.jpg", 5)],
                dir.path(),
            )
            .await;
        assert_eq!(report.skipped(), 1);
        assert_eq!((report.failed(), report.outages()), (1, 1), "{report:?}");
        assert_eq!(read_at(dir.path().join("done.jpg")), b"hello");
    }

    fn read_at(path: std::path::PathBuf) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    #[tokio::test]
    async fn skip_existing_redownloads_a_size_mismatch() {
        let server = MockServer::start().await;
        let meta = meta_for(&server.uri());
        mount_view(&server, "a.jpg", "/dl/a.jpg").await;
        Mock::given(method("GET"))
            .and(path("/dl/a.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        // Wrong size on disk (a stale partial from a mode that kept it).
        tokio::fs::write(&dir.path().join("a.jpg"), b"he")
            .await
            .unwrap();
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions {
                skip_existing: true,
                ..Default::default()
            },
        );
        let report = fetcher
            .fetch_transfer(&meta, &[file_entry("a.jpg", 5)], dir.path())
            .await;
        assert_eq!((report.succeeded(), report.skipped()), (1, 0));
        assert_eq!(
            tokio::fs::read(dir.path().join("a.jpg")).await.unwrap(),
            b"hello"
        );
    }

    /// An outage is not per-file: retrying the same file for 3 more minutes cannot help.
    /// The mint breaker plus this early exit turn a 1000-file degraded run from ~40 min of
    /// backoff into seconds.
    #[tokio::test]
    async fn an_outage_stops_retrying_the_file() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .respond_with(
                ResponseTemplate::new(400).set_body_bytes(br#"{"error":"403 Forbidden"}"#),
            )
            .expect(2) // two files, one mint each: no outer retries
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let api = ApiClient::with_api_base(server.uri()).with_mint_policy(crate::api::MintPolicy {
            attempts: 1,
            outage_threshold: 1000, // breaker out of the way: this tests the fetch loop
            ..Default::default()
        });
        let fetcher = Fetcher::new(
            api,
            FetchOptions {
                retries: 3,
                concurrency: 2,
                ..Default::default()
            },
        );
        let report = fetcher
            .fetch_transfer(
                &meta_for(&server.uri()),
                &[file_entry("a.jpg", 5), file_entry("b.jpg", 5)],
                dir.path(),
            )
            .await;
        assert_eq!((report.failed(), report.outages()), (2, 2), "{report:?}");
        assert!(report.results.iter().all(|r| match &r.outcome {
            crate::fetch::Outcome::Failed { error } => {
                error.contains(crate::api::OUTAGE_PREFIX)
            }
            _ => false,
        }));
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    /// A failure that is *not* an outage still gets the full retry budget: a transient
    /// network blip on one file should not be written off.
    #[tokio::test]
    async fn a_final_service_error_still_uses_the_retry_budget() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .respond_with(
                ResponseTemplate::new(500).set_body_bytes(br#"{"error":"SENDY_ERR_TRY_AGAIN"}"#),
            )
            .expect(3) // retries: 2 -> three attempts, none of them an outage
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let api = ApiClient::with_api_base(server.uri()).with_mint_policy(crate::api::MintPolicy {
            attempts: 1,
            ..Default::default()
        });
        let fetcher = Fetcher::new(
            api,
            FetchOptions {
                retries: 2,
                ..Default::default()
            },
        );
        let report = fetcher
            .fetch_transfer(
                &meta_for(&server.uri()),
                &[file_entry("a.jpg", 5)],
                dir.path(),
            )
            .await;
        assert_eq!((report.failed(), report.outages()), (1, 0), "{report:?}");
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
