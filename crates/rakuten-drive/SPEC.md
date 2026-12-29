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

Turn a share link into files on disk. Modules:

- **api** (implemented) — the anonymous private-API client: resolution + URL
  minting.
- **fetch** (implemented) — download to disk (per-file parallel, or zip save).
- **extract** (deferred) — streaming unzip, dedupe, CRC-32 integrity.

## Boundary

- No Rakuten account / login; the path is anonymous.
- Depends on `reqwest` (rustls), `tokio`, `futures`, `serde`, `thiserror`; no
  front-end / terminal crates. Results are `Serialize` so any front-end can
  consume them.
- `fetch` writes under the caller's output dir, creating subdirs and rejecting
  path traversal so a malicious entry can't escape the output directory.

## api contract

- `ApiClient::new()` / `with_api_base(url)` — configurable base URL (mock-testable).
- `resolve_meta(input) -> TransferMeta` — full `…/dl/{code}` URL or bare code;
  calls `relay/query`.
- `list_files(meta, start_pos, end_pos) -> Vec<FileEntry>` — one **inclusive**
  page; the consumer paginates via `meta.file_count`.
- `view_url(meta, file) -> String` — presigned per-file URL (`view`); requires
  `os_type` + `app_version`; TTL ~3h; mint just-in-time.
- `zip_url(meta) -> String` — server zip URL (`download/web`); registers the link
  key via `key/search` first (else `NO_SUCH_KEY`).
- `TransferMeta` / `FileEntry` — serializable value types.
- `ApiError` — `InvalidKey` / `Expired` / `PasswordProtected` / `Network` /
  `Unexpected`.

## fetch contract

- `Fetcher::new(api, FetchOptions)` — `concurrency` (default 8), `retries`
  (default 3).
- `fetch_transfer(meta, files, out_dir) -> DownloadReport` — bounded-concurrent
  per-file download with per-file error isolation; serializable ok/failed report.
- `fetch_file(meta, file, out_dir) -> PathBuf` — mint `view_url`, stream to
  `out_dir/file.path`, verify size, retry with backoff + re-mint; removes partial
  files on failure.
- `fetch_zip(meta, out_dir) -> PathBuf` — mint `zip_url`, single-stream save as
  `out_dir/{code}.zip` (no unzip yet).
- `FetchError` — `Api` / `Network` / `Io` / `SizeMismatch` / `HttpStatus` /
  `InvalidPath`.

## Decisions

- **Two-call, consumer-driven pagination** (`resolve_meta` then `list_files`):
  exposes page control for large transfers.
- **Configurable API base URL**: mock-testable without touching the network.
- **Parallelism = concurrent files** (one streaming GET each); per-file byte-range
  segmentation is deferred.
- **Zip minting registers the key first** (`key/search`), discovered live —
  `download/web` returns `NO_SUCH_KEY` otherwise. Per-file `view` needs no
  registration.
- **fetch downloads to disk** (per-file writes + size integrity + folder
  structure); the `extract` module keeps the deferred zip-processing.

## Known limitation (unconfirmed)

- Password detection relies on `has_password` in the `relay/query` response (the
  SPA maps `is_protected = has_password`). **Not yet verified against a real
  password-protected link.**

## Deferrals

- `extract`: streaming unzip, dedupe, CRC-32 integrity.
- Per-file byte-range segmentation; batch orchestration; resume.
