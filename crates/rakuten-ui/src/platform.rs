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

/// Open an HTTP(S) URL in the user's default browser.
pub fn open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };

    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(())
        }
        Err(e) => Err(format!("{url}: {e}")),
    }
}

#[cfg(test)]
static CAPTURED_NOTIFICATIONS: std::sync::Mutex<Vec<(String, String)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub fn take_captured_notifications() -> Vec<(String, String)> {
    std::mem::take(&mut *CAPTURED_NOTIFICATIONS.lock().expect("notif lock"))
}

/// Send a best-effort desktop notification using native OS tools (no C/D-Bus crate deps).
pub fn send_notification(title: &str, body: &str) {
    #[cfg(test)]
    {
        CAPTURED_NOTIFICATIONS
            .lock()
            .expect("notif lock")
            .push((title.to_string(), body.to_string()));
    }

    #[cfg(not(test))]
    {
        let title = title.to_string();
        let body = body.to_string();
        std::thread::spawn(move || {
            #[cfg(target_os = "macos")]
            {
                let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
                let script = format!(
                    "display notification \"{}\" with title \"{}\"",
                    esc(&body),
                    esc(&title)
                );
                let _ = std::process::Command::new("osascript")
                    .args(["-e", &script])
                    .status();
            }

            #[cfg(target_os = "windows")]
            {
                let esc = |s: &str| s.replace('\'', "''");
                let ps = format!(
                    "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
                     $xml = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
                     $texts = $xml.GetElementsByTagName('text'); \
                     $texts.Item(0).AppendChild($xml.CreateTextNode('{}')) > $null; \
                     $texts.Item(1).AppendChild($xml.CreateTextNode('{}')) > $null; \
                     $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
                     [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('raku-rs').Show($toast)",
                    esc(&title),
                    esc(&body)
                );
                let _ = std::process::Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-WindowStyle",
                        "Hidden",
                        "-Command",
                        &ps,
                    ])
                    .status();
            }

            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            {
                let _ = std::process::Command::new("notify-send")
                    .args([
                        "--app-name=raku-rs",
                        "--icon=rakuten-ui",
                        "--",
                        &title,
                        &body,
                    ])
                    .status();
            }
        });
    }
}
