---
id: rakuten-drive-core
type: module-design
status: active
title: rakuten-drive core crate
parent: rakuten-rs-architecture
---

# rakuten-drive (core crate)

The front-end-agnostic download engine for Rakuten Drive share links. Exposes a
clean async API returning plain serializable data; no CLI / terminal dependencies.
Topology and the confirmed anonymous mechanism live in `rakuten-rs-architecture`.

## Responsibility

Turn a share link into a verified, deduped file tree. Modules:

- **api** (implemented) — share-link *resolution*: the anonymous private-API
  client. See the contract below.
- **fetch**, **extract** (stubs) — byte download and extraction / dedupe /
  integrity; pending.

## Boundary

- No Rakuten account / login; the resolution path is anonymous.
- Depends on `reqwest` (rustls), `serde`, `thiserror`; no front-end / terminal
  crates. Results are `Serialize` so any front-end can consume them.
- URL minting (`view` / `download/web`) is **not** here yet — a follow-up.

## api contract

- `ApiClient::new()` / `with_api_base(url)` — the base URL is configurable so
  tests can target a mock server.
- `resolve_meta(input) -> TransferMeta` — accepts a full `…/dl/{code}` URL or a
  bare code; calls `relay/query`.
- `list_files(meta, start_pos, end_pos) -> Vec<FileEntry>` — one **inclusive**
  page from `meta.server`; the consumer paginates using `meta.file_count`.
- `TransferMeta` / `FileEntry` — serializable value types.
- `ApiError` — `InvalidKey` (404 `invalid_key` / malformed code), `Expired`
  (`expires_at` past), `PasswordProtected` (`has_password`), `Network`,
  `Unexpected`.

## Decisions

- **Two-call, consumer-driven pagination** (`resolve_meta` then `list_files`):
  exposes page control for large transfers rather than hiding it in one eager
  call.
- **Configurable API base URL**: makes the client testable against a mock without
  touching the network.

## Known limitation (unconfirmed)

- Password detection relies on `has_password` in the `relay/query` response (the
  SPA maps `is_protected = has_password`). **Not yet verified against a real
  password-protected link.**

## Deferrals

- URL minting (`view` / `download/web`) — the fetch feature, a follow-up task.
