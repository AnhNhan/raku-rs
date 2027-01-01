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
- **fetch** (implemented) — download to disk (per-file parallel, zip save, or
  zip byte streaming).
- **extract** (implemented) — unzip a finished archive (library / test path),
  CRC-32 verify, dedupe byte-identical entries, keep+report collisions; owns the
  shared dedupe rules and `ExtractReport`.
- **stream** (implemented) — unzip-as-we-go from a live download: framing
  parser for the server zip, per-entry streaming CRC-32 + SHA-256,
  central-directory cross-check, no temp archive.

## Boundary

- No Rakuten account / login; the path is anonymous.
- Depends on `reqwest` (rustls), `tokio`, `futures`, `serde`, `thiserror`, `zip`,
  `flate2`, `crc32fast`, `sha2`; no front-end / terminal crates. Results are
  `Serialize` so any front-end can consume them.
- `fetch` writes under the caller's output dir, creating subdirs and rejecting
  path traversal so a malicious entry can't escape the output directory.

## api contract

- `ApiClient::new()` / `with_api_base(url)` — configurable base URL (mock-testable).
- `resolve_meta(input) -> TransferMeta` — full `…/dl/{code}` URL or bare code;
  calls `relay/query`.
- `list_files(meta, start_pos, end_pos) -> Vec<FileEntry>` — one **inclusive**
  page; the consumer paginates via `meta.file_count`.
- `list_all_files(meta) -> Vec<FileEntry>` — walks `list_files` pages for the
  whole list (shared by every front-end).
- `view_url(meta, file) -> String` — presigned per-file URL (`view`); requires
  `os_type` + `app_version`; TTL ~3h; mint just-in-time.
- `zip_url(meta) -> String` — server zip URL (`download/web`); registers the link
  key via `key/search` first (else `NO_SUCH_KEY`).
- **Minting is retried, and an outage is recognised.** Both endpoints (and
  `key/search`) answer `400 {"error":"403 Forbidden"}` — a raw upstream status passed
  through where the service otherwise speaks in `SENDY_ERR_*`, so it means their
  storage refused us, not that our request was wrong. `MintPolicy { attempts,
  base_backoff, max_backoff, outage_threshold, outage_cooldown }` (defaults: 8
  attempts, 200 ms doubling to a 4 s cap, jittered so concurrent workers don't
  stampede; breaker at 20 consecutive failures for 60 s) governs it. Only transient
  statuses (`400`/`408`/`429`/`5xx`) **whose body is an upstream denial** retry:
  permanent statuses (`401`/`403`/`404`) and definitive `SENDY_ERR_*` answers (e.g.
  `SENDY_ERR_LINK_NO_SUCH_KEY`) fail at once, because another attempt returns the
  same bytes. `ApiClient::with_mint_policy` overrides
  (tests use `MintPolicy::once()` to count requests).
- **Outage breaker.** Failures are counted process-wide (`Arc<MintHealth>` shared by
  every `ApiClient` clone, so all concurrent workers trip together): at
  `outage_threshold` mints fail locally for `outage_cooldown` instead of spending
  ~18 s of backoff on each of a thousand files during an outage that cannot clear
  inside the run; after the cooldown the next call probes again and any success
  closes the breaker. `in_outage()` / `mint_failures()` expose the state.
- `TransferMeta` / `FileEntry` — serializable value types.
- `ApiError` — `InvalidKey` / `Expired` / `PasswordProtected` / `Network` /
  `Unexpected` / `UpstreamDenied` / `OutageBackoff`. `Unexpected` carries
  `"view status 400 Bad Request: {body}"` — the server's own reason, truncated, because
  the bare status is meaningless here. The last two are the outage pair
  (`is_outage()`): a refusal observed now, and a refusal while the breaker is open.
  Their messages start with the public constant `OUTAGE_PREFIX`, which is the contract
  front-ends (and scripts) key on to distinguish "Rakuten is refusing us — retry
  later" from "this link is bad".

## fetch contract

- `Fetcher::new(api, FetchOptions)` — `concurrency` (default 8), `retries`
  (default 3), `zip_retries` (default 2 — streamed-zip restarts, see the stream
  contract), `stream_idle_timeout` (default 30 s — a `read_timeout` that bounds a
  **stalled** body, never the length of a legitimate multi-GB transfer),
  `skip_existing` (default false).
