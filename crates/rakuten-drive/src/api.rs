//! Private-API client for Rakuten Drive share links — the resolution half.
//!
//! Owns the anonymous handshake: `relay/query` (link code -> transfer metadata),
//! `list` (paginated file list), and minting the per-file / zip download URLs
//! (`view` / `download/web`). No authentication is required on this path.
//!
//! Minting is the flaky part of the API, so it runs through a bounded, jittered
//! retry budget ([`MintPolicy`]) and every error carries the server's own body
//! instead of a bare status code.
//!
//! See `architecture.md` (spec `rakuten-rs-architecture`) for the confirmed
//! contract.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Default public API host for the transfer service.
const DEFAULT_API_BASE: &str = "https://api.rakuten-drive.com";

/// Max characters of an error body kept in [`ApiError::Unexpected`].
const BODY_SNIPPET: usize = 160;

/// Client identifiers the transfer API requires on URL-mint requests.
const APP_VERSION: &str = "v21.11.10";
const OS_TYPE: &str = "web";

/// Errors surfaced while resolving a share link or listing its files.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// The link code does not exist (API `404 invalid_key`) or is malformed.
    #[error("invalid share link code")]
    InvalidKey,
    /// The link's `expires_at` is in the past.
    #[error("share link has expired")]
    Expired,
    /// The link is password-protected, which the tool does not support.
    #[error("share link is password-protected (unsupported)")]
    PasswordProtected,
    /// Transport-level failure (connect, timeout, TLS, …).
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    /// Unexpected status code or an undecodable body.
    #[error("unexpected response: {0}")]
    Unexpected(String),
}

/// Transfer metadata returned by [`ApiClient::resolve_meta`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferMeta {
    /// The share-link code (the `dl/{code}` segment).
    pub code: String,
    /// Server-side transfer identifier, required for the file-list call.
    pub transfer_id: String,
    /// Transfer host base URL (the `server` field); the file list lives here.
    pub server: String,
    /// Number of files in the transfer.
    pub file_count: u64,
    /// Total size of the transfer in bytes.
    pub file_size: u64,
    /// Expiry as unix seconds.
    pub expires_at: i64,
    /// Whether the link is password-protected.
    pub has_password: bool,
    /// Optional sender-provided summary / title.
    pub summary: Option<String>,
}

/// One file in a transfer, as returned by [`ApiClient::list_files`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Display path / file name within the transfer.
    pub path: String,
    #[serde(default)]
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    #[serde(default)]
    pub prefix: String,
    /// Storage object key (used later to mint a download URL).
    pub key: String,
    pub downloadable: bool,
    #[serde(default)]
    pub group: String,
}

/// Raw `relay/query` response shape (private; mapped to [`TransferMeta`]).
#[derive(Deserialize)]
struct RelayResponse {
    key: String,
    transfer_id: String,
    server: String,
    file_count: u64,
    file_size: u64,
    expires_at: i64,
    #[serde(default)]
    has_password: Option<bool>,
    #[serde(default)]
    summary: Option<String>,
}

/// Raw `list` response shape.
#[derive(Deserialize)]
struct ListResponse {
    files: Vec<FileEntry>,
}

/// Raw URL-mint response shape (`view` / `download/web`).
#[derive(Deserialize)]
struct UrlResponse {
    url: String,
}

/// How hard to retry the URL-mint calls (`view` / `download/web`) and the
/// `key/search` registration that precedes them.
///
/// These fail *intermittently*: live, the same `view` request returns `200` one
/// moment and `400 {"error":"403 Forbidden"}` the next, with the failure rate
/// swinging between 0% and ~70% over minutes and showing no per-file pattern —
/// a server-side hiccup, not a malformed request. The web SPA hits the same
/// wall (its own AWS-SDK client uses `maxTries: 4`). Minting is cheap, tiny and
/// idempotent, so it gets a larger, jittered budget than a byte download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MintPolicy {
    /// Total attempts per call (`1` disables retrying).
    pub attempts: u32,
    /// Backoff before the 2nd attempt; doubles each attempt to `max_backoff`.
    pub base_backoff: Duration,
    /// Cap on a single backoff sleep.
    pub max_backoff: Duration,
}

