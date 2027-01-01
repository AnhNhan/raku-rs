---
id: rakuten-rs-cli
type: module-design
status: active
title: rakuten-rs CLI
parent: rakuten-rs-architecture
---

# rakuten-rs (CLI)

A thin front-end over the `rakuten-drive` core: resolve + download share links,
report results, return meaningful exit codes. No download logic of its own.

## Command contract

`rakuten-rs [OPTIONS] [LINKS]…`

- `LINKS` — full `…/dl/{code}` URLs or bare codes.
- `--out <DIR>` — output directory (default `.`).
- `--zip[=raw|extract]` — bare `--zip` saves the raw `.zip`; `--zip=extract`
  unzips as it downloads + CRC-32 verifies.
- `--concurrency <N>` — concurrent files per transfer (default 8).
- `--retries <N>` — retry attempts per file after the first try (default 3).
  URL minting has its own bounded, jittered budget in the core
  (`rakuten-drive-core` → api contract).
- `--zip-retries <N>` — restart attempts for a `--zip=extract` stream after the first
  try (default 2). Only stream-shaped failures restart; the tree is safe because the
  new pass skips what the dead pass placed.
- `--skip-existing` — resume: leave files already on disk at the expected size
  untouched. Per-file mode reports `skipped` per file (plus an `N ok, M skipped,
  K failed` summary and `skipped` in the `--json` detail); `--zip=extract` lists the
  transfer first and seeds a `ResumeIndex`, so a partly extracted folder is refilled
  instead of rewritten (stderr prints `resuming: N file(s) already on disk`, then a
  `kept <entry>` line per untouched entry).
- `--links-file <FILE>` — read links from a file (one per line).
- `--quiet` — silence progress.
- `--json` — print a machine-readable report (`{exit, results[link/exit/detail]}`)
  to stdout; human progress is suppressed so stdout stays pure JSON. Exit codes
  unchanged.

## Intake

Positional links + `--links-file`; if neither, read stdin (one link per line) when
piped. No links and a TTY stdin → usage error. Dedupes preserving order.

## Output layout

- Per-file and `--zip=extract` → `--out/<code>/` (per-transfer subfolder, internal
  structure preserved).
- Raw `--zip` → `--out/<code>.zip` (a single unextracted file, no subfolder).

## Behavior

- Per link: `resolve_meta`; then per-file → `list_all` pages +
  `fetch_transfer_with_progress`; raw zip → `fetch_zip`; `--zip=extract` →
  `extract_zip_stream_with` to `--out/<code>` (no temp archive; a dropped stream
  restarts up to `--zip-retries`, skipping the entries the dead pass placed, and on
  final failure the finished CRC-verified files stay).
- `list_all` walks `list_files` pages (200) until `file_count` is reached.
- Batch: per-link isolation; a bad link never aborts the others; returns the max
  exit code across links.
- Progress: per-link + per-file (per-entry in extract mode) on stderr; `--quiet`
  silences; stdout stays clean.
- Extract mode: CRC failures or a central-directory disagreement → exit 1; a
  truncated stream → exit 6. A file-count/byte-total mismatch (`check_against`)
  only warns — stderr line plus `count_check` / `warning` in the `--json` detail —
  and does not change the exit code.

## Exit codes

`0` ok · `1` incomplete/other · `2` usage (clap) · `3` invalid link · `4` expired ·
`5` password-protected · `6` network/API. Batch = max across links.

A per-file run whose failures are *all* Rakuten storage refusals (the service denying its
own objects — see `rakuten-drive-core`) exits `6`, not `1`: "retry when they recover"
rather than "some files are bad". Mixed outcomes stay `1`. The `--json` detail carries
`outages` alongside `succeeded` / `skipped` / `failed`, and stderr prints one `note:`
line about the outage instead of repeating the same message per file (after three, the
identical failures collapse to a single `… further files failing the same way` line).

## Boundary

- Depends on the core (`rakuten-drive`) + `clap` / `tokio`; no download logic.
- Wraps the core's public API; never reaches into internals.