- `fetch_transfer(meta, files, out_dir) -> DownloadReport` — bounded-concurrent
  per-file download with per-file error isolation; serializable ok/failed report.
- `fetch_transfer_with_progress(…, on_result)` — as above, calling `on_result` per
  completed file (for progress); `fetch_transfer` delegates with a no-op.
- `fetch_transfer_with_events(…, on_bytes, on_result)` — as above, additionally
  reporting streaming byte deltas (`on_bytes(delta)`, negative on retry rollback).
- `fetch_file(meta, file, out_dir) -> PathBuf` — mint `view_url`, stream to
  `out_dir/file.path`, verify size, retry with backoff + re-mint; removes partial
  files on failure.
- **Resume with `skip_existing`** — when set, a file already on disk at exactly
  `file.size` is never minted or fetched, and reports `Outcome::Skipped` (partial
  files cannot linger: failures remove them, so a size match means "done").
- `DownloadReport::succeeded()` / `failed()` / `skipped()` / `placed()` — counts;
  `placed()` = ok + skipped (files now on disk).
- `fetch_zip(meta, out_dir) -> PathBuf` — mint `zip_url`, single-stream save as
  `out_dir/{code}.zip`.
- `fetch_zip_with_progress(meta, out_dir, on_progress) -> PathBuf` — as above,
  reporting `(written, content_length)` as bytes stream in.
- `fetch_zip_chunks(meta, on_chunk)` — stream the server zip's bytes to an async
  callback, writing no file (the transport for `stream::extract_zip_stream`).
  No retries **here** (restarting is `stream`'s job — it owns the resume index that
  makes a second pass idempotent), no size check (the server sends no
  `Content-Length`); the callback returns `false` to stop early without error.
- `FetchError` — `Api` / `Network` / `Io` / `SizeMismatch` / `HttpStatus` /
  `InvalidPath`, plus `is_outage()`: an outage error ends a file's retry loop at once
  (per-file and raw-zip paths) rather than spending the remaining attempts on it.
- `DownloadReport::outages()` — how many failures were the service refusing us
  (counted via `OUTAGE_PREFIX`), so a front-end can report "retry later" once.

## extract contract

- `extract_zip(zip_path, out_dir) -> ExtractReport` (blocking; run via
  `spawn_blocking`). Opens the downloaded archive via `ZipArchive` (central
  directory), verifies each entry's CRC-32 on read, dedupes byte-identical entries
  (names equal or whitespace-variant, keeps the cleaner name), keeps both +
  reports same-name/different-content collisions, preserves folder structure,
  rejects zip-slip paths.
- `ExtractReport` — `extracted` / `deduped` / `renamed` / `unchanged` /
  `crc_failed` / `skipped_unsafe`.
- `ExtractReport::check_against(meta) -> CountCheck` — compares the kept tree
  (`unique_files()` = extracted + renamed + unchanged, and `bytes`) against
  `meta.file_count` / `file_size`; `CountCheck::ok()` = files and bytes both match.
  Front-ends warn on a mismatch (decision in `rakuten-rs-architecture`); it does not
  gate success.
- `ExtractError` — `Io` / `Zip` / `UnsafePath`.

## stream contract

- `StreamExtractor::new(out_dir, on_entry)` / `with_resume(out_dir, on_entry,
  resume)` / `feed(chunk)` / `finish()` / `placed()` —
  incremental parser for the server zip (blocking file I/O). Stored +
  data-descriptor entries end where a descriptor's sizes equal the bytes seen
  and the next record signature follows; the CRC-32 is checked separately so a
  corrupt entry is reported (`crc_failed`), not fatal to framing. Deflate
  self-terminates; known-size entries read exactly. Entries stream into
  `.rakuten-part-N` files (removed on any failure/drop) and are renamed into
  place once verified, under `extract`'s dedupe rules.
- `ResumeIndex` (`name → expected size`, whitespace-normalized) — entries the
  caller vouches for as already on disk. For those the extractor still reads the
  stream (framing + CRC need the bytes) but opens **no** part file, reporting
  `EntryOutcome::Unchanged`; if the archive's own size disagrees with the indexed
  one the entry is reported `crc_failed` rather than trusted. Built from the
  transfer's file list (`ResumeIndex::from_files`, ambiguous same-name/different-size
  entries are dropped) or from a dead pass's `placed()`.
