//! Core engine for downloading Rakuten Drive share links.
//!
//! This crate is front-end-agnostic: it exposes a clean async API returning
//! plain, serializable data and typed errors, with no CLI or terminal
//! dependencies. The `rakuten-rs` binary is one front-end over it.
//!
//! See `architecture.md` (spec `rakuten-rs-architecture`) for the topology and
//! the confirmed, anonymous download mechanism.

pub mod api;
pub mod config;
pub mod extract;
pub mod fetch;
pub mod stream;

/// Workspace package version shared across front-ends.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Responsibility and non-affiliation disclaimer surfaced by CLI and UI front-ends.
pub const DISCLAIMER: &str = "Unofficial client — not affiliated with, endorsed by, or sponsored by Rakuten or Rakuten Drive. You are solely responsible for ensuring you have the right to download any linked content and complying with applicable laws and the Rakuten Drive Terms of Service. Built against undocumented web endpoints; provided \"as is\", without warranty of any kind.";

/// Version string paired with a wrapped disclaimer for `--version` / `-V` output.
pub const VERSION_WITH_DISCLAIMER: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\n\n",
    "Unofficial client — not affiliated with, endorsed by, or sponsored by Rakuten or Rakuten Drive.\n",
    "You are solely responsible for ensuring you have the right to download any linked content and\n",
    "complying with applicable laws and the Rakuten Drive Terms of Service.\n",
    "Built against undocumented web endpoints; provided \"as is\", without warranty of any kind.",
);