impl Default for MintPolicy {
    fn default() -> Self {
        Self {
            attempts: 8,
            base_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_millis(4000),
        }
    }
}

impl MintPolicy {
    /// A policy that never retries (used by tests that count requests).
    pub fn once() -> Self {
        Self {
            attempts: 1,
            ..Default::default()
        }
    }

    /// Backoff before attempt `attempt` (2-based), doubled and capped.
    fn backoff(&self, attempt: u32) -> Duration {
        let steps = attempt.saturating_sub(2).min(6);
        (self.base_backoff.saturating_mul(1 << steps)).min(self.max_backoff)
    }
}

/// Spread concurrent retries so 8 workers don't stampede in lockstep: a value
/// in `[backoff / 2, backoff]`, varied by wall-clock nanos and a per-call salt.
fn jitter(backoff: Duration, salt: u64) -> Duration {
    let floor = backoff / 2;
    let span = backoff.saturating_sub(floor).max(Duration::from_millis(1));
    let tick = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    floor + Duration::from_nanos((salt ^ tick.rotate_left(17)) % span.as_nanos() as u64)
}

/// FNV-1a over the request body: same policy, different files, different phases.
fn salt_of(body: &serde_json::Value) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in body.to_string().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Whether a mint response is worth another attempt. `400` is on the list
/// because the transfer service reports its upstream failures that way (see
/// [`MintPolicy`]); permanent answers (`401`/`403`/`404`: bad link, password,
/// revoked) are not.
fn retryable_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::BAD_REQUEST
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

/// Anonymous client for the Rakuten Drive transfer API.
#[derive(Debug, Clone)]
pub struct ApiClient {
    http: reqwest::Client,
    api_base: String,
    mint: MintPolicy,
}

impl Default for ApiClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ApiClient {
    /// A client pointed at the public production API.
    pub fn new() -> Self {
        Self::with_api_base(DEFAULT_API_BASE)
    }

