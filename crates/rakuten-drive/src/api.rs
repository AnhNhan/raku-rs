//! Private-API client for Rakuten Drive share links.
//!
//! Owns the anonymous handshake: `relay/query` (link code -> transfer metadata),
//! `list` (paginated file list), and minting per-file presigned URLs (`view`) or
//! the zip-all URL (`download/web`). No authentication is required on this path.