- `extract_zip_stream(fetcher, meta, out_dir, on_entry, on_bytes) -> ExtractReport`
  / `extract_zip_stream_with(…, resume)` — async unzip-as-we-go: a bounded channel
  carries chunks from the fetch loop into a `spawn_blocking` extractor
  (backpressure keeps memory at a few chunks; blocking I/O stays off the runtime).
  A fetch error wins over the extractor's symptomatic `Truncated`; an extractor
  error stops the fetch. `on_bytes(delta)` is **signed**: a restart reports the
  negative of what the dead pass received, so a front-end's counter tracks one
  archive instead of overshooting.
- **A dropped stream restarts**, up to `FetchOptions::zip_retries`: each pass seeds
  its `ResumeIndex` with everything the previous passes placed, so nothing already
  on disk is rewritten. Only stream-shaped failures restart (`ZipStreamError::Fetch`,
  `ExtractError::Truncated`); `Malformed` / `Unsupported` / `Io` return immediately —
  a retry would reproduce them. The endpoint ignores `Range`, so a restart
  re-downloads from byte 0: it protects the tree and the disk, not the bandwidth.
- `ZipStreamError` — `Fetch(FetchError)` | `Extract(ExtractError)`.
- `EntryEvent` / `EntryOutcome` — per-entry callback as each entry completes:
  extracted / unchanged / renamed / deduped / crc-failed / skipped-unsafe / directory.
  An entry can be reported more than once across passes (extracted, then unchanged);
  front-ends key their rows by name.
- `ExtractReport.central_directory_ok` — the trailing central directory agrees
  with every entry read from the stream (names, CRC-32s, sizes, count); front-ends
  treat a disagreement as incomplete, like CRC failures.

## Decisions

- **Two-call, consumer-driven pagination** (`resolve_meta` then `list_files`):
  exposes page control for large transfers.
- **Configurable API base URL**: mock-testable without touching the network.
- **Transport failures are tested against a raw HTTP server**
  (`tests/stream_transport.rs`): a mock that can only reply with a complete body cannot
  express the failures that matter here — a connection that dies mid-entry (promised
  `Content-Length` never delivered) and one that stalls with the socket open. Both are
  driven by a `TcpListener` fixture, which also proves a restart completes the tree
  without rewriting the entries the dead pass placed.
- **Parallelism = concurrent files** (one streaming GET each); per-file byte-range
  segmentation is deferred.
- **Zip minting registers the key first** (`key/search`), discovered live —
  `download/web` returns `NO_SUCH_KEY` otherwise. Per-file `view` needs no
  registration.
- **fetch downloads to disk** (per-file writes + size integrity + folder
  structure); `extract` handles the zip path.
- **Zip extraction is unzip-as-we-go**: the server zip uses data descriptors +
  stored entries (local-header CRC/sizes are 0), which `zip::ZipStreamReader`
  rejects; `stream` parses the framing itself and extracts from the live byte
  stream — no temp archive (on Linux tmpfs a temp zip also costs RAM proportional
  to the archive). The trailing central directory is cross-checked against every
  entry so framing and CRCs are fully verified. `extract_zip` (seekable) remains
  for finished archives.
- **Streaming zip restarts, because it is now idempotent.** It used to be
  fail-fast: re-running the generated stream over placed files risked
  collision-renamed duplicates. `ResumeIndex` removes that — a restart re-reads
  those entries and writes nothing (`EntryOutcome::Unchanged`), so failures are
  retried up to `FetchOptions::zip_retries` with the pass's own placements carried
  forward. Non-retryable causes (malformed archive, unsupported feature, local I/O)
  still return at once, and on final failure the finished CRC-verified files stay
  while the in-flight part file is removed.

## Known limitation (unconfirmed)

- Password detection relies on `has_password` in the `relay/query` response (the
  SPA maps `is_protected = has_password`). **Not yet verified against a real
  password-protected link.**

## Deferrals

- Per-file byte-range segmentation; resume **within** one archive stream (the
  endpoint ignores `Range`, so a restart always re-downloads from byte 0).
