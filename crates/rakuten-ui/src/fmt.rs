//! Pure formatting, link intake parsing, and equivalent CLI command rendering.

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::prefs::DownloadMode;

/// Parse multi-line or whitespace-separated link text into unique links, preserving order.
/// Mirrors the CLI's `gather_links` + `clean_lines` behavior.
pub fn parse_links(raw: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in raw.lines() {
        for token in line.split_whitespace() {
            let cleaned = token.trim_matches(',').trim();
            if !cleaned.is_empty() && seen.insert(cleaned.to_string()) {
                out.push(cleaned.to_string());
            }
        }
    }
    out
}

/// Merge newly loaded lines (e.g. from `--links-file` or Paste) into existing input text,
/// deduping while preserving order.
pub fn merge_links_text(existing: &str, incoming: &str) -> String {
    let mut combined = parse_links(existing);
    let mut seen: HashSet<String> = combined.iter().cloned().collect();
    for link in parse_links(incoming) {
        if seen.insert(link.clone()) {
            combined.push(link);
        }
    }
    combined.join("\n")
}

/// Format a byte count with binary/decimal human units.
pub fn bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let f = n as f64;
    if n < 1024 {
        format!("{n} B")
    } else if f < MB {
        format!("{:.1} KiB", f / KB)
    } else if f < GB {
        format!("{:.1} MiB", f / MB)
    } else if f < TB {
        format!("{:.2} GiB", f / GB)
    } else {
        format!("{:.2} TiB", f / TB)
    }
}

/// Format a byte-per-second throughput rate.
pub fn rate(bps: u64) -> String {
    format!("{}/s", bytes(bps))
}

/// Format remaining seconds into a short ETA (`42s`, `3m 12s`, `1h 04m`).
pub fn eta(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Clean up Rakuten Drive's auto-generated `summary` field for multi-file transfers.
/// When the sender leaves no custom title, Rakuten sets `summary` to the first file's
/// relative path (e.g. `"261224 Juun 252/주은 (1).JPG"`). For multi-file transfers inside
/// a folder, extract the top-level folder name (`"261224 Juun 252"`).
pub fn clean_transfer_title(summary: Option<&str>, file_count: u64, fallback: &str) -> String {
    if let Some(sum) = summary.map(str::trim).filter(|s| !s.is_empty()) {
        if file_count > 1 {
            if let Some((top_folder, _rest)) = sum.split_once('/') {
                let top = top_folder.trim();
                if !top.is_empty() {
                    return top.to_string();
                }
            }
        }
        return sum.to_string();
    }
    fallback.to_string()
}

/// Middle-truncate a string to at most `max_chars` scalar values.
pub fn middle(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars || max_chars < 5 {
        return s.to_string();
    }
    let keep = max_chars - 1;
    let head = keep / 2 + (keep % 2);
    let tail = keep / 2;
    let mut out = String::with_capacity(max_chars);
    for &c in &chars[..head] {
        out.push(c);
    }
    out.push('…');
    for &c in &chars[chars.len() - tail..] {
        out.push(c);
    }
    out
}

/// Urgency level for a share link's expiration timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiryUrgency {
    Normal,
    /// Expires in less than 24 hours.
    Soon,
    /// Expires in less than 1 hour, or already expired.
    Urgent,
}

/// Classify how soon an `expires_at` unix timestamp is.
pub fn expiry_urgency(expires_at: i64) -> ExpiryUrgency {
    if expires_at <= 0 {
        return ExpiryUrgency::Normal;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = expires_at - now;
    if diff <= 3600 {
        ExpiryUrgency::Urgent
    } else if diff < 86_400 {
        ExpiryUrgency::Soon
    } else {
        ExpiryUrgency::Normal
    }
}

/// Build the OS window title reflecting active download progress and aggregate speed.
pub fn window_title_for_progress(
    app_name: &str,
    active: usize,
    overall_pct: Option<u32>,
    total_bps: u64,
) -> String {
    if active == 0 {
        return app_name.to_string();
    }
    let mut parts = Vec::new();
    if let Some(pct) = overall_pct {
        parts.push(format!("{pct}%"));
    }
    if total_bps > 0 {
        parts.push(rate(total_bps));
    }
    if parts.is_empty() {
        format!("Downloading… — {app_name}")
    } else {
        format!("{} — {app_name}", parts.join(" · "))
    }
}

/// Format an `expires_at` unix timestamp into a concise relative string.
pub fn expiry(expires_at: i64) -> String {
    if expires_at <= 0 {
        return "no expiry".to_string();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = expires_at - now;
    if diff <= 0 {
        return "expired".to_string();
    }
    let mins = diff / 60;
    let hours = mins / 60;
    let days = hours / 24;
    if days >= 2 {
        format!("in {days}d")
    } else if hours >= 1 {
        format!("in {hours}h {}m", mins % 60)
    } else {
        format!("in {}m", mins.max(1))
    }
}

/// Quote an argument if it contains spaces or shell metacharacters.
fn quote_arg(s: &str) -> String {
    if s.is_empty() {
        return "\"\"".to_string();
    }
    let safe = s.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '~' | '=' | '+')
    });
    if safe {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\\\""))
    }
}

