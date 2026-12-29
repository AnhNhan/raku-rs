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
