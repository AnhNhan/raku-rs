//! Persisted transfer history stored as JSON in `<state_dir>/rakuten-rs/history.json`.
//!
//! Keeps the most recent completed/failed/incomplete/cancelled transfers across restarts
//! so the user can reopen destinations or re-download links without cluttering the active
//! Transfers queue.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rakuten_drive::config::Paths;
use serde::{Deserialize, Serialize};

use crate::prefs::DownloadMode;

const MAX_ENTRIES: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryStatus {
    Done,
    Incomplete,
    Failed,
    Cancelled,
}

impl HistoryStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Done => "Done",
            Self::Incomplete => "Incomplete",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }

    pub fn badge_class(self) -> &'static str {
        match self {
            Self::Done => "badge-ok",
            Self::Incomplete => "badge-warn",
            Self::Failed => "badge-err",
            Self::Cancelled => "badge-muted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: u64,
    pub input: String,
    pub code: String,
    pub title: String,
    pub mode: DownloadMode,
    pub out_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest_path: Option<PathBuf>,
    #[serde(default)]
    pub file_count: u64,
    #[serde(default)]
    pub file_size: u64,
    pub status: HistoryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub finished_at: u64,
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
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
    Paths::resolve()
        .ok()
        .map(|p| p.state_dir.join("history.json"))
}

pub fn load() -> Vec<HistoryEntry> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Vec<HistoryEntry>>(&s).ok())
        .unwrap_or_default()
}

pub fn save(entries: &[HistoryEntry]) {
    if let Some(p) = path() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let trimmed = if entries.len() > MAX_ENTRIES {
            &entries[..MAX_ENTRIES]
        } else {
            entries
        };
        if let Ok(s) = serde_json::to_string_pretty(trimmed) {
            let _ = std::fs::write(p, s);
        }
    }
}

pub fn push(entries: &mut Vec<HistoryEntry>, entry: HistoryEntry) {
    entries.insert(0, entry);
    if entries.len() > MAX_ENTRIES {
        entries.truncate(MAX_ENTRIES);
    }
    save(entries);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: u64) -> HistoryEntry {
        HistoryEntry {
            id,
            input: format!("https://www.rakuten-drive.com/dl/CODE{id}"),
            code: format!("CODE{id}"),
            title: format!("Transfer {id}"),
            mode: DownloadMode::Direct,
            out_dir: PathBuf::from("/tmp/out"),
            dest_path: Some(PathBuf::from(format!("/tmp/out/CODE{id}"))),
            file_count: 3,
            file_size: 1024,
            status: HistoryStatus::Done,
            detail: None,
            finished_at: 1_700_000_000 + id,
        }
    }

    #[test]
    fn history_roundtrip_and_cap() {
        let tmp = tempfile::tempdir().unwrap();
        set_test_path(Some(tmp.path().join("history.json")));

        let mut list = Vec::new();
        for i in 1..=60 {
            push(&mut list, sample(i));
        }
        assert_eq!(list.len(), MAX_ENTRIES);
        assert_eq!(list[0].id, 60);
        assert_eq!(list[MAX_ENTRIES - 1].id, 11);

        let loaded = load();
        assert_eq!(loaded, list);

        set_test_path(None);
    }
}
