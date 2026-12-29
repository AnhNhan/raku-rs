# rakuten-rs

Native Rust downloader for public [Rakuten Drive](https://www.rakuten-drive.com/) share links (`https://www.rakuten-drive.com/dl/…`) — no browser, no Rakuten account.

Ships three front-ends over the same reusable core (`rakuten-drive`):

- **`rakuten-rs`** — scriptable CLI with parallel per-file downloads, streaming verified ZIP extraction, batch intake (args / `--links-file` / stdin), `--json` reports, and distinct exit codes.
- **`rakuten-ui`** — minimal cross-platform desktop UI built on Dioxus Native (Blitz/Vello, rustls-only, no webview) with single-instance hand-off and desktop launcher integration.
- **`rakuten-mcp`** — stdio Model Context Protocol (MCP) server exposing `resolve_link`, `list_files`, `download`, and `job_status` to AI-tooling hosts.

> Unofficial client; not affiliated with Rakuten.

---

## Install

### NixOS

Add the flake input and enable whichever faces you want:

```nix
{
  inputs.rakuten-rs.url = "github:AnhNhan/rakuten-rs";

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
nix run github:AnhNhan/rakuten-rs -- https://www.rakuten-drive.com/dl/<CODE>
nix run github:AnhNhan/rakuten-rs#rakuten-ui
nix profile install github:AnhNhan/rakuten-rs#rakuten-ui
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

### From source (Rust 1.91+)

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
```

**Exit codes** (batch runs return the highest code across links):
- `0` — OK
- `1` — Incomplete / IO / archive error
- `2` — Usage error
- `3` — Invalid share link
- `4` — Expired share link
- `5` — Password-protected (unsupported)
- `6` — Network error

### Desktop UI (`rakuten-ui`)

Launch from your application menu (**Rakuten RS**) or terminal. Accepts the same startup flags as the CLI (`LINKS`, `--links-file`, `--out`, `--zip[=raw|extract]`, `--concurrency`, `--quiet`). On Unix, launching a second instance forwards its arguments to the already-open window over a Unix socket in `$XDG_STATE_HOME/rakuten-rs/rakuten-ui.sock`.

### MCP Server (`rakuten-mcp`)

Run `rakuten-mcp` as a stdio MCP server in your client configuration. Exposed tools:
- `resolve_link` — inspect transfer metadata (file count, size, expiry)
- `list_files` — list files and relative paths in a share link
- `download` — start a background download job (`per-file`, `zip`, or `zip-extract`)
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

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