    /// A client pointed at a custom API base (used by tests to target a mock).
    pub fn with_api_base(api_base: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::new(),
            api_base: api_base.into(),
            mint: MintPolicy::default(),
        }
    }

    /// Override the URL-mint retry budget.
    pub fn with_mint_policy(mut self, mint: MintPolicy) -> Self {
        self.mint = mint;
        self
    }

    /// The active URL-mint retry budget.
    pub fn mint_policy(&self) -> MintPolicy {
        self.mint
    }

    /// Resolve a share link (full `…/dl/{code}` URL or bare code) to metadata.
    ///
    /// Returns [`ApiError::InvalidKey`] for an unknown/malformed code,
    /// [`ApiError::PasswordProtected`] for a protected link, and
    /// [`ApiError::Expired`] once `expires_at` has passed.
    pub async fn resolve_meta(&self, input: &str) -> Result<TransferMeta, ApiError> {
        let code = parse_code(input)?;
        let url = format!(
            "{}/transfer/v1/key/relay/query/{}",
            self.api_base.trim_end_matches('/'),
            code
        );
        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({}))
            .send()
            .await?;

        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ApiError::InvalidKey);
        }
        if !status.is_success() {
            return Err(ApiError::Unexpected(describe(
                "relay/query",
                status,
                &resp.text().await.unwrap_or_default(),
            )));
        }

        let relay: RelayResponse = resp
            .json()
            .await
            .map_err(|e| ApiError::Unexpected(format!("decode relay/query: {e}")))?;

        let meta = TransferMeta {
            code: relay.key,
            transfer_id: relay.transfer_id,
            server: relay.server,
            file_count: relay.file_count,
            file_size: relay.file_size,
            expires_at: relay.expires_at,
            has_password: relay.has_password.unwrap_or(false),
            summary: relay.summary,
        };

        if meta.has_password {
            return Err(ApiError::PasswordProtected);
        }
        if is_expired(meta.expires_at) {
            return Err(ApiError::Expired);
        }
        Ok(meta)
    }

    /// Fetch one page of the file list (inclusive `start_pos..=end_pos`).
    ///
    /// Pagination is consumer-driven: use [`TransferMeta::file_count`] to walk
    /// pages. The request targets the transfer's own `server` host.
    pub async fn list_files(
        &self,
        meta: &TransferMeta,
        start_pos: u64,
        end_pos: u64,
    ) -> Result<Vec<FileEntry>, ApiError> {
        let url = format!(
            "{}/v1/link/{}/list",
            meta.server.trim_end_matches('/'),
            meta.code
        );
        let resp = self
            .http
            .get(&url)
            .query(&[
                ("start_pos", start_pos.to_string()),
                ("end_pos", end_pos.to_string()),
                ("transfer_id", meta.transfer_id.clone()),
            ])
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(ApiError::Unexpected(describe(
                "list",
                status,
                &resp.text().await.unwrap_or_default(),
            )));
        }
        let list: ListResponse = resp
            .json()
            .await
            .map_err(|e| ApiError::Unexpected(format!("decode list: {e}")))?;
        Ok(list.files)
    }

    /// Every file of a transfer, walking [`list_files`](Self::list_files) pages
    /// until `file_count` is reached (or a page comes back empty).
    pub async fn list_all_files(&self, meta: &TransferMeta) -> Result<Vec<FileEntry>, ApiError> {
        const PAGE: u64 = 200;
        let mut files = Vec::new();
        let mut start: u64 = 0;
        while (files.len() as u64) < meta.file_count {
            let batch = self.list_files(meta, start, start + PAGE - 1).await?;
            if batch.is_empty() {
                break;
            }
            files.extend(batch);
            start += PAGE;
        }
        Ok(files)
    }

    /// Mint the presigned download URL for one file (`view`).
    ///
    /// The URL is short-lived (~3h); mint just-in-time. Requires the file's
    /// `path` and `size`.
    pub async fn view_url(
        &self,
        meta: &TransferMeta,
        file: &FileEntry,
    ) -> Result<String, ApiError> {
        let url = format!(
            "{}/v1/link/{}/view",
            meta.server.trim_end_matches('/'),
            meta.code
        );
        let body = serde_json::json!({
            "path": file.path,
            "size": file.size,
            "user_id": serde_json::Value::Null,
            "app_version": APP_VERSION,
            "os_type": OS_TYPE,
        });
        self.mint_url(&url, &body, "view").await
    }

    /// Mint the server-generated zip-all download URL (`download/web`).
    ///
    /// The zip endpoint requires the link key to be registered first via
    /// `key/search`; without it, `download/web` returns `NO_SUCH_KEY`.
    pub async fn zip_url(&self, meta: &TransferMeta) -> Result<String, ApiError> {
        self.register_key(meta).await?;
        let url = format!(
            "{}/v1/link/{}/download/web",
            meta.server.trim_end_matches('/'),
            meta.code
        );
        let body = serde_json::json!({
            "transfer_id": meta.transfer_id,
            "user_id": serde_json::Value::Null,
            "app_version": APP_VERSION,
            "os_type": OS_TYPE,
        });
        self.mint_url(&url, &body, "download/web").await
    }

    /// Register the link key (`key/search`) so the zip endpoint will accept it.
    async fn register_key(&self, meta: &TransferMeta) -> Result<(), ApiError> {
        let url = format!(
            "{}/transfer/v1/key/search/{}",
            self.api_base.trim_end_matches('/'),
            meta.code
        );
        self.post_ok(&url, &serde_json::json!({}), "key/search")
            .await?;
        Ok(())
    }

    /// POST a URL-mint body through the [`MintPolicy`] budget and read `{url}`.
    async fn mint_url(
        &self,
        url: &str,
        body: &serde_json::Value,
        what: &str,
    ) -> Result<String, ApiError> {
        let resp = self.post_ok(url, body, what).await?;
        let parsed: UrlResponse = resp
            .json()
            .await
            .map_err(|e| ApiError::Unexpected(format!("decode {what}: {e}")))?;
        Ok(parsed.url)
    }

    /// POST with the mint retry budget, returning the response only once the
    /// status is success. Transient statuses (and transport errors) are retried
    /// with jittered backoff; permanent ones fail immediately with the server's
    /// own body attached.
    async fn post_ok(
        &self,
        url: &str,
        body: &serde_json::Value,
        what: &str,
    ) -> Result<reqwest::Response, ApiError> {
        let salt = salt_of(body);
        let attempts = self.mint.attempts.max(1);
        let mut last = ApiError::Unexpected(format!("{what}: no attempt made"));
        for attempt in 1..=attempts {
            if attempt > 1 {
                tokio::time::sleep(jitter(self.mint.backoff(attempt), salt)).await;
            }
            match self.http.post(url).json(body).send().await {
                Err(e) => last = ApiError::from(e),
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        return Ok(resp);
                    }
                    let text = resp.text().await.unwrap_or_default();
                    last = ApiError::Unexpected(describe(what, status, &text));
                    if !retryable_status(status) {
                        return Err(last);
                    }
                }
            }
        }
        Err(last)
    }
}

