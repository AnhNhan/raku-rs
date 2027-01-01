//! Extract a downloaded zip archive into a file tree, with CRC-32 verification
//! and dedupe of byte-identical entries.
//!
//! [`extract_zip`] works on a finished archive on disk (central directory, seekable).
//! The server-generated zip uses data descriptors + stored entries (local-header
//! CRC/sizes are 0), which `zip`'s own stream reader rejects; the sibling
//! [`crate::stream`] module extracts that format as it downloads, with no temp archive.
//! Both share this module's dedupe rules and [`ExtractReport`].

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::api::TransferMeta;

/// Errors surfaced while extracting an archive.
#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("unsafe path in archive: {0}")]
    UnsafePath(String),
    #[error("malformed zip stream: {0}")]
    Malformed(String),
    #[error("unsupported zip feature: {0}")]
    Unsupported(String),
    #[error("zip stream ended early: {0}")]
    Truncated(String),
}

/// Serializable summary of an extraction run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtractReport {
    /// Files written (first occurrence of each name).
    pub extracted: usize,
    /// Byte-identical duplicates collapsed.
    pub deduped: usize,
    /// Same-name / different-content collisions kept under a disambiguated name.
    pub renamed: usize,
    /// Entries whose bytes were already on disk (stream restart or `--skip-existing`):
    /// received, checked against the archive, and **not rewritten**. Counted as kept.
    pub unchanged: usize,
    /// Entries whose CRC-32 did not match (skipped).
    pub crc_failed: Vec<String>,
    /// Entries with unsafe paths (skipped).
    pub skipped_unsafe: Vec<String>,
    /// Bytes of the files kept on disk (`extracted` + `renamed` + `unchanged`).
    pub bytes: u64,
    /// File entries present in the archive, duplicates included.
    pub archive_entries: usize,
    /// The archive's central directory agrees with every entry read from the stream
    /// (names, CRC-32s, sizes, entry count).
    pub central_directory_ok: bool,
}

/// How the extracted tree compares with the transfer's `relay/query` totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountCheck {
    pub expected_files: u64,
    pub actual_files: u64,
    pub expected_bytes: u64,
    pub actual_bytes: u64,
}

impl CountCheck {
    /// Unique files on disk equal the API's `file_count`.
    pub fn files_match(&self) -> bool {
        self.expected_files == self.actual_files
    }

    /// Bytes on disk equal the API's `file_size`.
    pub fn bytes_match(&self) -> bool {
        self.expected_bytes == self.actual_bytes
    }

    /// Both totals match: the extracted tree is complete against the transfer.
    pub fn ok(&self) -> bool {
        self.files_match() && self.bytes_match()
    }
}

impl ExtractReport {
    /// Files kept on disk: the archive's entries minus the generator's duplicate
    /// entries (same name or whitespace-only variants with identical bytes). Differing
    /// content under one name is kept, so it counts.
    pub fn unique_files(&self) -> usize {
        self.extracted + self.renamed + self.unchanged
    }

    /// Compare against the transfer metadata.
    pub fn check_against(&self, meta: &TransferMeta) -> CountCheck {
        CountCheck {
            expected_files: meta.file_count,
            actual_files: self.unique_files() as u64,
            expected_bytes: meta.file_size,
            actual_bytes: self.bytes,
        }
    }
}

/// Extract `zip_path` into `out_dir`, verifying CRC-32 and deduping byte-identical
/// entries. Blocking; run via `spawn_blocking` from async code.
pub fn extract_zip(zip_path: &Path, out_dir: &Path) -> Result<ExtractReport, ExtractError> {
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file)?;
    let mut report = ExtractReport {
        central_directory_ok: true,
        ..Default::default()
    };
    let mut seen: HashMap<String, Seen> = HashMap::new();
    fs::create_dir_all(out_dir)?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name()?.into_owned();

        if entry.is_dir() {
            if let Ok(dest) = safe_join(out_dir, &name) {
                fs::create_dir_all(dest)?;
            }
            continue;
        }
        report.archive_entries += 1;

        let dest = match safe_join(out_dir, &name) {
            Ok(d) => d,
            Err(_) => {
                report.skipped_unsafe.push(name);
                continue;
            }
        };

        // Reading to the end makes the zip crate verify the entry's CRC-32.
        let mut content = Vec::new();
        if entry.read_to_end(&mut content).is_err() {
            report.crc_failed.push(name);
            continue;
        }
        let hash: [u8; 32] = Sha256::digest(&content).into();
        let norm = normalize_name(&name);

        if let Some(prev) = seen.get(&norm).cloned() {
            if prev.hash == hash {
                // Byte-identical, names equal or whitespace-variant: collapse.
                report.deduped += 1;
                if ws_count(&name) < ws_count(&prev.name) {
                    if let Ok(cleaner) = safe_join(out_dir, &name) {
                        if cleaner != prev.dest && !cleaner.exists() {
                            fs::rename(&prev.dest, &cleaner)?;
                            if let Some(s) = seen.get_mut(&norm) {
                                s.dest = cleaner;
                                s.name = name.clone();
                            }
                        }
                    }
                }
                continue;
            }
            // Same name, different content: keep both, never silently overwrite.
            let disamb = disambiguate(&prev.dest);
            if let Some(parent) = disamb.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&disamb, &content)?;
            report.renamed += 1;
            report.bytes += content.len() as u64;
            continue;
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, &content)?;
        report.bytes += content.len() as u64;
        seen.insert(norm, Seen { hash, name, dest });
        report.extracted += 1;
    }

    Ok(report)
}

