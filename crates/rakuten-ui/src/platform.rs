//! Cross-platform OS integration: default download folder, native folder/file dialogs (`rfd`),
//! clipboard (`arboard`), and opening paths in the system file manager (Linux, Windows, macOS).

use std::path::{Path, PathBuf};

/// Default `--out` directory for interactive sessions: `~/Downloads` when available, else `.`.
pub fn default_out_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Open a native folder picker off the UI thread (`--out <DIR>`).
pub async fn pick_folder(start: Option<PathBuf>) -> Option<PathBuf> {
    let mut dlg = rfd::AsyncFileDialog::new();
    if let Some(dir) = start.filter(|p| p.is_dir()) {
        dlg = dlg.set_directory(dir);
    }
    dlg.pick_folder().await.map(|h| h.path().to_path_buf())
}

/// Open a native file picker to read a links file (`--links-file <FILE>`).
pub async fn pick_links_file() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .add_filter("Text / links files", &["txt", "links", "list", "md"])
        .add_filter("All files", &["*"])
        .pick_file()
        .await
        .map(|h| h.path().to_path_buf())
}

/// Copy text to the system clipboard.
pub fn clipboard_copy(text: &str) -> bool {
    match arboard::Clipboard::new() {
        Ok(mut cb) => cb.set_text(text.to_string()).is_ok(),
        Err(_) => false,
    }
}

/// Read plain text from the system clipboard.
pub fn clipboard_paste() -> Option<String> {
    arboard::Clipboard::new()
        .ok()
        .and_then(|mut cb| cb.get_text().ok())
        .filter(|s| !s.trim().is_empty())
}

/// Open a local directory (or parent directory of a file) in the platform's file manager.
/// Supports Windows (`explorer`), macOS (`open`), and Linux/Freedesktop (`xdg-open`).
pub fn open_in_file_manager(path: &Path) -> Result<(), String> {
    let target = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(target);
        c
    };

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(target);
        c
    };

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(target);
        c
    };

    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(())
        }
        Err(e) => Err(format!("{}: {e}", target.display())),
    }
}
