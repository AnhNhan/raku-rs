//! Shared application state, batched progress bridge, live throughput estimator,
//! and core orchestration.
//!
//! Wraps `rakuten_drive::{api, fetch, extract, stream}` without duplicating
//! download or verification rules, and maps errors to the CLI's distinct
//! failure classes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dioxus_native::prelude::dioxus_vdom::spawn_forever;
use dioxus_native::prelude::*;
use rakuten_drive::api::{ApiClient, ApiError, FileEntry, TransferMeta};
use rakuten_drive::extract::{ExtractError, ExtractReport};
use rakuten_drive::fetch::{FetchError, FetchOptions, Fetcher, FileResult, Outcome};
use rakuten_drive::stream::{self, EntryOutcome, ZipStreamError};
use tokio::sync::{mpsc, watch};

use crate::fmt;
use crate::history::{self, HistoryEntry, HistoryStatus};
use crate::prefs::{self, DownloadMode, Prefs};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Extract trailing alphanumeric code from a URL or bare code for deduplicating
/// `Inspected` cards when upgrading them to a real download.
fn link_key(s: &str) -> String {
    let trimmed = s.trim().trim_end_matches('/');
    trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_uppercase()
}

/// Distinct error classes matching `rakuten-rs` CLI exit codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Exit 3: invalid or unknown share-link code.
    InvalidLink,
    /// Exit 4: share link's `expires_at` has passed.
    Expired,
    /// Exit 5: password-protected share link (unsupported).
    PasswordProtected,
    /// Exit 6: network / transport failure.
    Network,
    /// Exit 1: unexpected API response, IO, or archive error.
    Other,
}

impl ErrorClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::InvalidLink => "Invalid link",
            Self::Expired => "Expired",
            Self::PasswordProtected => "Password-protected",
            Self::Network => "Network error",
            Self::Other => "Failed",
        }
    }

    pub fn exit_code(self) -> u8 {
        match self {
            Self::Other => 1,
            Self::InvalidLink => 3,
            Self::Expired => 4,
            Self::PasswordProtected => 5,
            Self::Network => 6,
        }
    }
}

pub fn classify_api_error(err: &ApiError) -> ErrorClass {
    match err {
        ApiError::InvalidKey => ErrorClass::InvalidLink,
        ApiError::Expired => ErrorClass::Expired,
        ApiError::PasswordProtected => ErrorClass::PasswordProtected,
        ApiError::Network(_) => ErrorClass::Network,
        // Storage refusal / breaker tripped: the service is degraded, retry later.
        ApiError::UpstreamDenied(_) | ApiError::OutageBackoff(..) => ErrorClass::Network,
        ApiError::Unexpected(_) => ErrorClass::Other,
    }
}