/// Build the exact `rakuten-rs` CLI command represented by the current UI flags and links.
pub fn format_cli_command(
    out_dir: &str,
    mode: DownloadMode,
    concurrency: usize,
    quiet: bool,
    skip_existing: bool,
    links: &[String],
) -> String {
    let mut parts = vec!["rakuten-rs".to_string()];
    let out_trimmed = out_dir.trim();
    if !out_trimmed.is_empty() && out_trimmed != "." {
        parts.push("--out".to_string());
        parts.push(quote_arg(out_trimmed));
    }
    match mode {
        DownloadMode::Direct => {
            if concurrency != 8 {
                parts.push("--concurrency".to_string());
                parts.push(concurrency.to_string());
            }
            if skip_existing {
                parts.push("--skip-existing".to_string());
            }
        }
        DownloadMode::ZipExtract => {
            parts.push("--zip=extract".to_string());
            // Resume also applies here: entries already extracted are not rewritten.
            if skip_existing {
                parts.push("--skip-existing".to_string());
            }
        }
        // `--skip-existing` has no effect on the single-archive save.
        DownloadMode::ZipRaw => parts.push("--zip".to_string()),
    }
    if quiet {
        parts.push("--quiet".to_string());
    }
    if links.is_empty() {
        parts.push("<LINK>…".to_string());
    } else {
        for link in links {
            parts.push(quote_arg(link));
        }
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_dedupes_links_preserving_order() {
        let raw = "  https://www.rakuten-drive.com/dl/AAA \nBBB\nhttps://www.rakuten-drive.com/dl/AAA\n  CCC, DDD ";
        assert_eq!(
            parse_links(raw),
            vec!["https://www.rakuten-drive.com/dl/AAA", "BBB", "CCC", "DDD"]
        );
    }

    #[test]
    fn builds_equivalent_cli_command() {
        let links = vec!["8BWAL1V1HPBJ".to_string()];
        assert_eq!(
            format_cli_command(".", DownloadMode::Direct, 8, false, false, &links),
            "rakuten-rs 8BWAL1V1HPBJ"
        );
        assert_eq!(
            format_cli_command(
                "/home/user/My Downloads",
                DownloadMode::ZipExtract,
                16,
                true,
                false,
                &links
            ),
            "rakuten-rs --out \"/home/user/My Downloads\" --zip=extract --quiet 8BWAL1V1HPBJ"
        );
        assert_eq!(
            format_cli_command("/tmp/out", DownloadMode::ZipRaw, 4, false, false, &links),
            "rakuten-rs --out /tmp/out --zip 8BWAL1V1HPBJ"
        );
        assert_eq!(
            format_cli_command("/tmp/out", DownloadMode::Direct, 16, false, false, &links),
            "rakuten-rs --out /tmp/out --concurrency 16 8BWAL1V1HPBJ"
        );
        assert_eq!(
            format_cli_command("/tmp/out", DownloadMode::Direct, 8, false, true, &links),
            "rakuten-rs --out /tmp/out --skip-existing 8BWAL1V1HPBJ"
        );
        assert_eq!(
            format_cli_command("/tmp/out", DownloadMode::ZipExtract, 8, false, true, &links),
            "rakuten-rs --out /tmp/out --zip=extract --skip-existing 8BWAL1V1HPBJ"
        );
        assert_eq!(
            format_cli_command("/tmp/out", DownloadMode::ZipRaw, 8, false, true, &links),
            "rakuten-rs --out /tmp/out --zip 8BWAL1V1HPBJ",
            "raw zip ignores resume"
        );
    }

    #[test]
    fn cleans_multifile_folder_summary() {
        assert_eq!(
            clean_transfer_title(Some("261224 Juun 252/주은 (1).JPG"), 252, "CODE"),
            "261224 Juun 252"
        );
        assert_eq!(
            clean_transfer_title(Some("single/photo.jpg"), 1, "CODE"),
            "single/photo.jpg"
        );
        assert_eq!(clean_transfer_title(None, 10, "CODE"), "CODE");
    }

    #[test]
    fn expiry_urgency_and_window_title() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert_eq!(expiry_urgency(0), ExpiryUrgency::Normal);
        assert_eq!(expiry_urgency(now + 100_000), ExpiryUrgency::Normal);
        assert_eq!(expiry_urgency(now + 12 * 3600), ExpiryUrgency::Soon);
        assert_eq!(expiry_urgency(now + 1800), ExpiryUrgency::Urgent);
        assert_eq!(expiry_urgency(now - 60), ExpiryUrgency::Urgent);

        assert_eq!(window_title_for_progress("raku-rs", 0, None, 0), "raku-rs");
        assert_eq!(
            window_title_for_progress("raku-rs", 1, Some(42), 1024 * 1024),
            "42% · 1.0 MiB/s — raku-rs"
        );
        assert_eq!(
            window_title_for_progress("raku-rs", 2, None, 0),
            "Downloading… — raku-rs"
        );
    }
}
