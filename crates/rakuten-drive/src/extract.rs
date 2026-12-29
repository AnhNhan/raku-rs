//! Extract a downloaded zip archive into a file tree, with CRC-32 verification
//! and dedupe of byte-identical entries.
//!
//! The server-generated zip uses data descriptors + stored entries (local-header
//! CRC/sizes are 0), so true streaming unzip is infeasible. We extract from a
//! downloaded file via [`zip::ZipArchive`], whose central directory carries the
//! reliable CRC/sizes. Per-file download (the `fetch` module) is the path that
//! writes files as they arrive.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

/// Errors surfaced while extracting an archive.
#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("unsafe path in archive: {0}")]
    UnsafePath(String),
}

/// Serializable summary of an extraction run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractReport {
    /// Files written (first occurrence of each name).
    pub extracted: usize,
    /// Byte-identical duplicates collapsed.
    pub deduped: usize,
    /// Same-name / different-content collisions kept under a disambiguated name.
    pub renamed: usize,
    /// Entries whose CRC-32 did not match (skipped).
    pub crc_failed: Vec<String>,
    /// Entries with unsafe paths (skipped).
    pub skipped_unsafe: Vec<String>,
}

/// Extract `zip_path` into `out_dir`, verifying CRC-32 and deduping byte-identical
/// entries. Blocking; run via `spawn_blocking` from async code.
pub fn extract_zip(zip_path: &Path, out_dir: &Path) -> Result<ExtractReport, ExtractError> {
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file)?;
    let mut report = ExtractReport::default();
    let mut seen: HashMap<String, Seen> = HashMap::new();
    fs::create_dir_all(out_dir)?;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_string();

        if entry.is_dir() {
            if let Ok(dest) = safe_join(out_dir, &name) {
                fs::create_dir_all(dest)?;
            }
            continue;
        }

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
            continue;
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, &content)?;
        seen.insert(norm, Seen { hash, name, dest });
        report.extracted += 1;
    }

    Ok(report)
}

#[derive(Clone)]
struct Seen {
    hash: [u8; 32],
    name: String,
    dest: PathBuf,
}

/// Two names "match exactly or differ only by whitespace" when their
/// whitespace-stripped forms are equal.
fn normalize_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_whitespace()).collect()
}

fn ws_count(name: &str) -> usize {
    name.chars().filter(|c| c.is_whitespace()).count()
}

/// Join an archive-relative path under `out_dir`, rejecting traversal / absolute
/// paths (zip-slip).
fn safe_join(out_dir: &Path, rel: &str) -> Result<PathBuf, ExtractError> {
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
fn disambiguate(dest: &Path) -> PathBuf {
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
}
