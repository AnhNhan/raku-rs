---
id: rakuten-rs-goal
type: goal-and-requirements
status: active
title: rakuten-rs — Rakuten Drive share-link downloader
---

# rakuten-rs

> Download Rakuten Drive share links from the terminal — no browser, no account.

## Overview

rakuten-rs is a Rust command-line tool that downloads files from Rakuten Drive
share links (`https://www.rakuten-drive.com/dl/…`, the links managed under
*My Links*) straight to local disk. It replaces the manual browser flow of
opening each link and clicking **Download**. No Rakuten account and no browser
are required — share links are publicly downloadable.

## Problem

The maker receives Rakuten Drive share links and today fetches them by opening
each `dl/…` link in a browser and clicking Download (per-file, or "Download all"
as a ZIP). That breaks down in these ways:

- **Many links, one at a time.** Fetching each link through the browser is slow,
  manual work; there is no way to paste a batch and walk away.
- **Large downloads are unreliable.** Big transfers stall or fail with no way to
  resume, and the download-all ZIP is fragile.
- **No way to automate.** Downloads can't run scripted or headless (server, cron,
  another tool) where no browser exists.
- **Too slow.** Browser downloads are slower than they could be; there is no
  parallel or segmented downloading.
- **ZIP-then-extract dance.** The browser hands you a `.zip` you must then
  extract by hand — an extra step and double the disk churn.
- **Rakuten's ZIP is malformed.** It carries byte-identical duplicate entries
  under the same filename, sometimes with an extra space in the name.

## Capabilities

What the first build does:

- **Download a share link.** Given a `rakuten-drive.com/dl/…` link, fetch every
  file and folder in the transfer to local disk, preserving the folder structure
  — no browser, no Rakuten account. Files land under `--out` (default: current
  directory), in a per-transfer subfolder.
- **Extract as we download.** Files appear on disk as they arrive — written
  directly in the default per-file mode, and unzipped from the live archive
  stream in verified mode. No intermediate `.zip` left to extract by hand or
  clean up.
- **Dedupe identical bytes.** Collapse byte-identical duplicate entries whose
  names match exactly or differ only by extra whitespace, keeping one copy under
  the cleaner name. Same name with different content is never silently
  overwritten — both are kept and reported.
- **Integrity.** Check each file as it lands: size against the file list in
  per-file mode; the archive entry's CRC-32 in verified mode, plus the extracted
  tree's file count and byte total against the transfer. Flag mismatches.
- **Verified mode.** `--zip=extract` streams the server zip (single-stream) and
  unzips it as it downloads, verifying each file's CRC-32 — for when content
  checksums matter more than speed. Bare `--zip` saves the raw `.zip` without
  extracting.
- **Batch.** Accept many links in one run — as arguments, from a file, or piped
  via stdin.
- **Parallel.** Download files (and byte ranges) concurrently for speed.
- **Scriptable.** Non-interactive and headless, with meaningful exit codes and a
  `--json` report mode, so it runs from cron, scripts, and other tools.
- **Automation interface.** An MCP server (Model Context Protocol, stdio)
  exposes the core to AI-tooling hosts: `resolve_link`, `list_files`, `download`
  (background job), `job_status`.
- **Clear failures.** Expired or invalid links are reported per link; one bad
  link does not stop the rest of a batch. Password-protected links are reported
  as unsupported.

No login: the tool never authenticates. Managing your own My Links or saving
files into your own drive is out of scope; password-protected links are excluded
by decision.

## Tech Notes

- **Rust workspace: an exportable core library crate plus a thin CLI binary.**
  The core (`rakuten-drive`) is the reusable download engine with a clean async
  API; the CLI (`rakuten-rs`) wraps it. Async HTTP client + CLI argument parsing;
  exact crates chosen at build time. See `rakuten-rs-architecture`.
- **No public API.** Rakuten Drive exposes no public API for share links; the
  tool calls the same private web endpoints the browser SPA uses (the community
  Rust client talks to a `forest.sendy.jp` backend). These endpoints are
  reverse-engineered and may change without notice — the main maintenance risk.
- **Parallel via per-file Range (confirmed).** Each file's presigned URL supports
  HTTP Range, so per-file downloads run concurrently; the server's zip-all URL is
  single-stream (ignores Range). See `rakuten-rs-architecture`.

## Alternatives Considered

- **[sim1222/rakuten-drive-cui](https://github.com/sim1222/rakuten-drive-cui)** —
  Rust CLI for your own drive via refresh-token auth; no public share-link
  download, and a known multipart-upload bug.
- **[OpenList RakutenDrive driver](https://github.com/OpenListTeam/OpenList/pull/2084)** —
  Go authenticated storage driver (list/link/mkdir/move) for mounting your own
  drive; not a share-link downloader.

Neither downloads public `dl/…` links without an account — the niche rakuten-rs
fills.
