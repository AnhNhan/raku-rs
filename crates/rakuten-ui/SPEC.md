---
id: rakuten-ui-desktop
type: module-design
status: active
title: rakuten-ui desktop window
parent: rakuten-rs-architecture
---

# rakuten-ui (desktop UI)

A minimal, cross-platform native desktop window over the `rakuten-drive` core,
built on Dioxus Native (Blitz / Vello) following the `../terabox-rs/` precedent.
Targets Linux, Windows, and (via native/CI builds) macOS universal (`x86_64` +
`aarch64`).

## Responsibility

Provide an intuitive graphical transfer console representing every `rakuten-rs`
CLI flag and intake path, without owning any download, archive, or verification
logic of its own.

## Error Classification

Failures are grouped by cause so a card says the right thing: `InvalidLink`,
`Expired`, `PasswordProtected`, `Network`, `Other`. Rakuten's storage refusals
(the core's outage errors) classify as **Network** — a degraded service to wait
out, not a broken link or a broken file.

## CLI Flag Representation

Every CLI option is both accepted on `rakuten-ui` startup (`rakuten-ui [OPTIONS]
[LINKS]…`, including `%U` from Linux desktop launchers) and represented directly
in the window:

- `LINKS` — multi-line link/code `<textarea>` with **Paste** (system clipboard)
  and **Clear**, deduping entries while preserving order.
- `--links-file <FILE>` — **Load links file…** button (`rfd` native file dialog)
  merging links from a newline-delimited file.
- `--out <DIR>` — editable destination path with **Browse…** (`rfd` native folder
  picker), **Open** (opens in `explorer` on Windows, `open` on macOS, `xdg-open`
  on Linux), and a live layout hint (`<out>/<code>/…` vs `<out>/<code>.zip`).
- `--zip[=raw|extract]` — 3-way **Download Mode** segmented selector:
  - **Direct files** *(default)* — concurrent per-file streaming + size check.
  - **Verified ZIP (extract)** *(`--zip=extract`)* — unzip-as-we-go (no temp
    archive): one "Downloading & extracting…" stage with per-file rows as
    entries land and progress against the API's file count, CRC-32 verification,
    and whitespace-variant duplicate collapse. A dropped stream restarts on its own
    (rows for entries the dead pass placed flip to `SKIP` instead of duplicating),
    and progress rewinds rather than overshooting. A file-count/byte-total mismatch
    shows an amber warning banner, but the job stays Done.
  - **Save raw ZIP** *(`--zip`)* — single-stream `<out>/<code>.zip`.
- `--concurrency <N>` — stepper (`1..=64`, default `8`) + quick presets
  (`1`, `4`, `8`, `16`), automatically disabled with an explanation when a
  single-stream ZIP mode is active.
- `--quiet` — custom **Quiet summary only** checkbox collapsing per-file rows
  while still surfacing errors automatically.
- `--skip-existing` — custom **Resume** checkbox (`--skip-existing` pill): a file
  already on disk at its expected size is left untouched and reported as `SKIP`
  in the per-file rows, so a partly finished transfer only refetches what is
  missing. Applies to per-file mode **and** to Verified ZIP (the extractor is
  seeded from the transfer's file list, so a partly extracted folder is verified
  and kept rather than rewritten); the hint explains that raw `.zip` ignores it.
  Persisted in `ui.toml`, accepted on startup, mirrored in the CLI preview.
  Rows are keyed by file name, so a stream restart updates a row instead of adding
  a second one.
- `--retries <N>` / `--zip-retries <N>` — not represented: the UI keeps the core's
  default retry budget (per-file retries, streamed-zip restarts, and the jittered
  URL-mint retries in `rakuten-drive`).
- **Equivalent CLI bar** — live monospace `rakuten-rs …` preview of the active
  flags and links with one-click **Copy CLI**.

## Cross-Platform & Renderer Notes

- **rustls-only, no webview, no OpenSSL:** `dioxus-native =0.8.0-alpha.4` is
  compiled with `default-features = false` and without `net` (`blitz-net` would
  pull `native-tls` / OpenSSL). Bundled SIL OFL fonts (`Space Grotesk`,
  `IBM Plex Sans`, `IBM Plex Mono`) load via `data-uri` `@font-face` rules.
- **Windows GUI subsystem:** `#![cfg_attr(all(not(test), target_os = "windows"),
  windows_subsystem = "windows")]` suppresses an extra console window on Windows.
- **Vendored Blitz fixes:** `vendor/blitz-dom` and `vendor/blitz-paint` patch
  scroll hit-test clipping, dropped `SlotMap` key flush liveness, and rounded
  zero-width border `NaN` angles on `0.3.0-beta.6`.
- **Headless E2E suite:** `src/e2e_tests.rs` drives the real `DioxusDocument` +
  `blitz-dom` layout/pointer hit-tester against `wiremock::MockServer` under
  `cargo test`, requiring no display server or network.

## Boundary

- Depends on `rakuten-drive` + `dioxus-native` / `rfd` / `arboard` / `clap` /
  `dirs` / `toml` / `tokio`.
- Never reaches into `rakuten-drive` private internals; `rakuten-drive` remains
  100% free of UI and CLI dependencies.