#[derive(Clone)]
pub(crate) struct Seen {
    pub(crate) hash: [u8; 32],
    pub(crate) name: String,
    pub(crate) dest: PathBuf,
}

/// Two names "match exactly or differ only by whitespace" when their
/// whitespace-stripped forms are equal.
pub(crate) fn normalize_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_whitespace()).collect()
}

pub(crate) fn ws_count(name: &str) -> usize {
    name.chars().filter(|c| c.is_whitespace()).count()
}

/// Join an archive-relative path under `out_dir`, rejecting traversal / absolute
/// paths (zip-slip).
pub(crate) fn safe_join(out_dir: &Path, rel: &str) -> Result<PathBuf, ExtractError> {
    let p = Path::new(rel);
    if rel.is_empty()
        || p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(ExtractError::UnsafePath(rel.to_string()));
    }
    Ok(out_dir.join(p))
}

/// A free name like `file (1).ext` for a same-name / different-content collision.
pub(crate) fn disambiguate(dest: &Path) -> PathBuf {
    let parent = dest.parent().unwrap_or_else(|| Path::new(""));
    let stem = dest.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = dest.extension().and_then(|s| s.to_str());
    for n in 1..=10_000 {
        let candidate = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let p = parent.join(candidate);
        if !p.exists() {
            return p;
        }
    }
    parent.join(format!("{stem}.dup"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            w.start_file(*name, SimpleFileOptions::default()).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    fn extract(entries: &[(&str, &[u8])]) -> (tempfile::TempDir, ExtractReport) {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("in.zip");
        fs::write(&zip_path, make_zip(entries)).unwrap();
        let out = dir.path().join("out");
        let report = extract_zip(&zip_path, &out).unwrap();
        (dir, report)
    }

    #[test]
    fn extracts_and_preserves_structure() {
        let (dir, report) = extract(&[("a.jpg", b"hello"), ("sub/b.jpg", b"world")]);
        let out = dir.path().join("out");
        assert_eq!(report.extracted, 2);
        assert_eq!(fs::read(out.join("a.jpg")).unwrap(), b"hello");
        assert_eq!(fs::read(out.join("sub/b.jpg")).unwrap(), b"world");
    }

    #[test]
    fn dedupes_whitespace_variant_identical() {
        // "a .jpg" first (extra space), then the cleaner "a.jpg", same bytes.
        let (dir, report) = extract(&[("a .jpg", b"hello"), ("a.jpg", b"hello")]);
        let out = dir.path().join("out");
        assert_eq!(report.extracted, 1);
        assert_eq!(report.deduped, 1);
        // kept under the cleaner name
        assert!(out.join("a.jpg").exists());
        assert!(!out.join("a .jpg").exists());
        assert_eq!(fs::read(out.join("a.jpg")).unwrap(), b"hello");
    }

    #[test]
    fn keeps_both_on_same_name_different_content() {
        // same normalized name ("a.jpg"), different content -> collision
        let (dir, report) = extract(&[("a.jpg", b"hello"), ("a .jpg", b"world")]);
        let out = dir.path().join("out");
        assert_eq!(report.extracted, 1);
        assert_eq!(report.renamed, 1);
        assert_eq!(fs::read(out.join("a.jpg")).unwrap(), b"hello");
        assert_eq!(fs::read(out.join("a (1).jpg")).unwrap(), b"world");
    }

    #[test]
    fn skips_unsafe_paths() {
        let (dir, report) = extract(&[("../evil", b"x"), ("ok.txt", b"y")]);
        let out = dir.path().join("out");
        assert_eq!(report.skipped_unsafe.len(), 1);
        assert_eq!(report.extracted, 1);
        assert!(out.join("ok.txt").exists());
        assert!(!dir.path().join("evil").exists());
    }

    #[test]
    fn check_against_counts_unique_files_and_bytes() {
        let (_dir, report) = extract(&[("a.jpg", b"hello"), ("b.jpg", b"world")]);
        let meta = TransferMeta {
            code: "C".into(),
            transfer_id: "t".into(),
            server: "s".into(),
            file_count: 2,
            file_size: 10,
            expires_at: 4_102_444_800,
            has_password: false,
            summary: None,
        };
        let cc = report.check_against(&meta);
        assert!(cc.ok() && cc.files_match() && cc.bytes_match());
        // Missing file: count mismatch, bytes still equal.
        let cc = report.check_against(&TransferMeta {
            file_count: 3,
            ..meta.clone()
        });
        assert!(!cc.ok() && !cc.files_match() && cc.bytes_match());
        // Wrong byte total: bytes mismatch.
        let cc = report.check_against(&TransferMeta {
            file_size: 11,
            ..meta
        });
        assert!(!cc.ok() && cc.files_match() && !cc.bytes_match());
    }
}
