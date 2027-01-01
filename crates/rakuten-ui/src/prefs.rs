//! Local UI preferences persisted as plain TOML in `<config_dir>/rakuten-rs/ui.toml`.
//! Remembers UI scale and last-used CLI flag defaults across sessions.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Download transport mode corresponding to the CLI's `--zip[=raw|extract]` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DownloadMode {
    /// Default per-file parallel mode (no `--zip` flag).
    #[default]
    Direct,
    /// Verified archive mode (`--zip=extract`): download server zip, extract, verify CRC-32 & dedupe.
    ZipExtract,
    /// Raw archive mode (`--zip`): save unextracted `<code>.zip`.
    ZipRaw,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Root layout scale multiplier (`None` uses the display HiDPI default).
    pub scale: Option<f32>,
    /// Output directory (`--out <DIR>`).
    pub out_dir: Option<String>,
    /// Selected download mode (`--zip[=raw|extract]`).
    pub mode: DownloadMode,
    /// Concurrent files per transfer (`--concurrency <N>`, default 8).
    pub concurrency: usize,
    /// Max concurrent transfers in the UI queue (default 2, range 1..=8).
    pub max_concurrent_transfers: usize,
    /// Quiet output toggle (`--quiet`).
    pub quiet: bool,
    /// Resume toggle (`--skip-existing`): leave complete files on disk alone.
    pub skip_existing: bool,
    /// Desktop notification toggle when the window is unfocused (default true).
    pub notify: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            scale: None,
            out_dir: None,
            mode: DownloadMode::Direct,
            concurrency: 8,
            max_concurrent_transfers: 2,
            quiet: false,
            skip_existing: false,
            notify: true,
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_path(p: Option<PathBuf>) {
    TEST_PATH.with(|cell| *cell.borrow_mut() = p);
}

pub fn path() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(p) = TEST_PATH.with(|cell| cell.borrow().clone()) {
        return Some(p);
    }
    dirs::config_dir().map(|d| d.join("rakuten-rs").join("ui.toml"))
}

pub fn load() -> Prefs {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(prefs: &Prefs) {
    if let Some(p) = path() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(s) = toml::to_string(prefs) {
            let _ = std::fs::write(p, s);
        }
    }
}

pub fn default_scale(hidpi: f32) -> f32 {
    if hidpi >= 1.25 {
        1.25
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_roundtrip_and_defaults() {
        let empty: Prefs = toml::from_str("").unwrap();
        assert_eq!(empty.mode, DownloadMode::Direct);
        assert_eq!(empty.concurrency, 8);
        assert!(!empty.quiet);
        assert!(!empty.skip_existing);
        assert!(empty.notify);
        assert_eq!(empty.scale, None);

        let custom = Prefs {
            scale: Some(1.25),
            out_dir: Some("/tmp/rakuten".into()),
            mode: DownloadMode::ZipExtract,
            concurrency: 16,
            max_concurrent_transfers: 4,
            quiet: true,
            skip_existing: true,
            notify: false,
        };
        let s = toml::to_string(&custom).unwrap();
        let back: Prefs = toml::from_str(&s).unwrap();
        assert_eq!(back, custom);
    }
}