/// `"view status 400 Bad Request: {\"error\":\"403 Forbidden\"}"` — the bare
/// status alone is unhelpful when the server's own reason is in the body.
fn describe(what: &str, status: reqwest::StatusCode, body: &str) -> String {
    let detail = snippet(body);
    if detail.is_empty() {
        format!("{what} status {status}")
    } else {
        format!("{what} status {status}: {detail}")
    }
}

/// One-line, length-capped preview of an error body.
fn snippet(body: &str) -> String {
    let flat: String = body
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    if flat.len() <= BODY_SNIPPET {
        flat.to_string()
    } else {
        let cut = flat
            .char_indices()
            .nth(BODY_SNIPPET)
            .map(|(i, _)| i)
            .unwrap_or(flat.len());
        format!("{}…", &flat[..cut])
    }
}

/// Decode a `{url}` mint response, mapping non-success to [`ApiError::Unexpected`].
/// Extract the share-link code from a full URL or a bare code.
fn parse_code(input: &str) -> Result<String, ApiError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(ApiError::InvalidKey);
    }

    let code = if input.contains("://") {
        let url = reqwest::Url::parse(input).map_err(|_| ApiError::InvalidKey)?;
        let segments: Vec<&str> = url.path_segments().map(|s| s.collect()).unwrap_or_default();
        segments
            .iter()
            .rev()
            .find(|s| !s.is_empty())
            .map(|s| s.to_string())
            .ok_or(ApiError::InvalidKey)?
    } else {
        input.to_string()
    };

    if code.is_empty() || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(ApiError::InvalidKey);
    }
    Ok(code)
}

