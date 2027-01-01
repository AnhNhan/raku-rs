---
id: rakuten-mcp-server
type: module-design
status: active
title: rakuten-mcp server
parent: rakuten-rs-architecture
---

# rakuten-mcp (MCP server)

A stdio Model Context Protocol server over the `rakuten-drive` core, for LLM /
tool hosts. No download logic of its own; the protocol layer is thin wrapping.

## Tools

- `resolve_link(link)` → transfer metadata JSON (`file_count`, `file_size`,
  `expires_at`, `summary`, …).
- `list_files(link)` → metadata + full file list JSON.
- `download(link, out_dir?, mode?, concurrency?, skip_existing?)` → `{ job_id, status }`
  immediately; `mode` = `per-file` (default) | `zip` | `zip-extract`; `skip_existing`
  resumes a partly downloaded transfer (per-file mode) or a partly extracted folder
  (`zip-extract`, via the core's `ResumeIndex`).
- `job_status(job_id)` → `{ status: running|completed|failed, total, done,
  failed, bytes_done, result?, error? }`. Per-file `result` also carries `outages` and
  `retry_later` — true when the failures were Rakuten's storage refusing us, which no
  amount of retrying now will change. For `zip-extract`, `result` also carries
  `count_check` (expected/actual files + bytes) and a `warning` when the tree is
  incomplete; status stays `completed`. A restarted stream pass re-reports entries it
  skipped, so the job counts each entry name once (`bytes_done` rewinds with the
  stream instead of overshooting).

## Decisions

- **Job-based downloads (start + poll).** `download` resolves the link eagerly —
  a bad link fails the call immediately — then spawns the transfer in the
  background; the client polls `job_status`. This keeps large transfers from
  blocking a tool call, which a synchronous tool would.
- **Logic in plain helpers, tools wrap them.** `meta_json` / `files_json` /
  `start_download` / `job_json` return `serde_json::Value` and are unit-tested
  against a wiremock API; `#[tool]` methods only convert to `CallToolResult`
  (`success`/`error` with a JSON text block).
- **`rmcp` with chrono off** (`default-features = false`; features: base64,
  macros, server, client, schemars, transport-io, transport-async-rw) — avoids
  RUSTSEC-2026-0543; the in-process duplex test uses the client feature.
- **Job state is in-memory only**; ids are per-process. stdout is the protocol
  channel — all diagnostics go to stderr.
- **Per-file jobs use the `out_dir/<code>/` subfolder convention**, matching the
  CLI; `zip-extract` runs the core's stream extractor (unzip-as-we-go).

## Boundary

- Deps: `rakuten-drive`, `rmcp`, `tokio`, `serde_json`. Speaks MCP over stdio.
- Deferrals: Streamable HTTP transport; job cancellation / persistence across
  restarts.
