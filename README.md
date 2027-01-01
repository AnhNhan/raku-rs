# raku-rs

Native Rust downloader for public [Rakuten Drive](https://www.rakuten-drive.com/) share links (`https://www.rakuten-drive.com/dl/…`) — no browser, no Rakuten account.

Ships three front-ends over the same reusable core (`rakuten-drive`):

- **`rakuten-rs`** — scriptable CLI with parallel per-file downloads, streaming verified ZIP extraction, batch intake (args / `--links-file` / stdin), `--json` reports, and distinct exit codes.
- **`rakuten-ui`** — minimal cross-platform desktop UI built on Dioxus Native (Blitz/Vello, rustls-only, no webview) with single-instance hand-off and desktop launcher integration.
- **`rakuten-mcp`** — stdio Model Context Protocol (MCP) server exposing `resolve_link`, `list_files`, `download`, and `job_status` to AI-tooling hosts.

> **Unofficial client** — not affiliated with, endorsed by, or sponsored by Rakuten or Rakuten Drive. See [Disclaimer](#disclaimer).

---

## Install

### NixOS

Add the flake input and enable whichever faces you want:

```nix
{
  inputs.rakuten-rs.url = "github:AnhNhan/raku-rs";

  outputs = { nixpkgs, rakuten-rs, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        rakuten-rs.nixosModules.rakuten
        {
          programs.rakuten = {
            cli.enable = true;
            gui.enable = true; # installs rakuten-ui, .desktop entry, and hicolor SVG icon
            mcp.enable = true;
            defaultDownloadDir = "/srv/rakuten"; # writes /etc/rakuten-rs/config.toml (0444)
          };
        }
      ];
    };
  };
}
```

### Home Manager

```nix
{
  imports = [ inputs.rakuten-rs.homeManagerModules.rakuten ];

  programs.rakuten = {
    cli.enable = true;
    gui.enable = true;
    mcp.enable = true;
    defaultDownloadDir = "/home/you/Downloads/rakuten"; # writes ~/.config/rakuten-rs/defaults.toml
  };
}
```

### Nix profile / ad-hoc run

```bash
nix run github:AnhNhan/raku-rs -- https://www.rakuten-drive.com/dl/<CODE>
nix run github:AnhNhan/raku-rs#rakuten-ui
nix profile install github:AnhNhan/raku-rs#rakuten-ui
```

### Debian / Ubuntu (`.deb`) and Fedora / RHEL (`.rpm`)

Download the matching package from GitHub Releases (installs `rakuten-rs`, `rakuten-ui`, `rakuten-mcp`, the `.desktop` entry, and the SVG icon):

```bash
# Debian / Ubuntu
sudo apt install ./rakuten-rs-v0.1.0-amd64.deb

# Fedora / RHEL
sudo dnf install ./rakuten-rs-v0.1.0-x86_64.rpm
```

### Prebuilt archives (Linux, Windows, macOS)

Download the tarball (`.tar.gz`) or `.zip` from GitHub Releases and verify against `SHA256SUMS.txt`. A static `x86_64-unknown-linux-musl` build is provided for headless servers (`rakuten-rs` + `rakuten-mcp`).

### From source (Rust 1.96+)

```bash
# CLI only (pure Rust + rustls, no system GUI libs)
cargo install --path crates/rakuten-rs

# MCP server
cargo install --path crates/rakuten-mcp

# Desktop UI (on Linux requires fontconfig headers at build time)
cargo install --path crates/rakuten-ui
```

---

## Usage

### CLI (`rakuten-rs`)

```bash
# Parallel per-file download (default 8 concurrent files) to <out>/<CODE>/
rakuten-rs https://www.rakuten-drive.com/dl/<CODE>

# Stream server ZIP, unzip on the fly, verify CRC-32, and dedupe duplicate entries
rakuten-rs --zip=extract --out ~/Downloads https://www.rakuten-drive.com/dl/<CODE>

# Save the raw server-generated .zip archive without extracting
rakuten-rs --zip https://www.rakuten-drive.com/dl/<CODE>

# Batch from file or stdin, with machine-readable JSON output
rakuten-rs --links-file links.txt --json
cat links.txt | rakuten-rs --quiet

# Resume a partly finished run: files already on disk at their expected size
# are left untouched, so only the missing/failed ones are fetched
rakuten-rs --skip-existing --out ~/Downloads https://www.rakuten-drive.com/dl/<CODE>

# Resume a partly extracted folder (--zip=extract also honours --skip-existing)
rakuten-rs --zip=extract --skip-existing https://www.rakuten-drive.com/dl/<CODE>
```

Other flags: `--concurrency <N>` (parallel files, default 8), `--retries <N>`
(retry attempts per file, default 3) and `--zip-retries <N>` (restart attempts for
`--zip=extract`, default 2). URL *minting* has its own bounded, jittered retry
budget inside the core — the transfer service fails it intermittently (see
[Known server flakiness](#known-server-flakiness)).

**Exit codes** (batch runs return the highest code across links):
- `0` — OK
- `1` — Incomplete / IO / archive error
- `2` — Usage error
- `3` — Invalid share link
- `4` — Expired share link
- `5` — Password-protected (unsupported)
- `6` — Network error

### Known server flakiness

Rakuten Drive's private URL-mint endpoints (`view` for per-file, `download/web`
for the server ZIP) fail in two regimes, both confirmed live, both with the same
signature — HTTP 400 carrying `{"error":"403 Forbidden"}`, a raw upstream status where
the service otherwise reports its own `SENDY_ERR_*` codes:

- **Partial degradation.** The identical call succeeds seconds later; failure rates
  swing between 0% and ~70% over stretches of minutes with no per-file pattern. The
  core retries minting (8 attempts, jittered 0.1–4 s backoff, transient statuses only)
  and surfaces the server's body when the budget runs out. Remaining failures are
  per-file; re-run with `--skip-existing` to fetch only what is missing.
- **Full outage.** 100% failure for minutes at a time across every link — measured over
  120 s on three transfers owned by three different uploaders: 45/45 mint failures,
  while `relay/query`, `list` and `key/search` kept answering 200 from the same client
  IP on the same CloudFront distribution, and browser `Origin`/`Referer`/`User-Agent`
  headers changed nothing. That rules out an IP block, a per-link quota, and our request
  shape: their transfer host had lost access to its own storage. Only waiting helps.

So the core does both: it retries what looks like a hiccup, and it *stops* when it is
an outage. Consecutive failures are counted across all concurrent workers; past 20 the
endpoint is treated as down for 60 s, files fail fast with a
`rakuten drive service outage: …` message instead of grinding ~18 s of backoff each, the
CLI exits `6` (network/service) when every failure is that kind, and `--json` reports
`outages`.

Bulk intake therefore belongs on a schedule, not a prayer:

```bash
until rakuten-rs --skip-existing --quiet <CODE> <CODE> <CODE>; do
  echo "still refusing at $(date)"; sleep 600
done
```

### Desktop UI (`rakuten-ui`)

### Desktop UI (`rakuten-ui`)

Launch from your application menu (**raku-rs**) or terminal. Accepts the same startup flags as the CLI (`LINKS`, `--links-file`, `--out`, `--zip[=raw|extract]`, `--concurrency`, `--quiet`, `--skip-existing`) — the last one also lives in the Settings drawer as **Resume**, where it covers both per-file and Verified ZIP transfers. On Unix, launching a second instance forwards its arguments to the already-open window over a Unix socket in `$XDG_STATE_HOME/rakuten-rs/rakuten-ui.sock`.

### MCP Server (`rakuten-mcp`)

Run `rakuten-mcp` as a stdio MCP server in your client configuration. Exposed tools:
- `resolve_link` — inspect transfer metadata (file count, size, expiry)
- `list_files` — list files and relative paths in a share link
- `download` — start a background download job (`per-file`, `zip`, or `zip-extract`; optional `concurrency`, `skip_existing`)
- `job_status` — poll progress and completion results

---

## Configuration & Download Directory Precedence

All three front-ends share layered configuration for the default output directory (`[defaults].target_dir`):

```toml
# ~/.config/rakuten-rs/config.toml (user-owned)
[defaults]
target_dir = "/path/to/downloads"
```

Resolution order (highest to lowest):

1. Explicit flag / argument (`--out <DIR>` on CLI/UI, `out_dir` on MCP)
2. User config (`~/.config/rakuten-rs/config.toml`; in `rakuten-ui`, an explicit choice saved in `ui.toml` takes precedence over `config.toml`)
3. Per-user declarative layer (`~/.config/rakuten-rs/defaults.toml`, managed by Home Manager)
4. Per-machine declarative layer (`/etc/rakuten-rs/config.toml` on Unix, `%PROGRAMDATA%\rakuten-rs\config.toml` on Windows, managed by NixOS)
5. Fallback (`.` for CLI/MCP, `~/Downloads` for GUI)

---

## Development

```bash
nix develop
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
nix build .#checks.x86_64-linux.rakuten-module --no-link
```

---

## Disclaimer

This project is an independent, unofficial client and is not affiliated with, endorsed by, or sponsored by Rakuten or Rakuten Drive. All product names and trademarks belong to their respective owners.

You are solely responsible for how you use this software, including ensuring that you have the right to access and download any linked content and that your use complies with applicable laws, copyright regulations, and the Rakuten Drive Terms of Service. This software interacts with undocumented web endpoints that may change or break at any time, and is provided "as is", without warranty of any kind; the authors and contributors assume no liability for misuse, data loss, or any consequences resulting from its use.

---

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