/// Whether `expires_at` (unix seconds) is in the past. Non-positive values are
/// treated as "no expiry".
fn is_expired(expires_at: i64) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    expires_at > 0 && expires_at < now
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CODE: &str = "TESTCODE123";
    const FUTURE: i64 = 4_102_444_800; // year 2100

    fn relay_body(server_uri: &str, expires_at: i64, has_password: bool) -> serde_json::Value {
        serde_json::json!({
            "key": CODE,
            "transfer_id": "tid-123",
            "server": server_uri,
            "file_count": 2,
            "file_size": 100,
            "expires_at": expires_at,
            "has_password": has_password,
            "summary": "test transfer"
        })
    }

    async fn mount_relay(server: &MockServer, expires_at: i64, has_password: bool) {
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/relay/query/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(relay_body(
                &server.uri(),
                expires_at,
                has_password,
            )))
            .mount(server)
            .await;
    }

    #[test]
    fn parses_code_from_url_and_bare() {
        assert_eq!(
            parse_code("https://www.rakuten-drive.com/dl/8BWAL1V1HPBJ").unwrap(),
            "8BWAL1V1HPBJ"
        );
        assert_eq!(parse_code("8BWAL1V1HPBJ").unwrap(), "8BWAL1V1HPBJ");
        assert_eq!(
            parse_code("https://www.rakuten-drive.com/dl/CODE/").unwrap(),
            "CODE"
        );
        assert!(parse_code("").is_err());
        assert!(parse_code("not a code!").is_err());
    }

    #[tokio::test]
    async fn resolve_meta_happy() {
        let server = MockServer::start().await;
        mount_relay(&server, FUTURE, false).await;
        let client = ApiClient::with_api_base(server.uri());
        let meta = client.resolve_meta(CODE).await.unwrap();
        assert_eq!(meta.code, CODE);
        assert_eq!(meta.transfer_id, "tid-123");
        assert_eq!(meta.file_count, 2);
        assert_eq!(meta.file_size, 100);
        assert!(!meta.has_password);
    }

    #[tokio::test]
    async fn resolve_meta_invalid() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/relay/query/{CODE}")))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(serde_json::json!({"error":"invalid_key"})),
            )
            .mount(&server)
            .await;
        let client = ApiClient::with_api_base(server.uri());
        assert!(matches!(
            client.resolve_meta(CODE).await,
            Err(ApiError::InvalidKey)
        ));
    }

    #[tokio::test]
    async fn resolve_meta_password() {
        let server = MockServer::start().await;
        mount_relay(&server, FUTURE, true).await;
        let client = ApiClient::with_api_base(server.uri());
        assert!(matches!(
            client.resolve_meta(CODE).await,
            Err(ApiError::PasswordProtected)
        ));
    }

    #[tokio::test]
    async fn resolve_meta_expired() {
        let server = MockServer::start().await;
        mount_relay(&server, 1, false).await;
        let client = ApiClient::with_api_base(server.uri());
        assert!(matches!(
            client.resolve_meta(CODE).await,
            Err(ApiError::Expired)
        ));
    }

    #[tokio::test]
    async fn list_files_page() {
        let server = MockServer::start().await;
        mount_relay(&server, FUTURE, false).await;
        Mock::given(method("GET"))
            .and(path(format!("/v1/link/{CODE}/list")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "files": [
                    {"path":"a.jpg","name":"","size":10,"prefix":"","key":"k1","downloadable":true,"group":CODE},
                    {"path":"b.jpg","name":"","size":20,"prefix":"","key":"k2","downloadable":true,"group":CODE}
                ]
            })))
            .mount(&server)
            .await;
        let client = ApiClient::with_api_base(server.uri());
        let meta = client.resolve_meta(CODE).await.unwrap();
        let files = client.list_files(&meta, 0, 1).await.unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "a.jpg");
        assert_eq!(files[1].size, 20);
        assert_eq!(files[0].key, "k1");
    }

    // ---- URL minting: transient failures, retry budget, error detail ----

    /// Mint policy that keeps the retry tests in the millisecond range.
    fn fast_policy(attempts: u32) -> MintPolicy {
        MintPolicy {
            attempts,
            base_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
        }
    }

    fn entry(path: &str, size: u64) -> FileEntry {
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

    fn meta_for(server_uri: &str) -> TransferMeta {
        TransferMeta {
            code: CODE.into(),
            transfer_id: "tid".into(),
            server: server_uri.into(),
            file_count: 1,
            file_size: 10,
            expires_at: FUTURE,
            has_password: false,
            summary: None,
        }
    }

    #[tokio::test]
    async fn mint_retries_transient_400_and_succeeds() {
        let server = MockServer::start().await;
        // The live symptom: 400 {"error":"403 Forbidden"} that clears on retry.
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .respond_with(
                ResponseTemplate::new(400).set_body_bytes(br#"{"error":"403 Forbidden"}"#),
            )
            .up_to_n_times(3)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "url": "https://cdn/u" })),
            )
            .mount(&server)
            .await;
        let client = ApiClient::with_api_base(server.uri()).with_mint_policy(fast_policy(8));
        let url = client
            .view_url(&meta_for(&server.uri()), &entry("a.jpg", 5))
            .await
            .unwrap();
        assert_eq!(url, "https://cdn/u");
    }

    #[tokio::test]
    async fn mint_gives_up_with_the_server_body_in_the_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .respond_with(
                ResponseTemplate::new(400).set_body_bytes(br#"{"error":"403 Forbidden"}"#),
            )
            .expect(2) // attempts budget honoured, no infinite loop
            .mount(&server)
            .await;
        let client = ApiClient::with_api_base(server.uri()).with_mint_policy(fast_policy(2));
        let err = client
            .view_url(&meta_for(&server.uri()), &entry("a.jpg", 5))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("view status 400"), "{msg}");
        assert!(msg.contains("403 Forbidden"), "{msg}");
    }

    #[tokio::test]
    async fn mint_does_not_retry_permanent_status() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .respond_with(ResponseTemplate::new(404).set_body_bytes(b"no such link"))
            .expect(1)
            .mount(&server)
            .await;
        let client = ApiClient::with_api_base(server.uri()).with_mint_policy(fast_policy(8));
        let err = client
            .view_url(&meta_for(&server.uri()), &entry("a.jpg", 5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no such link"), "{err}");
    }

    #[tokio::test]
    async fn mint_policy_once_rejects_first_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/view")))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        let client = ApiClient::with_api_base(server.uri()).with_mint_policy(MintPolicy::once());
        assert!(client
            .view_url(&meta_for(&server.uri()), &entry("a.jpg", 5))
            .await
            .is_err());
    }

    #[test]
    fn retryable_status_covers_the_transient_set() {
        for s in [400u16, 408, 429, 500, 502, 503] {
            assert!(
                retryable_status(reqwest::StatusCode::from_u16(s).unwrap()),
                "{s}"
            );
        }
        for s in [401u16, 403, 404, 410, 200] {
            assert!(
                !retryable_status(reqwest::StatusCode::from_u16(s).unwrap()),
                "{s}"
            );
        }
    }

    #[test]
    fn describe_attaches_a_bounded_body() {
        let status = reqwest::StatusCode::BAD_REQUEST;
        assert_eq!(
            describe("view", status, "{\"error\":\"403 Forbidden\"}\n"),
            format!("view status {status}: {{\"error\":\"403 Forbidden\"}}")
        );
        assert_eq!(
            describe("view", status, "   \n "),
            format!("view status {status}")
        );
        let long = "x".repeat(500);
        let out = describe("view", status, &long);
        assert!(out.chars().count() < BODY_SNIPPET + 40, "{}", out.len());
        assert!(out.ends_with('…'));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let p = MintPolicy::default();
        assert!(p.backoff(2) < p.backoff(4));
        assert_eq!(p.backoff(9), p.max_backoff);
    }

    #[test]
    fn jitter_stays_in_the_backoff_window() {
        let base = Duration::from_millis(400);
        for salt in 0..50u64 {
            let j = jitter(base, salt);
            assert!(j >= base / 2 && j <= base, "{j:?}");
        }
        // Different salts spread the wakeups instead of stampeding together.
        let spread: u64 = (0..20)
            .map(|s| jitter(base, s).as_millis() as u64)
            .collect::<Vec<_>>()
            .iter()
            .sum::<u64>()
            / 20;
        assert!(spread > base.as_millis() as u64 / 3, "{spread}");
    }

    #[tokio::test]
    #[ignore = "hits the live Rakuten Drive API; run with `cargo test -- --ignored`"]
    async fn live_resolve_and_list() {
        let client = ApiClient::new();
        let meta = client
            .resolve_meta("https://www.rakuten-drive.com/dl/8BWAL1V1HPBJ")
            .await
            .unwrap();
        assert!(meta.file_count > 0);
        let files = client.list_files(&meta, 0, 4).await.unwrap();
        assert!(!files.is_empty());
    }

    /// The live `view` endpoint fails a noticeable fraction of mints with
    /// `400 {"error":"403 Forbidden"}`; the default [`MintPolicy`] must turn
    /// that into zero failures without downloading anything.
    #[tokio::test]
    #[ignore = "hits the live Rakuten Drive API; run with `cargo test -- --ignored`"]
    async fn live_mint_survives_server_flakiness() {
        let client = ApiClient::new();
        let meta = client
            .resolve_meta("https://www.rakuten-drive.com/dl/8BWAL1V1HPBJ")
            .await
            .unwrap();
        let files = client.list_files(&meta, 0, 39).await.unwrap();
        assert!(files.len() >= 20, "only {} files listed", files.len());
        let urls = futures::future::try_join_all(
            files
                .iter()
                .map(|f| client.view_url(&meta, f))
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        assert_eq!(urls.len(), files.len());
        assert!(urls.iter().all(|u| u.starts_with("https://")));
    }
}
