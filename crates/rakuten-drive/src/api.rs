//! Private-API client for Rakuten Drive share links — the resolution half.
//!
//! Owns the anonymous handshake: `relay/query` (link code -> transfer metadata),
//! `list` (paginated file list), and minting the per-file / zip download URLs
//! (`view` / `download/web`). No authentication is required on this path.
//!
//! See `architecture.md` (spec `rakuten-rs-architecture`) for the confirmed
//! contract.

use serde::{Deserialize, Serialize};

/// Default public API host for the transfer service.
const DEFAULT_API_BASE: &str = "https://api.rakuten-drive.com";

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

/// Anonymous client for the Rakuten Drive transfer API.
#[derive(Debug, Clone)]
pub struct ApiClient {
    http: reqwest::Client,
    api_base: String,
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
        }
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
            return Err(ApiError::Unexpected(format!("relay/query status {status}")));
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
            return Err(ApiError::Unexpected(format!("list status {status}")));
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
        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({
                "path": file.path,
                "size": file.size,
                "user_id": serde_json::Value::Null,
                "app_version": APP_VERSION,
                "os_type": OS_TYPE,
            }))
            .send()
            .await?;
        parse_url(resp, "view").await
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
        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({
                "transfer_id": meta.transfer_id,
                "user_id": serde_json::Value::Null,
                "app_version": APP_VERSION,
                "os_type": OS_TYPE,
            }))
            .send()
            .await?;
        parse_url(resp, "download/web").await
    }

    /// Register the link key (`key/search`) so the zip endpoint will accept it.
    async fn register_key(&self, meta: &TransferMeta) -> Result<(), ApiError> {
        let url = format!(
            "{}/transfer/v1/key/search/{}",
            self.api_base.trim_end_matches('/'),
            meta.code
        );
        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({}))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ApiError::Unexpected(format!("key/search status {status}")));
        }
        Ok(())
    }
}

/// Decode a `{url}` mint response, mapping non-success to [`ApiError::Unexpected`].
async fn parse_url(resp: reqwest::Response, what: &str) -> Result<String, ApiError> {
    let status = resp.status();
    if !status.is_success() {
        return Err(ApiError::Unexpected(format!("{what} status {status}")));
    }
    let body: UrlResponse = resp
        .json()
        .await
        .map_err(|e| ApiError::Unexpected(format!("decode {what}: {e}")))?;
    Ok(body.url)
}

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
}
