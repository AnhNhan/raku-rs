---
id: rakuten-rs-architecture
type: architecture-design
status: active
title: rakuten-rs — architecture
depends-on: [rakuten-rs-goal]
---

# rakuten-rs — architecture

> A reusable Rust core that turns a Rakuten Drive share link into a verified,
> deduped file tree — with a CLI and a minimal cross-platform desktop UI.

## Drivers

- Functional scope lives in the goal (`rakuten-rs-goal`); this doc owns the
  topology and cross-cutting decisions.
- Rakuten Drive has **no public API** — the tool rides the same private web API
  the browser SPA uses, reverse-engineered and liable to change without notice.
- The download engine must be an **exportable, reusable library crate**; the CLI
  is one front-end, not the product itself.

## Confirmed download mechanism

Reverse-engineered from the live SPA bundle and a real-download HAR, then verified
live with plain HTTP — **no auth, no cookies, no reCAPTCHA**:

1. `POST api.rakuten-drive.com/transfer/v1/key/relay/query/{code}` `{}` →
   `transfer_id`, `server` (the transfer host), `file_count`, `file_size`,
   `expires_at`.
2. `GET {server}v1/link/{code}/list?start_pos&end_pos&transfer_id` → paginated
   file list: `path` (name), `size`, `key` (storage object key), `downloadable`.
3. Fetch bytes via one of two anonymous transports:
   - **Per-file:** `POST {server}v1/link/{code}/view`
     `{path,size,os_type,app_version}` → a presigned CloudFront URL for that
     file. **Supports HTTP Range (206).** URLs are short-lived (`Expires`, ~3h) —
     mint just-in-time.
   - **Zip-all:** first register the link key via
     `POST api.rakuten-drive.com/transfer/v1/key/search/{code}` (else the next
     call returns `NO_SUCH_KEY`), then
     `POST {server}v1/link/{code}/download/web` `{transfer_id,…}` → one
     server-generated zip URL. **Ignores Range** (single-stream), but each entry
     carries CRC-32.

The reCAPTCHA-Enterprise / Firebase-App-Check / Cognito traffic the SPA also emits
belongs to other features (upload, S3-direct) — **not** required for this download
path. That resolves the earlier "no browser" feasibility risk.

**Minting fails in two distinct ways (both confirmed live).** The two URL-mint
calls — `view` and `download/web` (and the `key/search` that gates the latter) —
answer `400 {"error":"403 Forbidden"}`, a raw upstream status passed through where
the service otherwise speaks in its own `SENDY_ERR_*` codes. Two regimes:

* *Partial* — the same request succeeds seconds later, no file is deterministically
  broken, minutes swing between ~0% and ~70% failure. A bounded, jittered **mint
  retry budget** (`api::MintPolicy`, default 8 attempts, 200 ms → 4 s) absorbs it;
  what survives is a per-file failure, recoverable with `--skip-existing`.
* *Total* — 100% failure for minutes at a time across every link (three links owned
  by different uploaders polled for 120 s: 45/45 failures), while `relay/query`,
  `list` and `key/search` keep returning 200 **from the same client IP against the
  same CloudFront distribution**, and browser `Origin` / `Referer` / `User-Agent`
  headers change nothing. So it is neither an IP block, a per-link quota, nor our
  request shape: the transfer host has lost access to its own storage. Retrying
  cannot fix it — only waiting can.

Every mint keeps the server's body in the error text, and both regimes report
through one marker (`api::OUTAGE_PREFIX`) so front-ends can tell "Rakuten is
refusing us" from "this link is bad".

## System shape

A Cargo workspace with four crates:

- **`rakuten-drive` — the core library crate (exportable).** The download engine
  and public API: resolve a share link to metadata + file list, then download a
  transfer (per-file parallel or zip stream) with dedupe + integrity. Async,
  front-end-agnostic, returning plain serializable results and typed errors; no
  CLI / terminal / UI dependencies. Internally:
  - **api** — the private-API client: resolution (relay/query + list) and URL
    minting (view / download/web, the latter needing key/search first) through a
    jittered retry budget for the server's intermittent mint failures; owns the
    anonymous handshake and presigned-URL expiry.
  - **fetch** — download to disk: per-file parallel (size-verified, retried,
    per-file isolated, streaming byte progress, optional `skip_existing` resume),
    zip save as a single `.zip`, or the zip's bytes streamed to a consumer (no file;
    a stalled body is cut by an idle timeout rather than hanging).
  - **extract** — unzip a finished archive (ZipArchive), CRC-32 verify, dedupe
    byte-identical entries, keep+report collisions; owns the shared dedupe rules
    and report type.
  - **stream** — unzip-as-we-go: a framing parser for the server zip (stored /
    deflated entries with data descriptors), streaming CRC-32 + SHA-256 per
    entry, central-directory cross-check; `extract_zip_stream` drives it from a
    live download with no temp archive, restarting a dropped stream over an
    index of what is already on disk (`ResumeIndex`).
- **`rakuten-rs` — the CLI binary crate.** A thin front-end over the core: link
  intake (args / file / stdin), `--out`, `--zip[=raw|extract]`, `--concurrency`,
  `--retries`, `--zip-retries`, `--skip-existing`, `--quiet`, per-transfer subfolders,
  progress to stderr, distinct exit codes. See `rakuten-rs-cli`.