pub fn classify_fetch_error(err: &FetchError) -> ErrorClass {
    match err {
        FetchError::Api(a) => classify_api_error(a),
        FetchError::Network(_) => ErrorClass::Network,
        FetchError::Io(_)
        | FetchError::SizeMismatch { .. }
        | FetchError::HttpStatus(_)
        | FetchError::InvalidPath(_) => ErrorClass::Other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStage {
    Queued,
    Resolving,
    Listing,
    Downloading,
    Inspected,
    Done,
    Incomplete { reason: String },
    Failed { class: ErrorClass, message: String },
    Cancelled,
}

impl JobStage {
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Resolving | Self::Listing | Self::Downloading
        )
    }

    pub fn exit_code(&self) -> Option<u8> {
        match self {
            Self::Done | Self::Inspected => Some(0),
            Self::Incomplete { .. } => Some(1),
            Self::Failed { class, .. } => Some(class.exit_code()),
            Self::Cancelled => None,
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferJob {
    pub id: u64,
    pub input: String,
    pub mode: DownloadMode,
    pub out_dir: PathBuf,
    pub concurrency: usize,
    pub inspect_only: bool,
    pub stage: JobStage,
    pub meta: Option<TransferMeta>,
    pub files: Vec<FileEntry>,
    pub file_outcomes: Vec<FileResult>,
    pub extract_report: Option<ExtractReport>,
    pub dest_path: Option<PathBuf>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub expanded: bool,
    /// Optional subset of file paths selected for per-file download (`None` = all files).
    pub selected_files: Option<Vec<String>>,
    /// Checked file paths while reviewing an `Inspected` card.
    pub inspected_selection: HashSet<String>,
    /// Case-insensitive filename filter on an `Inspected` card.
    pub file_filter: String,
}

impl TransferJob {
    pub fn display_title(&self) -> String {
        if let Some(meta) = &self.meta {
            return fmt::clean_transfer_title(meta.summary.as_deref(), meta.file_count, &meta.code);
        }
        self.input.clone()
    }

    pub fn ok_files(&self) -> usize {
        self.file_outcomes
            .iter()
            .filter(|r| matches!(r.outcome, Outcome::Ok { .. } | Outcome::Skipped { .. }))
            .count()
    }

    pub fn failed_files(&self) -> usize {
        self.file_outcomes
            .iter()
            .filter(|r| matches!(r.outcome, Outcome::Failed { .. }))
            .count()
    }

    pub fn progress_fraction(&self) -> f64 {
        if matches!(self.stage, JobStage::Done) {
            return 1.0;
        }
        // Verified ZIP: the server sends no Content-Length, so the API's file
        // count is the denominator — unique files placed (duplicates don't
        // advance the bar).
        if self.mode == DownloadMode::ZipExtract {
            if let Some(meta) = &self.meta {
                if meta.file_count > 0 {
                    return (self.ok_files() as f64 / meta.file_count as f64).clamp(0.0, 1.0);
                }
            }
            return 0.0;
        }
        if let Some(total) = self.bytes_total.filter(|&t| t > 0) {
            return (self.bytes_done as f64 / total as f64).clamp(0.0, 1.0);
        }
        if !self.files.is_empty() {
            return (self.file_outcomes.len() as f64 / self.files.len() as f64).clamp(0.0, 1.0);
        }
        0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Ok,
    Info,
    Error,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub title: String,
    pub detail: Option<String>,
}

pub enum UiEvent {
    Stage {
        id: u64,
        stage: JobStage,
    },
    Resolved {
        id: u64,
        meta: TransferMeta,
    },
    FilesListed {
        id: u64,
        files: Vec<FileEntry>,
    },
    DestReady {
        id: u64,
        dest: PathBuf,
    },
    BytesDelta {
        id: u64,
        delta: i64,
    },
    ZipProgress {
        id: u64,
        written: u64,
        total: Option<u64>,
    },
    FileDone {
        id: u64,
        result: FileResult,
    },
    Finished {
        id: u64,
        stage: JobStage,
        dest: Option<PathBuf>,
        extract: Option<ExtractReport>,
    },
}

#[derive(Debug, Clone)]
pub struct PendingJob {
    pub id: u64,
    pub input: String,
    pub out_dir: PathBuf,
    pub mode: DownloadMode,
    pub concurrency: usize,
    /// Resume: files already on disk at the expected size are left alone.
    pub skip_existing: bool,
    pub inspect_only: bool,
    pub selected_files: Option<Vec<String>>,
}

pub struct RunningJob {
    pub cancel_tx: watch::Sender<bool>,
    pub inspect_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyMode {
    Downloading,
    Inspecting,
}

#[derive(Clone)]
pub struct App {
    pub api: ApiClient,
    pub default_out_dir: String,
    pub links_text: Signal<String>,
    pub out_dir: Signal<String>,
    /// True once `out_dir` was loaded from `ui.toml` or explicitly edited by the user.
    /// Prevents saving an inherited declarative/system default into `ui.toml`.
    pub out_dir_user_set: Signal<bool>,
    pub mode: Signal<DownloadMode>,
    pub concurrency: Signal<usize>,
    pub max_concurrent_transfers: Signal<usize>,
    pub quiet: Signal<bool>,
    /// Resume mode (`--skip-existing`).
    pub skip_existing: Signal<bool>,
    pub notify: Signal<bool>,
    pub window_focused: Signal<bool>,
    pub scale: Signal<f32>,
    pub jobs: Signal<Vec<TransferJob>>,
    pub history: Signal<Vec<HistoryEntry>>,
    pub history_open: Signal<bool>,
    pub settings_open: Signal<bool>,
    pub busy: Signal<Option<BusyMode>>,
    pub toasts: Signal<Vec<Toast>>,
    pub tx: mpsc::UnboundedSender<UiEvent>,
    pub queue: Arc<Mutex<VecDeque<PendingJob>>>,
    pub running: Arc<Mutex<HashMap<u64, RunningJob>>>,
}

impl App {
    pub fn persist_prefs(&self) {
        let p = Prefs {
            scale: Some(*self.scale.peek()),
            out_dir: if *self.out_dir_user_set.peek() {
                Some(self.out_dir.peek().clone())
            } else {
                None
            },
            mode: *self.mode.peek(),
            concurrency: *self.concurrency.peek(),
            max_concurrent_transfers: *self.max_concurrent_transfers.peek(),
            quiet: *self.quiet.peek(),
            skip_existing: *self.skip_existing.peek(),
            notify: *self.notify.peek(),
        };
        prefs::save(&p);
    }

    pub fn set_mode(&mut self, m: DownloadMode) {
        self.mode.set(m);
        self.persist_prefs();
    }

    pub fn set_concurrency(&mut self, n: usize) {
        self.concurrency.set(n.clamp(1, 64));
        self.persist_prefs();
    }

    pub fn set_max_concurrent_transfers(&mut self, n: usize) {
        self.max_concurrent_transfers.set(n.clamp(1, 8));
        self.persist_prefs();
        self.pump_queue();
    }

    pub fn set_quiet(&mut self, q: bool) {
        self.quiet.set(q);
        self.persist_prefs();
    }

    pub fn set_skip_existing(&mut self, s: bool) {
        self.skip_existing.set(s);
        self.persist_prefs();
    }

    pub fn set_notify(&mut self, n: bool) {
        self.notify.set(n);
        self.persist_prefs();
    }

    pub fn set_window_focused(&mut self, focused: bool) {
        if *self.window_focused.peek() != focused {
            self.window_focused.set(focused);
        }
    }

    pub fn set_out_dir(&mut self, dir: String) {
        self.out_dir.set(dir);
        self.out_dir_user_set.set(true);
        self.persist_prefs();
    }

    pub fn reset_out_dir(&mut self) {
        self.out_dir.set(self.default_out_dir.clone());
        self.out_dir_user_set.set(false);
        self.persist_prefs();
    }

    pub fn adjust_scale(&mut self, delta: f32) {
        let next = ((*self.scale.peek() + delta) * 20.0).round() / 20.0;
        self.scale.set(next.clamp(0.85, 1.60));
        self.persist_prefs();
    }

    /// Apply arguments forwarded from a second `rakuten-ui` activation.
    pub fn apply_handoff_args(&mut self, raw_args: Vec<String>) {
        use clap::Parser;
        let argv: Vec<String> = std::iter::once("rakuten-ui".to_string())
            .chain(raw_args.into_iter().filter(|a| !a.starts_with("-psn_")))
            .collect();
        let parsed = match crate::StartupArgs::try_parse_from(&argv) {
            Ok(p) => p,
            Err(e) => {
                self.toast(
                    ToastKind::Error,
                    "Ignored unrecognized launch flag",
                    Some(e.to_string()),
                );
                return;
            }
        };

        let mut incoming_text = parsed.links.join("\n");
        if let Some(ref path) = parsed.links_file {
            match std::fs::read_to_string(path) {
                Ok(content) => {
                    incoming_text = fmt::merge_links_text(&incoming_text, &content);
                }
                Err(e) => {
                    self.toast(
                        ToastKind::Error,
                        "Couldn't read links file",
                        Some(format!("{}: {e}", path.display())),
                    );
                }
            }
        }
        let added = fmt::parse_links(&incoming_text).len();
        if added > 0 {
            let merged = fmt::merge_links_text(&self.links_text.peek(), &incoming_text);
            self.links_text.set(merged);
            self.toast(
                ToastKind::Ok,
                format!("Added {added} link(s) from launch"),
                None,
            );
        }
        if let Some(out) = parsed.out {
            self.out_dir.set(out.display().to_string());
        }
        if let Some(zip) = parsed.zip {
            let m = match zip {
                crate::CliZipMode::Raw => DownloadMode::ZipRaw,
                crate::CliZipMode::Extract => DownloadMode::ZipExtract,
            };
            self.mode.set(m);
        }
        if let Some(conc) = parsed.concurrency {
            self.concurrency.set(conc.clamp(1, 64));
        }
        if parsed.quiet {
            self.quiet.set(true);
        }
        if parsed.skip_existing {
            self.skip_existing.set(true);
        }
    }

    pub fn toast(&self, kind: ToastKind, title: impl Into<String>, detail: Option<String>) {
        let id = next_id();
        let mut toasts = self.toasts;
        toasts.write().push(Toast {
            id,
            kind,
            title: title.into(),
            detail,
        });
        spawn_forever(async move {
            tokio::time::sleep(Duration::from_millis(4200)).await;
            toasts.write().retain(|t| t.id != id);
        });
    }

    pub fn dismiss_toast(&mut self, id: u64) {
        self.toasts.write().retain(|t| t.id != id);
    }

    pub fn toggle_job_expanded(&mut self, id: u64) {
        if let Some(job) = self.jobs.write().iter_mut().find(|j| j.id == id) {
            job.expanded = !job.expanded;
        }
    }

    pub fn toggle_inspected_file(&mut self, id: u64, path: &str) {
        if let Some(job) = self.jobs.write().iter_mut().find(|j| j.id == id) {
            if !job.inspected_selection.remove(path) {
                job.inspected_selection.insert(path.to_string());
            }
        }
    }

    pub fn set_inspected_filter(&mut self, id: u64, filter: String) {
        if let Some(job) = self.jobs.write().iter_mut().find(|j| j.id == id) {
            job.file_filter = filter;
        }
    }

    /// Select or deselect all files matching the current filter on an `Inspected` card
    /// (or all files when the filter is empty).
    pub fn select_inspected_matching(&mut self, id: u64, select: bool) {
        if let Some(job) = self.jobs.write().iter_mut().find(|j| j.id == id) {
            let needle = job.file_filter.trim().to_ascii_lowercase();
            for f in &job.files {
                if needle.is_empty() || f.path.to_ascii_lowercase().contains(&needle) {
                    if select {
                        job.inspected_selection.insert(f.path.clone());
                    } else {
                        job.inspected_selection.remove(&f.path);
                    }
                }
            }
        }
    }

    /// Start downloading an `Inspected` job card. In `Files (Fast)` mode, respects any
    /// partial selection; in ZIP modes, always downloads the full archive.
    pub fn download_inspected_job(&mut self, id: u64) {
        let mode = *self.mode.peek();
        let spec = self.jobs.peek().iter().find(|j| j.id == id).map(|j| {
            let total = j.files.len();
            let chosen: Vec<String> = j
                .files
                .iter()
                .filter(|f| j.inspected_selection.contains(&f.path))
                .map(|f| f.path.clone())
                .collect();
            (j.input.clone(), total, chosen)
        });
        let Some((input, total, chosen)) = spec else {
            return;
        };

        let selected_files = if mode == DownloadMode::Direct && total > 0 {
            if chosen.is_empty() {
                return;
            }
            if chosen.len() < total {
                Some(chosen)
            } else {
                None
            }
        } else {
            None
        };

        let concurrency = (*self.concurrency.peek()).clamp(1, 64);
        let out_raw = self.out_dir.peek().trim().to_string();
        let out_path = if out_raw.is_empty() {
            PathBuf::from(".")
        } else {
            PathBuf::from(&out_raw)
        };
        self.persist_prefs();
        self.enqueue_jobs(
            vec![input],
            out_path,
            mode,
            concurrency,
            false,
            selected_files,
        );
    }

    pub fn clear_finished(&mut self) {
        self.jobs.write().retain(|j| j.stage.is_active());
    }

    pub fn clear_history(&mut self) {
        self.history.write().clear();
        history::save(&[]);
    }

    pub fn remove_history_entry(&mut self, id: u64) {
        let mut hist = self.history.write();
        hist.retain(|e| e.id != id);
        history::save(&hist);
    }

    pub fn cancel_job(&mut self, id: u64) {
        // Cancel if currently running.
        if let Some(running) = self.running.lock().expect("running lock").get(&id) {
            let _ = running.cancel_tx.send(true);
            return;
        }
        // Otherwise remove from pending queue and mark Cancelled immediately.
        let removed = {
            let mut q = self.queue.lock().expect("queue lock");
            let before = q.len();
            q.retain(|p| p.id != id);
            q.len() != before
        };
        if removed {
            let _ = self.tx.send(UiEvent::Finished {
                id,
                stage: JobStage::Cancelled,
                dest: None,
                extract: None,
            });
        }
    }

    pub fn cancel_active(&mut self) {
        let queued_ids: Vec<u64> = {
            let mut q = self.queue.lock().expect("queue lock");
            q.drain(..).map(|p| p.id).collect()
        };
        for id in queued_ids {
            let _ = self.tx.send(UiEvent::Finished {
                id,
                stage: JobStage::Cancelled,
                dest: None,
                extract: None,
            });
        }
        for running in self.running.lock().expect("running lock").values() {
            let _ = running.cancel_tx.send(true);
        }
    }

    fn sync_busy(&mut self) {
        let running = self.running.lock().expect("running lock");
        let next = if running.is_empty() {
            None
        } else if running.values().any(|r| !r.inspect_only) {
            Some(BusyMode::Downloading)
        } else {
            Some(BusyMode::Inspecting)
        };
        drop(running);
        if *self.busy.peek() != next {
            self.busy.set(next);
        }
    }

    /// Start queued transfers up to `max_concurrent_transfers`.
    pub fn pump_queue(&mut self) {
        let limit = (*self.max_concurrent_transfers.peek()).clamp(1, 8);
        loop {
            let next_job = {
                let mut running = self.running.lock().expect("running lock");
                if running.len() >= limit {
                    None
                } else {
                    let mut q = self.queue.lock().expect("queue lock");
                    if let Some(pending) = q.pop_front() {
                        let (cancel_tx, cancel_rx) = watch::channel(false);
                        running.insert(
                            pending.id,
                            RunningJob {
                                cancel_tx,
                                inspect_only: pending.inspect_only,
                            },
                        );
                        Some((pending, cancel_rx))
                    } else {
                        None
                    }
                }
            };

            let Some((pending, cancel_rx)) = next_job else {
                break;
            };

            let api = self.api.clone();
            let tx = self.tx.clone();
            tokio::spawn(async move {
                run_single_job_worker(api, pending, cancel_rx, tx).await;
            });
        }
        self.sync_busy();
    }

    fn enqueue_jobs(
        &mut self,
        links: Vec<String>,
        out_path: PathBuf,
        mode: DownloadMode,
        concurrency: usize,
        inspect_only: bool,
        selected_files: Option<Vec<String>>,
    ) {
        if links.is_empty() {
            self.toast(
                ToastKind::Info,
                "No share links entered",
                Some("Paste one or more share links or load a links file.".into()),
            );
            return;
        }

        let quiet = *self.quiet.peek();
        let skip_existing = *self.skip_existing.peek();
        let incoming_keys: Vec<String> = links.iter().map(|l| link_key(l)).collect();

        let mut pending_batch = Vec::with_capacity(links.len());
        let mut new_jobs = Vec::with_capacity(links.len());
        for link in links {
            let id = next_id();
            pending_batch.push(PendingJob {
                id,
                input: link.clone(),
                out_dir: out_path.clone(),
                mode,
                concurrency,
                skip_existing,
                inspect_only,
                selected_files: selected_files.clone(),
            });
            new_jobs.push(TransferJob {
                id,
                input: link,
                mode,
                out_dir: out_path.clone(),
                concurrency,
                inspect_only,
                stage: JobStage::Queued,
                meta: None,
                files: Vec::new(),
                file_outcomes: Vec::new(),
                extract_report: None,
                dest_path: None,
                bytes_done: 0,
                bytes_total: None,
                speed_bps: 0,
                eta_secs: None,
                expanded: inspect_only || !quiet,
                selected_files: selected_files.clone(),
                inspected_selection: HashSet::new(),
                file_filter: String::new(),
            });
        }

        {
            let mut list = self.jobs.write();
            // Remove stale `Inspected` cards for the same links so Inspect -> Download upgrades cleanly.
            list.retain(|existing| {
                if !matches!(existing.stage, JobStage::Inspected) {
                    return true;
                }
                let k_in = link_key(&existing.input);
                let k_meta = existing
                    .meta
                    .as_ref()
                    .map(|m| m.code.to_ascii_uppercase())
                    .unwrap_or_default();
                !incoming_keys
                    .iter()
                    .any(|k| !k.is_empty() && (k == &k_in || k == &k_meta))
            });
            new_jobs.append(&mut *list);
            *list = new_jobs;
        }

        {
            let mut q = self.queue.lock().expect("queue lock");
            q.extend(pending_batch);
        }
        self.pump_queue();
    }

    /// Enqueue one or more links using the currently selected UI controls.
    pub fn download_links(&mut self, links: Vec<String>, inspect_only: bool) {
        let mode = *self.mode.peek();
        let concurrency = (*self.concurrency.peek()).clamp(1, 64);
        let out_raw = self.out_dir.peek().trim().to_string();
        let out_path = if out_raw.is_empty() {
            PathBuf::from(".")
        } else {
            PathBuf::from(&out_raw)
        };
        self.persist_prefs();
        self.enqueue_jobs(links, out_path, mode, concurrency, inspect_only, None);
    }

    /// Retry a failed, incomplete, or cancelled job card with its original parameters.
    pub fn retry_job(&mut self, id: u64) {
        let spec = self.jobs.peek().iter().find(|j| j.id == id).map(|j| {
            (
                j.input.clone(),
                j.out_dir.clone(),
                j.mode,
                j.concurrency,
                j.inspect_only,
                j.selected_files.clone(),
            )
        });
        let Some((input, out_dir, mode, concurrency, inspect_only, selected_files)) = spec else {
            return;
        };
        self.jobs.write().retain(|j| j.id != id);
        self.enqueue_jobs(
            vec![input],
            out_dir,
            mode,
            concurrency,
            inspect_only,
            selected_files,
        );
    }

    /// Re-download a transfer from the persisted History section.
    pub fn retry_history_entry(&mut self, entry: HistoryEntry) {
        let concurrency = (*self.concurrency.peek()).clamp(1, 64);
        let out_dir = if entry.out_dir.as_os_str().is_empty() {
            let out_raw = self.out_dir.peek().trim().to_string();
            if out_raw.is_empty() {
                PathBuf::from(".")
            } else {
                PathBuf::from(out_raw)
            }
        } else {
            entry.out_dir
        };
        self.enqueue_jobs(
            vec![entry.input],
            out_dir,
            entry.mode,
            concurrency,
            false,
            None,
        );
    }

    /// Launch either an Inspect pass (`inspect_only = true`) or a full Download batch
    /// from the main links input.
    pub fn start_batch(&mut self, inspect_only: bool) {
        let links = fmt::parse_links(&self.links_text.peek());
        self.download_links(links, inspect_only);
    }
}

/// Sliding 3-second throughput window per active job.
struct RateWindow {
    samples: VecDeque<(Instant, u64)>,
}

impl RateWindow {
    fn new() -> Self {
        Self {
            samples: VecDeque::new(),
        }
    }

    fn record(
        &mut self,
        now: Instant,
        bytes_done: u64,
        bytes_total: Option<u64>,
    ) -> (u64, Option<u64>) {
        const WINDOW: Duration = Duration::from_millis(3000);
        self.samples.push_back((now, bytes_done));
        while self.samples.len() > 2 {
            if let Some(&(front_t, _)) = self.samples.front() {
                if now.saturating_duration_since(front_t) > WINDOW {
                    self.samples.pop_front();
                } else {
                    break;
                }
            }
        }
        let Some(&(t0, b0)) = self.samples.front() else {
            return (0, None);
        };
        let dt = now.saturating_duration_since(t0).as_secs_f64();
        if dt < 0.15 || bytes_done <= b0 {
            return (0, None);
        }
        let bps = ((bytes_done - b0) as f64 / dt).round() as u64;
        let eta = bytes_total
            .filter(|&tot| tot > bytes_done && bps > 0)
            .map(|tot| (tot - bytes_done) / bps);
        (bps, eta)
    }
}

/// Compute `(active_count, overall_pct, total_bps)` across all currently active jobs.
pub fn aggregate_active_progress(jobs: &[TransferJob]) -> (usize, Option<u32>, u64) {
    let mut active = 0usize;
    let mut total_bps = 0u64;
    let mut frac_sum = 0.0f64;
    let mut frac_count = 0usize;
    for j in jobs {
        if j.stage.is_active() {
            active += 1;
            total_bps = total_bps.saturating_add(j.speed_bps);
            if matches!(j.stage, JobStage::Downloading) {
                frac_sum += j.progress_fraction();
                frac_count += 1;
            }
        }
    }
    let pct = if frac_count > 0 {
        Some(
            ((frac_sum / frac_count as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u32,
        )
    } else {
        None
    };
    (active, pct, total_bps)
}

/// Drain `UiEvent`s from worker tasks on the Dioxus UI thread, coalescing queued bursts
/// into a single signal mutation per poll.
pub fn spawn_drain(mut app: App, mut rx: mpsc::UnboundedReceiver<UiEvent>) {
    spawn_forever(async move {
        let mut rates: HashMap<u64, RateWindow> = HashMap::new();
        let mut wave_ok: usize = 0;
        let mut wave_fail: usize = 0;
        let mut wave_single_title: Option<String> = None;
        while let Some(first) = rx.recv().await {
            let mut batch = vec![first];
            while let Ok(ev) = rx.try_recv() {
                batch.push(ev);
            }
            let now = Instant::now();
            let mut finished_ids: Vec<u64> = Vec::new();
            let mut new_history: Vec<HistoryEntry> = Vec::new();
            let mut any_download_error = false;
            {
                let mut jobs = app.jobs.write();
                for ev in batch {
                    match ev {
                        UiEvent::Stage { id, stage } => {
                            if matches!(stage, JobStage::Downloading) {
                                let mut w = RateWindow::new();
                                w.samples.push_back((now, 0));
                                rates.insert(id, w);
                            }
                            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                                j.stage = stage;
                            }
                        }
                        UiEvent::Resolved { id, meta } => {
                            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                                // Zip-extract counts raw archive bytes; the uncompressed
                                // total would misreport the byte fraction and ETA.
                                if j.mode != DownloadMode::ZipExtract {
                                    j.bytes_total = Some(meta.file_size);
                                }
                                j.meta = Some(meta);
                            }
                        }
                        UiEvent::FilesListed { id, files } => {
                            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                                if j.inspect_only {
                                    j.inspected_selection =
                                        files.iter().map(|f| f.path.clone()).collect();
                                } else if j.selected_files.is_some()
                                    && j.mode == DownloadMode::Direct
                                {
                                    j.bytes_total = Some(files.iter().map(|f| f.size).sum());
                                }
                                j.files = files;
                            }
                        }
                        UiEvent::DestReady { id, dest } => {
                            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                                j.dest_path = Some(dest);
                            }
                        }
                        UiEvent::BytesDelta { id, delta } => {
                            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                                if delta >= 0 {
                                    j.bytes_done = j.bytes_done.saturating_add(delta as u64);
                                } else {
                                    j.bytes_done =
                                        j.bytes_done.saturating_sub(delta.unsigned_abs());
                                }
                                let (bps, eta) = rates
                                    .entry(id)
                                    .or_insert_with(RateWindow::new)
                                    .record(now, j.bytes_done, j.bytes_total);
                                if bps > 0 {
                                    j.speed_bps = bps;
                                    j.eta_secs = eta;
                                }
                            }
                        }
                        UiEvent::ZipProgress { id, written, total } => {
                            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                                j.bytes_done = written;
                                if let Some(t) = total {
                                    j.bytes_total = Some(t);
                                }
                                let (bps, eta) = rates
                                    .entry(id)
                                    .or_insert_with(RateWindow::new)
                                    .record(now, j.bytes_done, j.bytes_total);
                                if bps > 0 {
                                    j.speed_bps = bps;
                                    j.eta_secs = eta;
                                }
                            }
                        }
                        UiEvent::FileDone { id, result } => {
                            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                                let failed = matches!(result.outcome, Outcome::Failed { .. });
                                // A restarted stream pass re-reports the entries it skipped, so
                                // one file gets one row: the latest word wins.
                                match j.file_outcomes.iter_mut().find(|r| r.path == result.path) {
                                    Some(prev) => *prev = result,
                                    None => j.file_outcomes.push(result),
                                }
                                if failed {
                                    j.expanded = true;
                                }
                            }
                        }
                        UiEvent::Finished {
                            id,
                            stage,
                            dest,
                            extract,
                        } => {
                            rates.remove(&id);
                            finished_ids.push(id);
                            if let Some(j) = jobs.iter_mut().find(|j| j.id == id) {
                                if matches!(stage, JobStage::Done) {
                                    if let Some(t) = j.bytes_total {
                                        j.bytes_done = j.bytes_done.max(t);
                                    }
                                }
                                if matches!(
                                    stage,
                                    JobStage::Incomplete { .. } | JobStage::Failed { .. }
                                ) {
                                    j.expanded = true;
                                    if !j.inspect_only {
                                        any_download_error = true;
                                    }
                                }
                                j.speed_bps = 0;
                                j.eta_secs = None;
                                j.stage = stage;
                                if dest.is_some() {
                                    j.dest_path = dest;
                                }
                                j.extract_report = extract;

                                if !j.inspect_only {
                                    match &j.stage {
                                        JobStage::Done => {
                                            wave_ok += 1;
                                            if wave_ok + wave_fail == 1 {
                                                wave_single_title = Some(j.display_title());
                                            }
                                        }
                                        JobStage::Incomplete { .. } | JobStage::Failed { .. } => {
                                            wave_fail += 1;
                                            if wave_ok + wave_fail == 1 {
                                                wave_single_title = Some(j.display_title());
                                            }
                                        }
                                        _ => {}
                                    }
                                    if let Some((status, detail)) = history_status_for(&j.stage) {
                                        let code = j
                                            .meta
                                            .as_ref()
                                            .map(|m| m.code.clone())
                                            .unwrap_or_else(|| link_key(&j.input));
                                        new_history.push(HistoryEntry {
                                            id: j.id,
                                            input: j.input.clone(),
                                            code,
                                            title: j.display_title(),
                                            mode: j.mode,
                                            out_dir: j.out_dir.clone(),
                                            dest_path: j.dest_path.clone(),
                                            file_count: j
                                                .meta
                                                .as_ref()
                                                .map(|m| m.file_count)
                                                .unwrap_or(0),
                                            file_size: j
                                                .meta
                                                .as_ref()
                                                .map(|m| m.file_size)
                                                .unwrap_or(0),
                                            status,
                                            detail,
                                            finished_at: history::now_unix(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !new_history.is_empty() {
                let mut hist = app.history.write();
                for entry in new_history {
                    history::push(&mut hist, entry);
                }
            }
            if !finished_ids.is_empty() {
                {
                    let mut running = app.running.lock().expect("running lock");
                    for id in finished_ids {
                        running.remove(&id);
                    }
                }
                app.pump_queue();
                if app.busy.peek().is_none() {
                    if any_download_error && !*app.quiet.peek() {
                        app.toast(
                            ToastKind::Error,
                            "Transfer finished with errors",
                            Some("Check transfer cards for details.".into()),
                        );
                    }
                    let total_done = wave_ok + wave_fail;
                    if total_done > 0 {
                        if *app.notify.peek() && !*app.quiet.peek() && !*app.window_focused.peek() {
                            let (title, body) = if total_done == 1 {
                                let name = wave_single_title
                                    .take()
                                    .unwrap_or_else(|| "Transfer".into());
                                if wave_fail == 0 {
                                    ("raku-rs · Download complete".to_string(), name)
                                } else {
                                    ("raku-rs · Download failed".to_string(), name)
                                }
                            } else if wave_fail == 0 {
                                (
                                    "raku-rs · Downloads complete".to_string(),
                                    format!("{wave_ok} transfers finished"),
                                )
                            } else if wave_ok == 0 {
                                (
                                    "raku-rs · Downloads failed".to_string(),
                                    format!("{wave_fail} transfers failed"),
                                )
                            } else {
                                (
                                    "raku-rs · Downloads finished".to_string(),
                                    format!("{wave_ok} succeeded, {wave_fail} failed"),
                                )
                            };
                            crate::platform::send_notification(&title, &body);
                        }
                        wave_ok = 0;
                        wave_fail = 0;
                        wave_single_title = None;
                    }
                }
            }
        }
    });
}

/// Paginate `list_files` across the entire transfer, matching `rakuten-rs` CLI's `list_all`.
pub async fn list_all(api: &ApiClient, meta: &TransferMeta) -> Result<Vec<FileEntry>, ApiError> {
    const PAGE: u64 = 200;
    let mut files = Vec::new();
    let mut start: u64 = 0;
    while (files.len() as u64) < meta.file_count {
        let batch = api.list_files(meta, start, start + PAGE - 1).await?;
        if batch.is_empty() {
            break;
        }
        files.extend(batch);
        start += PAGE;
    }
    Ok(files)
}

fn history_status_for(stage: &JobStage) -> Option<(HistoryStatus, Option<String>)> {
    match stage {
        JobStage::Done => Some((HistoryStatus::Done, None)),
        JobStage::Incomplete { reason } => Some((HistoryStatus::Incomplete, Some(reason.clone()))),
        JobStage::Failed { message, .. } => Some((HistoryStatus::Failed, Some(message.clone()))),
        JobStage::Cancelled => Some((HistoryStatus::Cancelled, None)),
        _ => None,
    }
}

async fn run_single_job_worker(
    api: ApiClient,
    job: PendingJob,
    mut cancel_rx: watch::Receiver<bool>,
    tx: mpsc::UnboundedSender<UiEvent>,
) {
    if *cancel_rx.borrow() {
        let _ = tx.send(UiEvent::Finished {
            id: job.id,
            stage: JobStage::Cancelled,
            dest: None,
            extract: None,
        });
        return;
    }

    let fetcher = Fetcher::new(
        api.clone(),
        FetchOptions {
            concurrency: job.concurrency,
            skip_existing: job.skip_existing,
            ..Default::default()
        },
    );

    let fut = process_single_job(
        &api,
        &fetcher,
        job.id,
        &job.input,
        &job.out_dir,
        job.mode,
        job.inspect_only,
        job.selected_files.as_deref(),
        &tx,
    );
    tokio::select! {
        _ = cancel_rx.changed() => {
            let _ = tx.send(UiEvent::Finished {
                id: job.id,
                stage: JobStage::Cancelled,
                dest: None,
                extract: None,
            });
        }
        () = fut => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_single_job(
    api: &ApiClient,
    fetcher: &Fetcher,
    id: u64,
    link: &str,
    out_dir: &PathBuf,
    mode: DownloadMode,
    inspect_only: bool,
    selected_files: Option<&[String]>,
    tx: &mpsc::UnboundedSender<UiEvent>,
) {
    let _ = tx.send(UiEvent::Stage {
        id,
        stage: JobStage::Resolving,
    });
    let meta = match api.resolve_meta(link).await {
        Ok(m) => m,
        Err(e) => {
            let _ = tx.send(UiEvent::Finished {
                id,
                stage: JobStage::Failed {
                    class: classify_api_error(&e),
                    message: e.to_string(),
                },
                dest: None,
                extract: None,
            });
            return;
        }
    };
    let _ = tx.send(UiEvent::Resolved {
        id,
        meta: meta.clone(),
    });

    if inspect_only {
        let _ = tx.send(UiEvent::Stage {
            id,
            stage: JobStage::Listing,
        });
        match list_all(api, &meta).await {
            Ok(files) => {
                let _ = tx.send(UiEvent::FilesListed { id, files });
                let _ = tx.send(UiEvent::Finished {
                    id,
                    stage: JobStage::Inspected,
                    dest: None,
                    extract: None,
                });
            }
            Err(e) => {
                let _ = tx.send(UiEvent::Finished {
                    id,
                    stage: JobStage::Failed {
                        class: classify_api_error(&e),
                        message: e.to_string(),
                    },
                    dest: None,
                    extract: None,
                });
            }
        }
        return;
    }

    match mode {
        DownloadMode::Direct => {
            let _ = tx.send(UiEvent::Stage {
                id,
                stage: JobStage::Listing,
            });
            let mut files = match list_all(api, &meta).await {
                Ok(f) => f,
                Err(e) => {
                    let _ = tx.send(UiEvent::Finished {
                        id,
                        stage: JobStage::Failed {
                            class: classify_api_error(&e),
                            message: e.to_string(),
                        },
                        dest: None,
                        extract: None,
                    });
                    return;
                }
            };
            if let Some(chosen) = selected_files {
                let wanted: HashSet<&str> = chosen.iter().map(String::as_str).collect();
                files.retain(|f| wanted.contains(f.path.as_str()));
            }
            let _ = tx.send(UiEvent::FilesListed {
                id,
                files: files.clone(),
            });
            let dest = out_dir.join(&meta.code);
            let _ = tokio::fs::create_dir_all(&dest).await;
            let _ = tx.send(UiEvent::DestReady {
                id,
                dest: dest.clone(),
            });
            let _ = tx.send(UiEvent::Stage {
                id,
                stage: JobStage::Downloading,
            });

            let tx_bytes = tx.clone();
            let tx_file = tx.clone();
            let report = fetcher
                .fetch_transfer_with_events(
                    &meta,
                    &files,
                    &dest,
                    move |delta| {
                        let _ = tx_bytes.send(UiEvent::BytesDelta { id, delta });
                    },
                    move |res| {
                        let _ = tx_file.send(UiEvent::FileDone {
                            id,
                            result: res.clone(),
                        });
                    },
                )
                .await;

            let stage = if report.failed() == 0 {
                JobStage::Done
            } else {
                let mut reason = format!(
                    "{} succeeded, {} failed",
                    report.succeeded(),
                    report.failed()
                );
                if report.skipped() > 0 {
                    reason = format!("{} skipped, {}", report.skipped(), reason);
                }
                JobStage::Incomplete { reason }
            };
            let _ = tx.send(UiEvent::Finished {
                id,
                stage,
                dest: Some(dest),
                extract: None,
            });
        }
        DownloadMode::ZipRaw => {
            let _ = tx.send(UiEvent::Stage {
                id,
                stage: JobStage::Downloading,
            });
            if let Err(e) = tokio::fs::create_dir_all(out_dir).await {
                let _ = tx.send(UiEvent::Finished {
                    id,
                    stage: JobStage::Failed {
                        class: ErrorClass::Other,
                        message: format!("io error: {e}"),
                    },
                    dest: None,
                    extract: None,
                });
                return;
            }
            let tx_zip = tx.clone();
            match fetcher
                .fetch_zip_with_progress(&meta, out_dir, move |written, total| {
                    let _ = tx_zip.send(UiEvent::ZipProgress { id, written, total });
                })
                .await
            {
                Ok(zip_path) => {
                    let _ = tx.send(UiEvent::Finished {
                        id,
                        stage: JobStage::Done,
                        dest: Some(zip_path),
                        extract: None,
                    });
                }
                Err(e) => {
                    let _ = tx.send(UiEvent::Finished {
                        id,
                        stage: JobStage::Failed {
                            class: classify_fetch_error(&e),
                            message: e.to_string(),
                        },
                        dest: None,
                        extract: None,
                    });
                }
            }
        }
        DownloadMode::ZipExtract => {
            // Unzip-as-we-go: one combined stage; entries land (and rows appear)
            // while the archive is still downloading. No temp archive; a dropped stream
            // restarts (keeping the entries already placed) and on final failure the
            // finished, CRC-verified files stay.
            let dest = out_dir.join(&meta.code);
            let _ = tx.send(UiEvent::Stage {
                id,
                stage: JobStage::Downloading,
            });
            let _ = tx.send(UiEvent::DestReady {
                id,
                dest: dest.clone(),
            });

            // Resume: the transfer's list tells the extractor which entries are already on
            // disk at full size, so a re-run neither rewrites nor duplicates them.
            let resume = if fetcher.skip_existing() {
                api.list_all_files(&meta)
                    .await
                    .map(|files| stream::ResumeIndex::from_files(&files))
                    .unwrap_or_default()
            } else {
                stream::ResumeIndex::new()
            };

            let tx_bytes = tx.clone();
            let tx_file = tx.clone();
            let result = stream::extract_zip_stream_with(
                fetcher,
                &meta,
                &dest,
                Box::new(move |ev| {
                    let result = match ev.outcome {
                        EntryOutcome::Extracted | EntryOutcome::Renamed => {
                            let dest = ev
                                .dest
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default();
                            Some(FileResult {
                                path: ev.name.clone(),
                                outcome: Outcome::Ok {
                                    dest,
                                    bytes: ev.size,
                                },
                            })
                        }
                        EntryOutcome::Unchanged => Some(FileResult {
                            path: ev.name.clone(),
                            outcome: Outcome::Skipped {
                                dest: ev
                                    .dest
                                    .as_ref()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_default(),
                            },
                        }),
                        EntryOutcome::CrcFailed => Some(FileResult {
                            path: ev.name.clone(),
                            outcome: Outcome::Failed {
                                error: "CRC-32 mismatch".into(),
                            },
                        }),
                        EntryOutcome::SkippedUnsafe => Some(FileResult {
                            path: ev.name.clone(),
                            outcome: Outcome::Failed {
                                error: "unsafe path (zip-slip)".into(),
                            },
                        }),
                        // Duplicates and folders get no row; the report counts them.
                        EntryOutcome::Deduped | EntryOutcome::Directory => None,
                    };
                    if let Some(result) = result {
                        let _ = tx_file.send(UiEvent::FileDone { id, result });
                    }
                }),
                move |delta| {
                    let _ = tx_bytes.send(UiEvent::BytesDelta { id, delta });
                },
                resume,
            )
            .await;

            match result {
                Ok(report) => {
                    let stage = if !report.crc_failed.is_empty() {
                        JobStage::Incomplete {
                            reason: format!(
                                "{} CRC-32 mismatch(es): {}",
                                report.crc_failed.len(),
                                report.crc_failed.join(", ")
                            ),
                        }
                    } else if !report.central_directory_ok {
                        JobStage::Incomplete {
                            reason: "central directory disagrees with the stream".into(),
                        }
                    } else {
                        JobStage::Done
                    };
                    let _ = tx.send(UiEvent::Finished {
                        id,
                        stage,
                        dest: Some(dest),
                        extract: Some(report),
                    });
                }
                Err(e) => {
                    let class = match &e {
                        ZipStreamError::Fetch(f) => classify_fetch_error(f),
                        ZipStreamError::Extract(ExtractError::Truncated(_)) => ErrorClass::Network,
                        ZipStreamError::Extract(_) => ErrorClass::Other,
                    };
                    let _ = tx.send(UiEvent::Finished {
                        id,
                        stage: JobStage::Failed {
                            class,
                            message: e.to_string(),
                        },
                        // Finished entries stay on disk even when the run failed.
                        dest: Some(dest),
                        extract: None,
                    });
                }
            }
        }
    }
}

/// Drain arguments forwarded from later `rakuten-ui` launches into the open window
/// and raise/focus the window so the user immediately sees the new links.
#[cfg_attr(test, allow(dead_code))]
pub fn spawn_handoff(
    mut app: App,
    mut incoming: crate::instance::Incoming,
    window: Option<Arc<dyn dioxus_native::winit::window::Window>>,
) {
    spawn_forever(async move {
        while let Some(args) = incoming.recv().await {
            app.apply_handoff_args(args);
            if let Some(ref w) = window {
                w.focus_window();
                w.request_user_attention(Some(
                    dioxus_native::winit::window::UserAttentionType::Informational,
                ));
            }
        }
    });
}
