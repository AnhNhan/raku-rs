//! Bytes -> file tree.
//!
//! Direct per-file writes, or streaming zip extraction; dedupe of byte-identical
//! entries; integrity checks (size per-file, CRC-32 in zip mode); folder
//! structure preserved under the output directory.