- **`rakuten-ui` — the minimal desktop UI crate.** A cross-platform Dioxus Native
  (Blitz / Vello) window for Linux, Windows, and macOS universal (`lipo`). Exposes
  every CLI flag intuitively (`LINKS`, `--links-file`, `--out`,
  `--zip[=raw|extract]`, `--concurrency`, `--quiet`, `--skip-existing`), accepts
  the same CLI flags on launch, and renders a live equivalent `rakuten-rs` command
  preview. See `rakuten-ui-desktop`.
- **`rakuten-mcp` — the MCP server binary crate.** A stdio MCP server (official
  `rmcp` SDK) exposing `resolve_link`, `list_files`, `download`, `job_status`.
  Downloads are background jobs (start + poll) so long transfers don't block a
  tool call; logic lives in plain helpers wrapped as `CallToolResult`s. See
  `rakuten-mcp-server`.

The core's public API is the boundary: every front-end wraps it without
reaching into internals, and dependencies run one way (CLI / UI / MCP → core).

## Decisions

- **Exportable core crate.** Workspace = core lib (`rakuten-drive`) + CLI bin
  (`rakuten-rs`). The core is publishable / reusable on its own; the CLI depends
  on it, never the reverse.
- **Front-end-agnostic core.** The core exposes a clean async API returning plain
  serializable data with no CLI / terminal types — the download engine is
  reusable, and the CLI is just one front-end.
- **Two transports, one flag.** Default **per-file**: a presigned URL per file,
  concurrent + Range, written straight to disk (no zip → none of the malformed
  zip dupes). `--zip=extract` (verified mode): stream the server zip
  (single-stream, no Range) and **unzip as it downloads** — no temp archive.
  The server zip's data descriptors + stored entries defeat `zip`'s own stream
  reader, so the core parses the framing itself (`stream`; contract in
  `rakuten-drive-core`). A dropped stream restarts (bounded, `--zip-retries`) and a
  restarted pass skips the entries the dead pass already placed. Bare `--zip` saves
  the raw `.zip`.
- **Parallel via per-file Range.** Concurrent files and/or byte ranges, bounded by
  a concurrency flag. The zip path is single-stream by server behavior.
- **Integrity per mode.** Per-file: verify size against the list (+ TLS); no
  server content-hash exists (ETag is multipart, key ≠ content hash). Zip mode:
  verify each entry's CRC-32.
- **Retry minting, not the bytes.** The intermittent mint failure lives on the
  tiny JSON call, so it gets its own budget there (`api::MintPolicy`) instead of
  burning a whole download attempt (re-mint + re-transfer + re-verify) per
  hiccup. Retrying the *bytes* stays cheap (`fetch.retries`, default 3).
- **A breaker, not infinite patience, for the total regime.** 8 mint attempts × 3 file
  retries × 1000 files is ~40 minutes of backoff that yields nothing while the host cannot
  reach its storage, so consecutive failures are counted **process-wide** (an
  `Arc<MintHealth>` shared by every `ApiClient` clone, hence by all concurrent workers): at
  `outage_threshold` (default 20) the breaker opens and mints fail locally for
  `outage_cooldown` (default 60 s), then probe again — one success closes it. Two
  consequences front-ends rely on: an outage error ends that file's retry loop immediately
  (`FetchError::is_outage`), and it belongs to the network error class, so a batch says
  "service down, retry later" instead of "1000 files failed".
- **Streamed extraction restarts because it is idempotent.** Rewinding a 10 GB
  archive used to be unthinkable, so `--zip=extract` was fail-fast. The extractor
  now keeps a `ResumeIndex` (name → size): on a restart the dead pass's placements
  are re-read but **never rewritten**, so a second pass costs bandwidth only (the
  endpoint ignores `Range`), never the tree. Restarts are bounded (`zip_retries`,
  default 2) and only for stream-shaped failures — a malformed archive or a local
  I/O error returns at once, because a retry would reproduce it. The same index,
  seeded from the transfer's file list, makes `--skip-existing` resume a partly
  extracted folder across runs. Front-ends receive negative `on_bytes` deltas so a
  restart rewinds their progress instead of overshooting.
- **Completeness check warns, not fails.** Verified mode compares the extracted
  tree against the transfer totals (`ExtractReport::check_against`): unique files
  vs `file_count`, kept bytes vs `file_size`. Confirmed live that both count
  **unique** files (the per-file list has no duplicates; the zip's byte-identical
  duplicate entries are a generator artifact dedupe removes), so a correct
  extraction matches. A mismatch is surfaced as a warning in every front-end but
  does not fail the job — CRC / central-directory agreement still gate success.
- **Dedupe identical bytes.** Collapse byte-identical entries whose names match
  exactly or differ only by whitespace; keep the cleaner name; never silently
  overwrite differing content (keep both, report). Most relevant to the zip path.
- **Per-link isolation.** A bad/expired/protected link never aborts the batch;
  meaningful exit codes.

## Invariants

- No Rakuten account / login; the core never authenticates as a user.
- The core crate has no CLI / terminal dependencies; results are plain
  serializable data.
- Never silently overwrite a differing file; dedupe only byte-identical content.
- Files preserve the transfer's folder structure under the output directory.

## Out of scope

- Account / My Links management, upload, saving into your own drive (per goal).
- Password-protected links (excluded by decision).
- Resume of interrupted downloads (deferred by the user).
