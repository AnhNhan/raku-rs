//! Shared application state, batched progress bridge, live throughput estimator,
//! and core orchestration.
//!
//! Wraps `rakuten_drive::{api, fetch, extract, stream}` without duplicating
//! download or verification rules, and maps errors to the CLI's distinct
//! failure classes.

use std::collections::{HashMap, VecDeque};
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
            .filter(|r| matches!(r.outcome, Outcome::Ok { .. }))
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
    BatchDone {
        inspect_only: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyMode {
    Downloading,
    Inspecting,
}

#[derive(Clone)]
pub struct App {
    pub api: ApiClient,
    pub links_text: Signal<String>,
    pub out_dir: Signal<String>,
    /// True once `out_dir` was loaded from `ui.toml` or explicitly edited by the user.
    /// Prevents saving an inherited declarative/system default into `ui.toml`.
    pub out_dir_user_set: Signal<bool>,
    pub mode: Signal<DownloadMode>,
    pub concurrency: Signal<usize>,
    pub quiet: Signal<bool>,
    pub scale: Signal<f32>,
    pub jobs: Signal<Vec<TransferJob>>,
    pub busy: Signal<Option<BusyMode>>,
    pub toasts: Signal<Vec<Toast>>,
    pub tx: mpsc::UnboundedSender<UiEvent>,
    pub cancel_tx: Arc<Mutex<Option<watch::Sender<bool>>>>,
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
            quiet: *self.quiet.peek(),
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

    pub fn set_quiet(&mut self, q: bool) {
        self.quiet.set(q);
        self.persist_prefs();
    }

    pub fn set_out_dir(&mut self, dir: String) {
        self.out_dir.set(dir);
        self.out_dir_user_set.set(true);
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

    pub fn clear_finished(&mut self) {
        self.jobs.write().retain(|j| j.stage.is_active());
    }

    pub fn cancel_active(&self) {
        if let Some(tx) = self.cancel_tx.lock().expect("cancel lock").as_ref() {
            let _ = tx.send(true);
        }
    }

    /// Start downloading a single link directly (e.g. from an `Inspected` card's Download button).
    pub fn download_links(&mut self, links: Vec<String>, inspect_only: bool) {
        if self.busy.peek().is_some() {
            return;
        }
        if links.is_empty() {
            self.toast(
                ToastKind::Info,
                "No share links entered",
                Some("Paste one or more rakuten-drive.com links or load a links file.".into()),
            );
            return;
        }

        let mode = *self.mode.peek();
        let concurrency = (*self.concurrency.peek()).clamp(1, 64);
        let quiet = *self.quiet.peek();
        let out_raw = self.out_dir.peek().trim().to_string();
        let out_path = if out_raw.is_empty() {
            PathBuf::from(".")
        } else {
            PathBuf::from(&out_raw)
        };
        self.persist_prefs();

        let incoming_keys: Vec<String> = links.iter().map(|l| link_key(l)).collect();

        let mut queued = Vec::with_capacity(links.len());
        let mut new_jobs = Vec::with_capacity(links.len());
        for link in links {
            let id = next_id();
            queued.push((id, link.clone()));
            new_jobs.push(TransferJob {
                id,
                input: link,
                mode,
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

        let (cancel_sender, cancel_rx) = watch::channel(false);
        *self.cancel_tx.lock().expect("cancel lock") = Some(cancel_sender);
        self.busy.set(Some(if inspect_only {
            BusyMode::Inspecting
        } else {
            BusyMode::Downloading
        }));

        let api = self.api.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            run_batch_worker(
                api,
                queued,
                out_path,
                mode,
                concurrency,
                inspect_only,
                cancel_rx,
                tx,
            )
            .await;
        });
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

/// Drain `UiEvent`s from worker tasks on the Dioxus UI thread, coalescing queued bursts
/// into a single signal mutation per poll.
pub fn spawn_drain(mut app: App, mut rx: mpsc::UnboundedReceiver<UiEvent>) {
    spawn_forever(async move {
        let mut rates: HashMap<u64, RateWindow> = HashMap::new();
        while let Some(first) = rx.recv().await {
            let mut batch = vec![first];
            while let Ok(ev) = rx.try_recv() {
                batch.push(ev);
            }
            let now = Instant::now();
            let mut finish_batch: Option<bool> = None;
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
                                j.file_outcomes.push(result);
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
                                }
                                j.speed_bps = 0;
                                j.eta_secs = None;
                                j.stage = stage;
                                if dest.is_some() {
                                    j.dest_path = dest;
                                }
                                j.extract_report = extract;
                            }
                        }
                        UiEvent::BatchDone { inspect_only } => {
                            finish_batch = Some(inspect_only);
                        }
                    }
                }
            }
            if let Some(inspect_only) = finish_batch {
                *app.cancel_tx.lock().expect("cancel lock") = None;
                app.busy.set(None);
                if !inspect_only && !*app.quiet.peek() {
                    let jobs = app.jobs.peek();
                    let any_err = jobs.iter().take(1).any(|j| {
                        matches!(
                            j.stage,
                            JobStage::Failed { .. } | JobStage::Incomplete { .. }
                        )
                    });
                    if any_err {
                        app.toast(
                            ToastKind::Error,
                            "Batch finished with errors",
                            Some("Check transfer cards for details.".into()),
                        );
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

#[allow(clippy::too_many_arguments)]
async fn run_batch_worker(
    api: ApiClient,
    queued: Vec<(u64, String)>,
    out_dir: PathBuf,
    mode: DownloadMode,
    concurrency: usize,
    inspect_only: bool,
    mut cancel_rx: watch::Receiver<bool>,
    tx: mpsc::UnboundedSender<UiEvent>,
) {
    let fetcher = Fetcher::new(
        api.clone(),
        FetchOptions {
            concurrency,
            ..Default::default()
        },
    );

    for (idx, (id, link)) in queued.iter().enumerate() {
        let id = *id;
        if *cancel_rx.borrow() {
            for &(rem_id, _) in &queued[idx..] {
                let _ = tx.send(UiEvent::Finished {
                    id: rem_id,
                    stage: JobStage::Cancelled,
                    dest: None,
                    extract: None,
                });
            }
            break;
        }

        let fut = process_single_job(&api, &fetcher, id, link, &out_dir, mode, inspect_only, &tx);
        tokio::select! {
            _ = cancel_rx.changed() => {
                let _ = tx.send(UiEvent::Finished {
                    id,
                    stage: JobStage::Cancelled,
                    dest: None,
                    extract: None,
                });
                for &(rem_id, _) in &queued[idx + 1..] {
                    let _ = tx.send(UiEvent::Finished {
                        id: rem_id,
                        stage: JobStage::Cancelled,
                        dest: None,
                        extract: None,
                    });
                }
                break;
            }
            () = fut => {}
        }
    }

    let _ = tx.send(UiEvent::BatchDone { inspect_only });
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
            let files = match list_all(api, &meta).await {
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
                JobStage::Incomplete {
                    reason: format!(
                        "{} succeeded, {} failed",
                        report.succeeded(),
                        report.failed()
                    ),
                }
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
            // while the archive is still downloading. No temp archive; on a
            // network error the finished, CRC-verified files stay.
            let dest = out_dir.join(&meta.code);
            let _ = tx.send(UiEvent::Stage {
                id,
                stage: JobStage::Downloading,
            });
            let _ = tx.send(UiEvent::DestReady {
                id,
                dest: dest.clone(),
            });

            let tx_bytes = tx.clone();
            let tx_file = tx.clone();
            let result = stream::extract_zip_stream(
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
                    let _ = tx_bytes.send(UiEvent::BytesDelta {
                        id,
                        delta: delta as i64,
                    });
                },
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

/// Drain arguments forwarded from later `rakuten-ui` launches into the open window.
#[cfg_attr(test, allow(dead_code))]
pub fn spawn_handoff(mut app: App, mut incoming: crate::instance::Incoming) {
    spawn_forever(async move {
        while let Some(args) = incoming.recv().await {
            app.apply_handoff_args(args);
        }
    });
}
