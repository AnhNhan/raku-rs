//! rakuten-ui — minimal cross-platform desktop UI for rakuten-rs, on Dioxus Native (Blitz).
//!
//! Represents every `rakuten-rs` CLI flag intuitively (`LINKS`, `--links-file`, `--out`,
//! `--zip[=raw|extract]`, `--concurrency`, `--quiet`) and accepts the exact same flags on
//! launch to pre-populate the window.

#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]

mod fmt;
mod history;
mod icon;
mod instance;
mod platform;
mod prefs;
mod state;
mod ui;

#[cfg(test)]
mod e2e_tests;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use clap::{Parser, ValueEnum};
use dioxus_native::prelude::*;
use dioxus_native::use_window_event;
use dioxus_native::winit::data_transfer::TypeHint;
use dioxus_native::winit::event::WindowEvent;
use dioxus_native::winit::event_loop::DndAction;
use rakuten_drive::api::ApiClient;
use rakuten_drive::config::{Config, Paths};
use rakuten_drive::fetch::Outcome;

use prefs::DownloadMode;
use state::{App, BusyMode, JobStage, ToastKind, TransferJob};
use ui::{Bar, BrandMark, Btn, BtnKind, CheckBox, Empty, Icon, Spinner, Toasts};

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum CliZipMode {
    Raw,
    Extract,
}

const APP_DISPLAY_NAME: &str = "raku-rs";
const APP_REPO_URL: &str = "https://github.com/AnhNhan/raku-rs";

/// Startup CLI arguments accepted by `rakuten-ui` (identical flags to `rakuten-rs`).
#[derive(Parser, Debug, Default, Clone)]
#[command(
    name = "rakuten-ui",
    version = rakuten_drive::VERSION_WITH_DISCLAIMER,
    about = "Minimal unofficial desktop UI for downloading public share links",
    after_help = rakuten_drive::DISCLAIMER,
)]
pub(crate) struct StartupArgs {
    /// Share links (full URL or bare code) to pre-populate.
    pub links: Vec<String>,

    /// Output directory.
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Zip mode: bare --zip saves the raw .zip; --zip=extract extracts & verifies CRC-32.
    #[arg(long, value_enum, num_args(0..=1), default_missing_value = "raw")]
    pub zip: Option<CliZipMode>,

    /// Concurrent files per transfer (per-file mode).
    #[arg(long)]
    pub concurrency: Option<usize>,

    /// Read links from a file (one per line) to pre-populate.
    #[arg(long)]
    pub links_file: Option<PathBuf>,

    /// Silence per-file activity lines by default.
    #[arg(long)]
    pub quiet: bool,

    /// Resume: leave files already on disk at the expected size untouched.
    #[arg(long)]
    pub skip_existing: bool,
}

#[derive(Clone)]
pub(crate) struct BootConfig {
    pub api: ApiClient,
    pub args: StartupArgs,
    pub default_out_dir: Option<PathBuf>,
    pub startup_warning: Option<String>,
    #[cfg(test)]
    pub on_init: Option<std::rc::Rc<dyn Fn(App)>>,
}

fn parse_startup_args(raw_argv: impl IntoIterator<Item = String>) -> (StartupArgs, Option<String>) {
    let vec: Vec<String> = raw_argv
        .into_iter()
        // Ignore macOS LaunchServices process serial number flag if launched from Finder.
        .filter(|a| !a.starts_with("-psn_"))
        .collect();
    match StartupArgs::try_parse_from(&vec) {
        Ok(parsed) => (parsed, None),
        Err(err) => match err.kind() {
            clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                let _ = err.print();
                std::process::exit(0);
            }
            _ => (StartupArgs::default(), Some(err.to_string())),
        },
    }
}

fn build_window_attributes() -> dioxus_native::WindowAttributes {
    let mut window = dioxus_native::WindowAttributes::default()
        .with_title(APP_DISPLAY_NAME)
        .with_surface_size(dioxus_native::LogicalSize::new(940.0, 740.0))
        .with_min_surface_size(dioxus_native::LogicalSize::new(680.0, 520.0))
        .with_window_icon(icon::app_window_icon(128));

    // Set Wayland `app_id` / X11 `WM_CLASS` so Linux docks and window switchers
    // associate the window with `rakuten-ui` (and `rakuten-ui.desktop`) instead of
    // displaying an "Unknown" ("U") placeholder.
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            window = window.with_platform_attributes(Box::new(
                dioxus_native::winit::platform::wayland::WindowAttributesWayland::default()
                    .with_name("rakuten-ui", "rakuten-ui"),
            ));
        } else {
            window = window.with_platform_attributes(Box::new(
                dioxus_native::winit::platform::x11::WindowAttributesX11::default()
                    .with_name("rakuten-ui", "rakuten-ui"),
            ));
        }
    }

    window
}

fn main() {
    if std::env::var_os("RUST_LOG").is_some() {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .init();
    }

    // Validate `--help` / `--version` early on the terminal before opening a GUI window.
    let _ = parse_startup_args(std::env::args());

    let window = build_window_attributes();
    let cfg = dioxus_native::Config::new()
        .with_base_color(dioxus_native::Color::from_rgba8(11, 14, 20, 255));

    // Enter our own tokio multi-thread runtime (`dioxus-native`'s `net` feature is disabled
    // to keep OpenSSL out of our rustls-only dependency tree).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _guard = rt.enter();

    // Single-instance hand-off: a second launch forwards its argv to the running
    // window over a Unix socket in `Paths::state_dir` and exits without drawing.
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    match Paths::resolve() {
        Ok(paths) => {
            let _ = paths.create_all();
            match instance::claim(&paths, &raw_args) {
                instance::Claim::Primary(incoming) => instance::stage(incoming),
                instance::Claim::Forwarded => return,
                instance::Claim::Unsupported => {}
            }
        }
        Err(e) => tracing::debug!("{e}: starting without a hand-off socket"),
    }

    dioxus_native::launch_cfg(root_app, vec![], vec![Box::new(window), Box::new(cfg)]);
}

fn build_css() -> String {
    let fonts: [(&str, u32, &[u8]); 7] = [
        (
            "Space Grotesk",
            500,
            include_bytes!("../assets/fonts/space-grotesk-500.woff2"),
        ),
        (
            "Space Grotesk",
            700,
            include_bytes!("../assets/fonts/space-grotesk-700.woff2"),
        ),
        (
            "IBM Plex Sans",
            400,
            include_bytes!("../assets/fonts/ibm-plex-sans-400.woff2"),
        ),
        (
            "IBM Plex Sans",
            500,
            include_bytes!("../assets/fonts/ibm-plex-sans-500.woff2"),
        ),
        (
            "IBM Plex Sans",
            600,
            include_bytes!("../assets/fonts/ibm-plex-sans-600.woff2"),
        ),
        (
            "IBM Plex Mono",
            400,
            include_bytes!("../assets/fonts/ibm-plex-mono-400.woff2"),
        ),
        (
            "IBM Plex Mono",
            500,
            include_bytes!("../assets/fonts/ibm-plex-mono-500.woff2"),
        ),
    ];
    let mut css = String::new();
    for (family, weight, bytes) in fonts {
        css.push_str(&format!(
            "@font-face{{font-family:\"{family}\";font-style:normal;font-weight:{weight};src:url(data:font/woff2;base64,{}) format(\"woff2\");}}\n",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ));
    }
    css.push_str(include_str!("../assets/app.css"));
    css
}

fn window_scale_factor() -> f32 {
    use_hook(|| {
        try_consume_context::<Arc<dyn dioxus_native::winit::window::Window>>()
            .map(|w| w.scale_factor() as f32)
            .unwrap_or(1.0)
    })
}

pub(crate) fn use_app_state(boot: BootConfig) -> App {
    let hidpi = window_scale_factor();
    let saved = prefs::load();

    // Hydrate initial signals from saved preferences, overridden by any explicit CLI flags.
    let mut init_links = boot.args.links.join("\n");
    let mut file_err: Option<String> = None;
    if let Some(ref path) = boot.args.links_file {
        match std::fs::read_to_string(path) {
            Ok(content) => {
                init_links = fmt::merge_links_text(&init_links, &content);
            }
            Err(e) => {
                file_err = Some(format!("--links-file {}: {e}", path.display()));
            }
        }
    }

    let default_out_resolved = boot
        .default_out_dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| platform::default_out_dir().display().to_string());
    let init_out_user_set = saved.out_dir.is_some();
    let init_out = boot
        .args
        .out
        .as_ref()
        .map(|p| p.display().to_string())
        .or(saved.out_dir)
        .unwrap_or_else(|| default_out_resolved.clone());

    let init_mode = match boot.args.zip {
        Some(CliZipMode::Raw) => DownloadMode::ZipRaw,
        Some(CliZipMode::Extract) => DownloadMode::ZipExtract,
        None => saved.mode,
    };

    let init_conc = boot
        .args
        .concurrency
        .unwrap_or(saved.concurrency)
        .clamp(1, 64);
    let init_max_transfers = saved.max_concurrent_transfers.clamp(1, 8);
    let init_quiet = if boot.args.quiet { true } else { saved.quiet };
    let init_skip_existing = if boot.args.skip_existing {
        true
    } else {
        saved.skip_existing
    };
    let init_notify = saved.notify;
    let init_scale = saved.scale.unwrap_or_else(|| prefs::default_scale(hidpi));
    let init_history = history::load();

    // All signals must be created in the component body (never inside `use_hook`).
    let links_text = use_signal(move || init_links);
    let out_dir = use_signal(move || init_out);
    let out_dir_user_set = use_signal(move || init_out_user_set);
    let mode = use_signal(move || init_mode);
    let concurrency = use_signal(move || init_conc);
    let max_concurrent_transfers = use_signal(move || init_max_transfers);
    let quiet = use_signal(move || init_quiet);
    let skip_existing = use_signal(move || init_skip_existing);
    let notify = use_signal(move || init_notify);
    let window_focused = use_signal(|| true);
    let scale = use_signal(move || init_scale);
    let jobs = use_signal(Vec::<TransferJob>::new);
    let history_sig = use_signal(move || init_history);
    let history_open = use_signal(|| false);
    let settings_open = use_signal(|| false);
    let busy = use_signal(|| None::<BusyMode>);
    let toasts = use_signal(Vec::<state::Toast>::new);

    let startup_warning = boot.startup_warning.clone();
    let window_ctx = try_consume_context::<Arc<dyn dioxus_native::winit::window::Window>>();
    let app = use_hook(move || {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let app = App {
            api: boot.api.clone(),
            default_out_dir: default_out_resolved,
            links_text,
            out_dir,
            out_dir_user_set,
            mode,
            concurrency,
            max_concurrent_transfers,
            quiet,
            skip_existing,
            notify,
            window_focused,
            scale,
            jobs,
            history: history_sig,
            history_open,
            settings_open,
            busy,
            toasts,
            tx,
            queue: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            running: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        };
        state::spawn_drain(app.clone(), rx);
        #[cfg(not(test))]
        if let Some(incoming) = instance::take_incoming() {
            state::spawn_handoff(app.clone(), incoming, window_ctx);
        }
        #[cfg(test)]
        let _ = window_ctx;
        if let Some(warn) = startup_warning {
            app.toast(
                ToastKind::Error,
                "Ignored unrecognized CLI flag",
                Some(warn),
            );
        }
        if let Some(err) = file_err {
            app.toast(ToastKind::Error, "Couldn't read links file", Some(err));
        }
        #[cfg(test)]
        if let Some(ref cb) = boot.on_init {
            cb(app.clone());
        }
        app
    });
    provide_context(app.clone());
    app
}

fn root_app() -> Element {
    let boot = use_hook(|| {
        let (args, startup_warning) = parse_startup_args(std::env::args());
        let default_out_dir = Config::load().ok().and_then(|c| c.target_dir());
        BootConfig {
            api: ApiClient::new(),
            args,
            default_out_dir,
            startup_warning,
            #[cfg(test)]
            on_init: None,
        }
    });
    let _app = use_app_state(boot);
    rsx! { AppShell { include_fonts: true } }
}

#[component]
pub(crate) fn AppShell(include_fonts: bool) -> Element {
    let app = use_context::<App>();
    let css = use_hook(move || {
        if include_fonts {
            build_css()
        } else {
            include_str!("../assets/app.css").to_string()
        }
    });
    let root_px = 16.0 * (app.scale)();
    let conc_val = *app.concurrency.read();
    let max_transfers_val = *app.max_concurrent_transfers.read();
    let notify_val = *app.notify.read();
    let quiet_val = *app.quiet.read();
    let skip_existing_val = *app.skip_existing.read();
    let is_settings_open = *app.settings_open.read();

    let summary_text = {
        let transfers_word = if max_transfers_val == 1 {
            "transfer"
        } else {
            "transfers"
        };
        let mut parts = vec![
            format!("{conc_val} parallel"),
            format!("{max_transfers_val} {transfers_word}"),
        ];
        if quiet_val {
            parts.push("Quiet".to_string());
        } else if !notify_val {
            parts.push("No notify".to_string());
        }
        if skip_existing_val {
            parts.push("Resume".to_string());
        }
        parts.join(" · ")
    };

    let mut settings_sig_pill = app.settings_open;
    let mut settings_sig_btn = app.settings_open;
    let has_window =
        try_consume_context::<Arc<dyn dioxus_native::winit::window::Window>>().is_some();

    rsx! {
        style { {css.as_str()} }
        style { {format!("html {{ font-size: {root_px:.2}px; }}")} }
        document::Title { "raku-rs" }
        div { class: "shell",
            div { class: "topbar",
                BrandMark { size: 34 }
                div {
                    div { class: "brand-title-row",
                        span { class: "brand-title", "{APP_DISPLAY_NAME}" }
                        span { class: "brand-ver", "v{rakuten_drive::VERSION}" }
                    }
                    div { class: "brand-sub", "Unofficial share-link downloader · anonymous · cross-platform" }
                }
                div { class: "topbar-right",
                    button {
                        id: "settings-summary",
                        class: "settings-pill",
                        title: "Open settings",
                        onclick: move |_| settings_sig_pill.set(!is_settings_open),
                        "{summary_text}"
                    }
                    Btn {
                        small: true,
                        icon: Some("settings"),
                        onclick: move |_| settings_sig_btn.set(!is_settings_open),
                        "Settings"
                    }
                }
            }

            div { class: "workspace",
                ControlsPanel {}
                JobsSection {}
                HistorySection {}
            }
            if is_settings_open {
                SettingsDrawer {}
            }
            if has_window {
                WindowEventHandler {}
            }
            Toasts {}
        }
    }
}

#[component]
fn SettingsDrawer() -> Element {
    let app = use_context::<App>();
    let mode_val = *app.mode.read();
    let conc_val = *app.concurrency.read();
    let max_transfers_val = *app.max_concurrent_transfers.read();
    let quiet_val = *app.quiet.read();
    let skip_existing_val = *app.skip_existing.read();
    let notify_val = *app.notify.read();
    let scale_pct = ((app.scale)() * 100.0).round() as i32;

    let mut close_backdrop = app.settings_open;
    let mut close_btn = app.settings_open;
    let mut app_c_dec = app.clone();
    let mut app_c_inc = app.clone();
    let mut app_mt_dec = app.clone();
    let mut app_mt_inc = app.clone();
    let mut app_quiet = app.clone();
    let mut app_skip = app.clone();
    let mut app_notify = app.clone();
    let mut app_dec = app.clone();
    let mut app_inc = app.clone();
    let app_repo = app.clone();
    let app_ver = format!("{APP_DISPLAY_NAME} v{}", env!("CARGO_PKG_VERSION"));

    rsx! {
        div {
            id: "settings-backdrop",
            class: "drawer-backdrop",
            onclick: move |_| close_backdrop.set(false),
            div {
                id: "settings-drawer",
                class: "drawer",
                onclick: move |evt| evt.stop_propagation(),
                div { class: "drawer-head",
                    span { class: "drawer-title",
                        Icon { name: "settings", size: 16 }
                        "Settings"
                    }
                    Btn {
                        small: true,
                        kind: BtnKind::Ghost,
                        icon: Some("x"),
                        onclick: move |_| close_btn.set(false),
                        "Close"
                    }
                }

                div { class: "drawer-body",
                    // 1. Concurrency
                    div { class: "drawer-section",
                        span { class: "drawer-section-title", "Concurrency" }

                        div { class: "flag-col",
                            div { class: "field-head",
                                span { class: "field-label", "Parallel Files" }
                                span { class: "flag-pill", "--concurrency" }
                            }
                            div { class: "row-inline",
                                div {
                                    class: "stepper",
                                    class: if mode_val != DownloadMode::Direct { "dimmed" },
                                    button {
                                        id: "conc-dec",
                                        class: "step-btn",
                                        disabled: mode_val != DownloadMode::Direct || conc_val <= 1,
                                        onclick: move |_| app_c_dec.set_concurrency(conc_val.saturating_sub(1)),
                                        "−"
                                    }
                                    span { class: "step-val", "{conc_val}" }
                                    button {
                                        id: "conc-inc",
                                        class: "step-btn",
                                        disabled: mode_val != DownloadMode::Direct || conc_val >= 64,
                                        onclick: move |_| app_c_inc.set_concurrency(conc_val + 1),
                                        "+"
                                    }
                                }
                                div { class: "preset-row",
                                    for preset in [1usize, 4, 8, 16] {
                                        {
                                            let is_active = conc_val == preset && mode_val == DownloadMode::Direct;
                                            let is_dis = mode_val != DownloadMode::Direct;
                                            let mut app_p = app.clone();
                                            rsx! {
                                                button {
                                                    key: "{preset}",
                                                    class: "preset-chip",
                                                    class: if is_active { "active" },
                                                    disabled: is_dis,
                                                    onclick: move |_| app_p.set_concurrency(preset),
                                                    "{preset}"
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            div { class: "field-hint",
                                if mode_val == DownloadMode::Direct {
                                    "Concurrent file streams per link (default 8)"
                                } else {
                                    "Server ZIP downloads use a single stream"
                                }
                            }
                        }

                        div { class: "flag-col",
                            div { class: "field-head",
                                span { class: "field-label", "Max Transfers" }
                            }
                            div { class: "row-inline",
                                div { class: "stepper",
                                    button {
                                        id: "max-transfers-dec",
                                        class: "step-btn",
                                        disabled: max_transfers_val <= 1,
                                        onclick: move |_| app_mt_dec.set_max_concurrent_transfers(max_transfers_val.saturating_sub(1)),
                                        "−"
                                    }
                                    span { class: "step-val", "{max_transfers_val}" }
                                    button {
                                        id: "max-transfers-inc",
                                        class: "step-btn",
                                        disabled: max_transfers_val >= 8,
                                        onclick: move |_| app_mt_inc.set_max_concurrent_transfers(max_transfers_val + 1),
                                        "+"
                                    }
                                }
                            }
                            div { class: "field-hint", "Concurrent transfers running in the queue (1–8)" }
                        }
                    }

                    // 2. Behavior
                    div { class: "drawer-section",
                        span { class: "drawer-section-title", "Behavior" }

                        div { class: "flag-col",
                            div { class: "field-head",
                                span { class: "field-label", "Verbosity" }
                                span { class: "flag-pill", "--quiet" }
                            }
                            div {
                                id: "quiet-toggle",
                                class: "check-row",
                                onclick: move |_| app_quiet.set_quiet(!quiet_val),
                                CheckBox {
                                    checked: quiet_val,
                                    ontoggle: Callback::new({
                                        let mut app_q = app.clone();
                                        move |v| app_q.set_quiet(v)
                                    }),
                                }
                                span { "Quiet summary only" }
                            }
                            div { class: "field-hint", "Collapse per-file progress unless a file fails" }
                        }

                        div { class: "flag-col",
                            div { class: "field-head",
                                span { class: "field-label", "Resume" }
                                span { class: "flag-pill", "--skip-existing" }
                            }
                            div {
                                id: "skip-existing-toggle",
                                class: "check-row",
                                onclick: move |_| app_skip.set_skip_existing(!skip_existing_val),
                                CheckBox {
                                    checked: skip_existing_val,
                                    ontoggle: Callback::new({
                                        let mut app_s = app.clone();
                                        move |v| app_s.set_skip_existing(v)
                                    }),
                                }
                                span { "Keep files already on disk at their full size" }
                            }
                            div { class: "field-hint",
                                match mode_val {
                                    DownloadMode::Direct => "Re-run a partly downloaded transfer without refetching finished files",
                                    DownloadMode::ZipExtract => "Re-run a partly extracted folder: entries already on disk at full size are verified and kept, not rewritten",
                                    DownloadMode::ZipRaw => "No effect when saving the raw .zip (a single archive file)",
                                }
                            }
                        }

                        div { class: "flag-col",
                            div { class: "field-head",
                                span { class: "field-label", "Desktop Notifications" }
                            }
                            div {
                                id: "notify-toggle",
                                class: "check-row",
                                onclick: move |_| app_notify.set_notify(!notify_val),
                                CheckBox {
                                    checked: notify_val,
                                    ontoggle: Callback::new({
                                        let mut app_n = app.clone();
                                        move |v| app_n.set_notify(v)
                                    }),
                                }
                                span { "Notify when background transfers finish" }
                            }
                            div { class: "field-hint",
                                if quiet_val {
                                    "Currently suppressed while Quiet mode is enabled"
                                } else {
                                    "Fires once when the queue finishes while the window is unfocused"
                                }
                            }
                        }
                    }

                    // 3. Appearance
                    div { class: "drawer-section",
                        span { class: "drawer-section-title", "Appearance" }

                        div { class: "flag-col",
                            div { class: "field-head",
                                span { class: "field-label", "UI Scale" }
                            }
                            div { class: "row-inline",
                                div { class: "scale-ctl",
                                    button {
                                        id: "scale-dec",
                                        class: "scale-btn",
                                        onclick: move |_| app_dec.adjust_scale(-0.05),
                                        "−"
                                    }
                                    span { class: "scale-val", "{scale_pct}%" }
                                    button {
                                        id: "scale-inc",
                                        class: "scale-btn",
                                        onclick: move |_| app_inc.adjust_scale(0.05),
                                        "+"
                                    }
                                }
                            }
                            div { class: "field-hint", "Adjust interface zoom (85%–160%)" }
                        }
                    }

                    // 4. About & Disclaimer
                    div { class: "drawer-section",
                        span { class: "drawer-section-title", "About & Disclaimer" }
                        div { class: "about-row",
                            span { class: "about-ver", "{app_ver}" }
                            button {
                                id: "repo-link",
                                class: "repo-link",
                                title: APP_REPO_URL,
                                onclick: move |_| {
                                    if let Err(e) = platform::open_url(APP_REPO_URL) {
                                        app_repo.toast(
                                            ToastKind::Error,
                                            "Couldn't open repository URL",
                                            Some(e),
                                        );
                                    }
                                },
                                Icon { name: "link", size: 12 }
                                span { "github.com/AnhNhan/raku-rs" }
                            }
                            p { class: "about-disclaimer", "{rakuten_drive::DISCLAIMER}" }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn WindowEventHandler() -> Element {
    let app = use_context::<App>();
    let mut app_focus = app.clone();
    let app_title = app.clone();
    let window = try_consume_context::<Arc<dyn dioxus_native::winit::window::Window>>();

    use_effect(move || {
        let jobs = app_title.jobs.read();
        let (active, pct, total_bps) = state::aggregate_active_progress(&jobs);
        let title = fmt::window_title_for_progress(APP_DISPLAY_NAME, active, pct, total_bps);
        if let Some(ref w) = window {
            w.set_title(&title);
        }
    });

    use_window_event(move |event, event_loop| match event {
        WindowEvent::Focused(focused) => {
            app_focus.set_window_focused(*focused);
        }
        WindowEvent::DragEntered { id, .. } => {
            if let Ok(dt) = event_loop.data_transfer(*id) {
                if dt.has_type(&TypeHint::UriList) {
                    let _ = event_loop.set_valid_dnd_actions(*id, &[DndAction::Copy]);
                }
            }
        }
        WindowEvent::DragDropped { id, .. } => {
            let _ = event_loop.fetch_data_transfer(*id, &TypeHint::UriList);
        }
        WindowEvent::DataTransferReceived { value, .. } => {
            let Ok(uris) = value.try_as_uris() else {
                return;
            };
            for uri in uris {
                let Some(path) = file_uri_to_path(&uri) else {
                    continue;
                };
                // Only load dropped regular files; ignore directories so dropping a folder
                // never silently changes the output directory.
                if !path.is_file() {
                    continue;
                }
                match std::fs::read_to_string(&path) {
                    Ok(text) => {
                        let added = fmt::parse_links(&text).len();
                        if added == 0 {
                            app.toast(
                                ToastKind::Info,
                                "No links found in dropped file",
                                Some(path.display().to_string()),
                            );
                            continue;
                        }
                        let merged = fmt::merge_links_text(&app.links_text.peek(), &text);
                        let mut sig = app.links_text;
                        sig.set(merged);
                        app.toast(
                            ToastKind::Ok,
                            format!("Loaded {added} link(s)"),
                            Some(path.display().to_string()),
                        );
                    }
                    Err(e) => {
                        app.toast(
                            ToastKind::Error,
                            "Couldn't read dropped file",
                            Some(format!("{}: {e}", path.display())),
                        );
                    }
                }
            }
        }
        _ => {}
    });
    rsx! {}
}

/// Convert a `file://` URI (from OS drag-and-drop) to a local `PathBuf`.
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.trim().strip_prefix("file://")?;
    let raw_path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !raw_path.starts_with('/') {
        return None;
    }
    let bytes = raw_path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                decoded.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let s = String::from_utf8(decoded).ok()?;
    #[cfg(windows)]
    let s = s.strip_prefix('/').unwrap_or(&s).to_string();
    Some(PathBuf::from(s))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[component]
fn ControlsPanel() -> Element {
    let app = use_context::<App>();
    let mut links_focused = use_signal(|| false);
    let mut out_focused = use_signal(|| false);
    let mut cli_copied = use_signal(|| false);

    let raw_links = app.links_text.read().clone();
    let parsed_links = fmt::parse_links(&raw_links);
    let link_count = parsed_links.len();
    let out_val = app.out_dir.read().clone();
    let out_user_set = *app.out_dir_user_set.read();
    let mode_val = *app.mode.read();
    let conc_val = *app.concurrency.read();
    let quiet_val = *app.quiet.read();
    let skip_existing_val = *app.skip_existing.read();
    let busy_mode = *app.busy.read();
    let is_busy = busy_mode.is_some();

    let cli_cmd = fmt::format_cli_command(
        &out_val,
        mode_val,
        conc_val,
        quiet_val,
        skip_existing_val,
        &parsed_links,
    );
    let cli_display = fmt::middle(&cli_cmd, 82);

    let layout_hint = match mode_val {
        DownloadMode::Direct | DownloadMode::ZipExtract => {
            "Per-transfer subfolder: <out>/<code>/… (internal folder tree preserved)"
        }
        DownloadMode::ZipRaw => "Single archive file: <out>/<code>.zip (no extraction)",
    };

    let mode_hint = match mode_val {
        DownloadMode::Direct => {
            "Skips the server ZIP and downloads each individual file in parallel as listed on the website, checking every file's size."
        }
        DownloadMode::ZipExtract => {
            "Streams the server ZIP, unzips on the fly (no temp file), verifies CRC-32 checksums, and deduplicates entries."
        }
        DownloadMode::ZipRaw => {
            "Downloads the single server-generated .zip file as-is without extracting."
        }
    };

    let mut links_sig = app.links_text;
    let app_paste = app.clone();
    let app_file = app.clone();
    let mut app_clear = app.clone();
    let mut app_out_edit = app.clone();
    let app_browse = app.clone();
    let app_open_out = app.clone();
    let mut app_reset_out = app.clone();
    let mut app_m_direct = app.clone();
    let mut app_m_extract = app.clone();
    let mut app_m_raw = app.clone();
    let mut app_dl = app.clone();
    let mut app_inspect = app.clone();
    let mut app_cancel = app.clone();
    let mut app_enter = app.clone();

    let dl_busy = busy_mode == Some(BusyMode::Downloading);
    let inspect_busy = busy_mode == Some(BusyMode::Inspecting);

    let dl_label = if is_busy {
        if link_count > 1 {
            format!("Queue {link_count} links")
        } else {
            "Queue link".to_string()
        }
    } else if link_count > 1 {
        format!("Download {link_count} links")
    } else {
        "Download".to_string()
    };

    let inspect_label = if inspect_busy {
        "Inspecting…"
    } else {
        "Inspect"
    };

    let cli_for_copy = cli_cmd.clone();
    let app_copy_toast = app.clone();

    rsx! {
        div { class: "panel",
            // 1. LINKS + --links-file
            div { class: "field-group",
                div { class: "field-head",
                    span { class: "field-label", "Share Links" }
                    span { class: "flag-pill", "LINKS · --links-file" }
                    if link_count > 0 {
                        span { class: "count-pill",
                            if link_count == 1 { "1 link" } else { "{link_count} links" }
                        }
                    }
                    div { class: "field-tools",
                        Btn {
                            small: true,
                            icon: Some("paste"),
                            onclick: move |_| {
                                if let Some(clip) = platform::clipboard_paste() {
                                    let merged = fmt::merge_links_text(&app_paste.links_text.peek(), &clip);
                                    let mut sig = app_paste.links_text;
                                    sig.set(merged);
                                } else {
                                    app_paste.toast(ToastKind::Info, "Clipboard is empty", None);
                                }
                            },
                            "Paste"
                        }
                        Btn {
                            small: true,
                            icon: Some("file"),
                            onclick: move |_| {
                                let app_f = app_file.clone();
                                spawn(async move {
                                    if let Some(path) = platform::pick_links_file().await {
                                        match tokio::fs::read_to_string(&path).await {
                                            Ok(text) => {
                                                let added = fmt::parse_links(&text).len();
                                                let merged = fmt::merge_links_text(&app_f.links_text.peek(), &text);
                                                let mut sig = app_f.links_text;
                                                sig.set(merged);
                                                app_f.toast(
                                                    ToastKind::Ok,
                                                    format!("Loaded {added} link(s)"),
                                                    Some(path.display().to_string()),
                                                );
                                            }
                                            Err(e) => {
                                                app_f.toast(
                                                    ToastKind::Error,
                                                    "Couldn't read links file",
                                                    Some(format!("{}: {e}", path.display())),
                                                );
                                            }
                                        }
                                    }
                                });
                            },
                            "Load links file…"
                        }
                        if !raw_links.trim().is_empty() {
                            Btn {
                                small: true,
                                kind: BtnKind::Ghost,
                                icon: Some("x"),
                                onclick: move |_| app_clear.links_text.set(String::new()),
                                "Clear"
                            }
                        }
                    }
                }
                textarea {
                    id: "links-input",
                    class: "input mono",
                    class: if links_focused() { "focused" },
                    rows: "2",
                    value: "{raw_links}",
                    placeholder: "https://www.rakuten-drive.com/dl/… or /transfer/download/… (one link or code per line)",
                    onfocus: move |_| links_focused.set(true),
                    onfocusout: move |_| links_focused.set(false),
                    oninput: move |evt| links_sig.set(evt.value()),
                    onkeydown: move |evt| {
                        if evt.modifiers().ctrl() && matches!(evt.key(), Key::Named(NamedKey::Enter)) {
                            app_enter.start_batch(false);
                        }
                    },
                }
            }

            // 2. --out <DIR>
            div { class: "field-group",
                div { class: "field-head",
                    span { class: "field-label", "Output Directory" }
                    span { class: "flag-pill", "--out <DIR>" }
                }
                div { class: "row-inline",
                    div { class: "input-grow",
                        input {
                            id: "out-input",
                            class: "input mono",
                            class: if out_focused() { "focused" },
                            r#type: "text",
                            value: "{out_val}",
                            placeholder: ".",
                            onfocus: move |_| out_focused.set(true),
                            onfocusout: move |_| out_focused.set(false),
                            oninput: move |evt| app_out_edit.set_out_dir(evt.value()),
                        }
                    }
                    Btn {
                        icon: Some("folder"),
                        onclick: move |_| {
                            let mut app_b = app_browse.clone();
                            let start = PathBuf::from(app_b.out_dir.peek().trim());
                            spawn(async move {
                                if let Some(chosen) = platform::pick_folder(Some(start)).await {
                                    app_b.set_out_dir(chosen.display().to_string());
                                }
                            });
                        },
                        "Browse…"
                    }
                    Btn {
                        icon: Some("open-folder"),
                        onclick: move |_| {
                            let p = PathBuf::from(app_open_out.out_dir.peek().trim());
                            if let Err(e) = platform::open_in_file_manager(&p) {
                                app_open_out.toast(ToastKind::Error, "Couldn't open folder", Some(e));
                            }
                        },
                        "Open"
                    }
                    if out_user_set {
                        Btn {
                            kind: BtnKind::Ghost,
                            icon: Some("retry"),
                            onclick: move |_| app_reset_out.reset_out_dir(),
                            "Reset"
                        }
                    }
                }
                div { class: "field-hint", "{layout_hint}" }
            }

            // 3. Download Mode (--zip[=raw|extract])
            div { class: "field-group",
                div { class: "field-head",
                    span { class: "field-label", "Download Mode" }
                    span { class: "flag-pill", "--zip[=raw|extract]" }
                }
                div { class: "segmented",
                    button {
                        id: "mode-direct",
                        class: "seg",
                        class: if mode_val == DownloadMode::Direct { "active" },
                        onclick: move |_| app_m_direct.set_mode(DownloadMode::Direct),
                        "Files (Fast)"
                    }
                    button {
                        id: "mode-zip-extract",
                        class: "seg",
                        class: if mode_val == DownloadMode::ZipExtract { "active" },
                        onclick: move |_| app_m_extract.set_mode(DownloadMode::ZipExtract),
                        "Extract ZIP (CRC-32)"
                    }
                    button {
                        id: "mode-zip-raw",
                        class: "seg",
                        class: if mode_val == DownloadMode::ZipRaw { "active" },
                        onclick: move |_| app_m_raw.set_mode(DownloadMode::ZipRaw),
                        "Save .zip"
                    }
                }
                div { class: "field-hint", "{mode_hint}" }
            }

            // 4. Primary actions + live equivalent CLI command preview
            div { class: "action-bar",
                Btn {
                    kind: BtnKind::Primary,
                    icon: Some("download"),
                    disabled: link_count == 0,
                    busy: dl_busy,
                    onclick: move |_| app_dl.start_batch(false),
                    "{dl_label}"
                }
                Btn {
                    icon: Some("eye"),
                    disabled: link_count == 0,
                    busy: inspect_busy,
                    onclick: move |_| app_inspect.start_batch(true),
                    "{inspect_label}"
                }
                if is_busy {
                    Btn {
                        kind: BtnKind::Danger,
                        icon: Some("x"),
                        onclick: move |_| app_cancel.cancel_active(),
                        "Cancel all"
                    }
                }
                div { class: "cli-preview",
                    span { class: "cli-prompt", "$" }
                    // Keep the full CLI string in a hidden attribute/span for tests & accessibility,
                    // while rendering the middle-truncated preview so it never clips mid-character.
                    span { id: "cli-preview-text", class: "cli-cmd", title: "{cli_cmd}", "{cli_display}" }
                    div { class: "cli-divider" }
                    Btn {
                        small: true,
                        kind: BtnKind::Ghost,
                        icon: if cli_copied() { Some("check") } else { Some("copy") },
                        onclick: move |_| {
                            if platform::clipboard_copy(&cli_for_copy) {
                                cli_copied.set(true);
                                spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
                                    cli_copied.set(false);
                                });
                            } else {
                                app_copy_toast.toast(ToastKind::Error, "Clipboard unavailable", None);
                            }
                        },
                        if cli_copied() { "Copied" } else { "Copy CLI" }
                    }
                }
            }
        }
    }
}

#[component]
fn JobsSection() -> Element {
    let app = use_context::<App>();
    let jobs = app.jobs.read().clone();
    if jobs.is_empty() {
        return rsx! {
            Empty {
                icon: "download",
                title: "Ready to download share links",
                sub: "Paste one or more share links above (or load a --links-file), pick a mode, and click Download or Inspect.",
            }
        };
    }

    let total = jobs.len();
    let (active, overall_pct, total_bps) = state::aggregate_active_progress(&jobs);
    let finished = total - active;
    let worst_exit = jobs
        .iter()
        .filter_map(|j| j.stage.exit_code())
        .max()
        .unwrap_or(0);

    let active_summary = {
        let mut parts = vec![format!("{active} active")];
        if let Some(pct) = overall_pct {
            parts.push(format!("{pct}%"));
        }
        if total_bps > 0 {
            parts.push(fmt::rate(total_bps));
        }
        parts.join(" · ")
    };

    let mut app_clear = app.clone();

    rsx! {
        div { class: "section-head",
            span { class: "section-title", "Transfers ({total})" }
            if active > 0 {
                span { class: "badge badge-run", "{active_summary}" }
            } else if worst_exit == 0 {
                span { class: "badge badge-ok", "Batch OK (exit 0)" }
            } else {
                span { class: "badge badge-err", "Batch exit {worst_exit}" }
            }
            div { class: "section-rule" }
            if finished > 0 {
                Btn {
                    small: true,
                    kind: BtnKind::Ghost,
                    icon: Some("trash"),
                    onclick: move |_| app_clear.clear_finished(),
                    "Clear finished"
                }
            }
        }
        div { class: "jobs-list",
            for job in jobs {
                {
                    let key = job.id;
                    rsx! { JobCard { key: "{key}", job } }
                }
            }
        }
    }
}

#[component]
fn JobCard(job: TransferJob) -> Element {
    let app = use_context::<App>();
    let id = job.id;
    let title = job.display_title();
    let code_label = job
        .meta
        .as_ref()
        .map(|m| m.code.clone())
        .unwrap_or_else(|| fmt::middle(&job.input, 24));
    let mode_tag = match job.mode {
        DownloadMode::Direct => "Files",
        DownloadMode::ZipExtract => "ZIP extract",
        DownloadMode::ZipRaw => "ZIP archive",
    };

    let (badge_cls, badge_text, is_spin) = match &job.stage {
        JobStage::Queued => ("badge-muted", "Queued".to_string(), false),
        JobStage::Resolving => ("badge-run", "Resolving…".to_string(), true),
        JobStage::Listing => ("badge-run", "Listing files…".to_string(), true),
        JobStage::Downloading => (
            "badge-run",
            if job.mode == DownloadMode::ZipExtract {
                "Downloading & extracting…".to_string()
            } else {
                "Downloading…".to_string()
            },
            true,
        ),
        JobStage::Inspected => ("badge-ok", "Inspected".to_string(), false),
        JobStage::Done => ("badge-ok", "Done".to_string(), false),
        JobStage::Incomplete { .. } => ("badge-warn", "Incomplete (exit 1)".to_string(), false),
        JobStage::Failed { class, .. } => (
            "badge-err",
            format!("{} (exit {})", class.label(), class.exit_code()),
            false,
        ),
        JobStage::Cancelled => ("badge-muted", "Cancelled".to_string(), false),
    };

    let bar_state = match &job.stage {
        JobStage::Done => "done",
        JobStage::Failed { .. } | JobStage::Incomplete { .. } => "failed",
        _ => "",
    };
    let show_bar = matches!(
        job.stage,
        JobStage::Downloading | JobStage::Done | JobStage::Incomplete { .. }
    );
    let frac = job.progress_fraction();
    let pct_label = format!("{:.0}%", (frac * 100.0).clamp(0.0, 100.0));

    let err_banner: Option<String> = match &job.stage {
        JobStage::Failed { message, .. } => Some(message.clone()),
        JobStage::Incomplete { reason } => Some(reason.clone()),
        _ => None,
    };

    // Completeness warning: extracted tree vs the API's totals. Warns, not fails.
    let count_warning: Option<String> = match (&job.meta, &job.extract_report) {
        (Some(meta), Some(ext)) => {
            let cc = ext.check_against(meta);
            if cc.ok() {
                None
            } else {
                Some(format!(
                    "Expected {} files / {}, got {} / {}",
                    cc.expected_files,
                    fmt::bytes(cc.expected_bytes),
                    cc.actual_files,
                    fmt::bytes(cc.actual_bytes)
                ))
            }
        }
        _ => None,
    };

    let has_details =
        !job.files.is_empty() || !job.file_outcomes.is_empty() || job.extract_report.is_some();
    let caret_icon = if job.expanded {
        "chevron-down"
    } else {
        "chevron-right"
    };

    // Compose crisp `·`-separated metadata and right-aligned live transfer stats.
    let mut left_stats: Vec<String> = Vec::new();
    let mut right_stats: Vec<String> = Vec::new();
    let mut expiry_badge: Option<(&'static str, String)> = None;
    if let Some(meta) = &job.meta {
        if let Some(ref sel) = job.selected_files {
            left_stats.push(format!("{} of {} files", sel.len(), meta.file_count));
        } else {
            left_stats.push(format!("{} files", meta.file_count));
        }
        left_stats.push(fmt::bytes(
            job.bytes_total
                .filter(|_| job.selected_files.is_some())
                .unwrap_or(meta.file_size),
        ));
        let exp_str = fmt::expiry(meta.expires_at);
        match fmt::expiry_urgency(meta.expires_at) {
            fmt::ExpiryUrgency::Urgent => {
                let txt = if exp_str == "expired" {
                    "expired".to_string()
                } else {
                    format!("expires {exp_str}")
                };
                expiry_badge = Some(("badge-err", txt));
            }
            fmt::ExpiryUrgency::Soon => {
                expiry_badge = Some(("badge-warn", format!("expires {exp_str}")));
            }
            fmt::ExpiryUrgency::Normal => {
                left_stats.push(format!("expires {exp_str}"));
            }
        }
        if let Some(ext) = &job.extract_report {
            left_stats.push(format!(
                "{} extracted · {} deduped · {} renamed",
                ext.extracted, ext.deduped, ext.renamed
            ));
        } else if !job.file_outcomes.is_empty() {
            let ok_n = job.ok_files();
            let fail_n = job.failed_files();
            let expected_n = job
                .selected_files
                .as_ref()
                .map(|s| s.len() as u64)
                .unwrap_or(meta.file_count);
            if fail_n > 0 {
                left_stats.push(format!("{ok_n}/{expected_n} ok · {fail_n} failed"));
            } else {
                left_stats.push(format!("{ok_n}/{expected_n} files"));
            }
        }

        if job.bytes_done > 0 || matches!(job.stage, JobStage::Downloading) {
            if let Some(total) = job.bytes_total.filter(|&t| t > 0) {
                right_stats.push(format!(
                    "{} / {} ({pct_label})",
                    fmt::bytes(job.bytes_done),
                    fmt::bytes(total)
                ));
            } else {
                right_stats.push(fmt::bytes(job.bytes_done));
            }
        }
        if job.speed_bps > 0 {
            right_stats.push(fmt::rate(job.speed_bps));
        }
        if let Some(eta) = job.eta_secs.filter(|&s| s > 0) {
            right_stats.push(format!("ETA {}", fmt::eta(eta)));
        }
    }
    let left_line = left_stats.join("  ·  ");
    let right_line = right_stats.join("  ·  ");

    // Order per-file activity: failures pinned first, then newest completions first so
    // live downloads visibly stream at the top without manual scrolling.
    let mut ordered_outcomes: Vec<(usize, &rakuten_drive::fetch::FileResult)> =
        job.file_outcomes.iter().enumerate().collect();
    ordered_outcomes.sort_by(|(ia, a), (ib, b)| {
        let fa = matches!(a.outcome, Outcome::Failed { .. });
        let fb = matches!(b.outcome, Outcome::Failed { .. });
        fb.cmp(&fa).then_with(|| ib.cmp(ia))
    });

    let mut app_toggle = app.clone();
    let app_open = app.clone();
    let mut app_dl_card = app.clone();
    let mut app_retry_card = app.clone();
    let mut app_cancel_card = app.clone();
    let dest_for_open = job.dest_path.clone();
    let is_inspected = matches!(job.stage, JobStage::Inspected);
    let is_active = job.stage.is_active();
    let is_retryable = matches!(
        job.stage,
        JobStage::Failed { .. } | JobStage::Incomplete { .. } | JobStage::Cancelled
    );

    let current_mode = *app.mode.read();
    let partial_allowed = current_mode == DownloadMode::Direct;
    let total_files = job.files.len();
    let selected_count = job
        .files
        .iter()
        .filter(|f| job.inspected_selection.contains(&f.path))
        .count();
    let selected_bytes: u64 = job
        .files
        .iter()
        .filter(|f| job.inspected_selection.contains(&f.path))
        .map(|f| f.size)
        .sum();
    let inspect_dl_disabled =
        is_inspected && partial_allowed && total_files > 0 && selected_count == 0;
    let inspect_dl_label = if partial_allowed && total_files > 0 && selected_count < total_files {
        format!(
            "Download {selected_count}/{total_files} ({})",
            fmt::bytes(selected_bytes)
        )
    } else {
        "Download".to_string()
    };

    let needle = job.file_filter.trim().to_ascii_lowercase();
    let filtered_files: Vec<(usize, &rakuten_drive::api::FileEntry)> = if is_inspected {
        job.files
            .iter()
            .enumerate()
            .filter(|(_, f)| needle.is_empty() || f.path.to_ascii_lowercase().contains(&needle))
            .collect()
    } else {
        Vec::new()
    };
    let filtered_total = filtered_files.len();
    let mut filter_focused = use_signal(|| false);
    let mut app_filter = app.clone();
    let mut app_sel_all = app.clone();
    let mut app_sel_none = app.clone();
    let selected_set: HashSet<String> = job.inspected_selection.clone();

    rsx! {
        div { class: "job-card",
            div { class: "job-top",
                span { class: "job-title", "{title}" }
                if code_label != title {
                    span { class: "job-code", "{code_label}" }
                }
                span { class: "flag-pill", "{mode_tag}" }
                if let Some((exp_cls, exp_txt)) = expiry_badge {
                    span { class: "badge {exp_cls}", "{exp_txt}" }
                }
                div { class: "job-actions",
                    span { class: "badge {badge_cls}",
                        if is_spin {
                            Spinner { size: 12 }
                        }
                        "{badge_text}"
                    }
                    if is_inspected {
                        Btn {
                            small: true,
                            kind: BtnKind::Primary,
                            icon: Some("download"),
                            disabled: inspect_dl_disabled,
                            onclick: move |_| {
                                app_dl_card.download_inspected_job(id);
                            },
                            "{inspect_dl_label}"
                        }
                    }
                    if is_retryable {
                        Btn {
                            small: true,
                            icon: Some("retry"),
                            onclick: move |_| app_retry_card.retry_job(id),
                            "Retry"
                        }
                    }
                    if is_active {
                        Btn {
                            small: true,
                            kind: BtnKind::Danger,
                            icon: Some("x"),
                            onclick: move |_| app_cancel_card.cancel_job(id),
                            "Cancel"
                        }
                    }
                    if let Some(dest) = dest_for_open {
                        Btn {
                            small: true,
                            icon: Some("open-folder"),
                            onclick: move |_| {
                                if let Err(e) = platform::open_in_file_manager(&dest) {
                                    app_open.toast(ToastKind::Error, "Couldn't open destination", Some(e));
                                }
                            },
                            "Open"
                        }
                    }
                    if has_details {
                        Btn {
                            small: true,
                            kind: BtnKind::Ghost,
                            icon: Some(caret_icon),
                            onclick: move |_| app_toggle.toggle_job_expanded(id),
                            if job.expanded { "Hide" } else { "Details" }
                        }
                    }
                }
            }

            if !left_line.is_empty() || !right_line.is_empty() {
                div { class: "job-meta",
                    span { class: "job-meta-left", "{left_line}" }
                    if !right_line.is_empty() {
                        span { class: "job-meta-right", "{right_line}" }
                    }
                }
            }

            if show_bar {
                Bar { frac, state: bar_state, thin: false }
            }

            if let Some(msg) = err_banner {
                div { class: "job-error",
                    Icon { name: "alert", size: 14 }
                    span { "{msg}" }
                }
            }

            if let Some(msg) = count_warning {
                div { class: "job-warn",
                    Icon { name: "alert", size: 14 }
                    span { "{msg}" }
                }
            }

            if job.expanded && has_details {
                div { class: "files-box",
                    if !ordered_outcomes.is_empty() {
                        for (seq_idx, res) in ordered_outcomes.into_iter().take(120) {
                            {
                                let num = seq_idx + 1;
                                let (st_cls, st_txt, note) = match &res.outcome {
                                    Outcome::Ok { bytes, .. } => (
                                        "file-status-ok",
                                        "OK",
                                        fmt::bytes(*bytes),
                                    ),
                                    Outcome::Skipped { .. } => (
                                        "file-status-ok",
                                        "SKIP",
                                        "already on disk".to_string(),
                                    ),
                                    Outcome::Failed { error } => (
                                        "file-status-fail",
                                        "FAIL",
                                        error.clone(),
                                    ),
                                };
                                let is_fail = matches!(res.outcome, Outcome::Failed { .. });
                                rsx! {
                                    div { class: "file-row", key: "out-{seq_idx}",
                                        span { class: "{st_cls}", "{st_txt}" }
                                        span { class: "file-seq", "#{num}" }
                                        span { class: "file-path", "{res.path}" }
                                        span { class: if is_fail { "file-err" } else { "file-note" }, "{note}" }
                                    }
                                }
                            }
                        }
                    } else if is_inspected && !job.files.is_empty() {
                        div { class: "inspect-bar",
                            input {
                                class: "input mono inspect-filter",
                                class: if filter_focused() { "focused" },
                                r#type: "text",
                                value: "{job.file_filter}",
                                placeholder: "Filter files…",
                                onfocus: move |_| filter_focused.set(true),
                                onfocusout: move |_| filter_focused.set(false),
                                oninput: move |evt| app_filter.set_inspected_filter(id, evt.value()),
                            }
                            Btn {
                                small: true,
                                kind: BtnKind::Ghost,
                                disabled: !partial_allowed,
                                onclick: move |_| app_sel_all.select_inspected_matching(id, true),
                                if needle.is_empty() { "Select all" } else { "Select matching" }
                            }
                            Btn {
                                small: true,
                                kind: BtnKind::Ghost,
                                disabled: !partial_allowed,
                                onclick: move |_| app_sel_none.select_inspected_matching(id, false),
                                if needle.is_empty() { "None" } else { "Deselect matching" }
                            }
                            span { class: "inspect-summary",
                                "{selected_count}/{total_files} selected · {fmt::bytes(selected_bytes)}"
                            }
                        }
                        if !partial_allowed {
                            div { class: "inspect-hint",
                                "Switch to Files (Fast) to pick individual files (ZIP modes always download the full archive)."
                            }
                        }
                        for (idx, f) in filtered_files.into_iter().take(200) {
                            {
                                let num = idx + 1;
                                let sz = fmt::bytes(f.size);
                                let fpath = f.path.clone();
                                let fpath_cb = fpath.clone();
                                let checked = !partial_allowed || selected_set.contains(&fpath);
                                let mut app_row = app.clone();
                                let mut app_cb = app.clone();
                                rsx! {
                                    div {
                                        class: "file-row",
                                        class: if partial_allowed { "selectable" },
                                        class: if !checked { "dimmed" },
                                        key: "f-{idx}",
                                        onclick: move |_| {
                                            if partial_allowed {
                                                app_row.toggle_inspected_file(id, &fpath);
                                            }
                                        },
                                        CheckBox {
                                            checked,
                                            disabled: !partial_allowed,
                                            ontoggle: Callback::new(move |_| {
                                                app_cb.toggle_inspected_file(id, &fpath_cb);
                                            }),
                                        }
                                        span { class: "file-seq", "#{num}" }
                                        span { class: "file-path", "{f.path}" }
                                        span { class: "file-note", "{sz}" }
                                    }
                                }
                            }
                        }
                        if filtered_total > 200 {
                            {
                                let extra = filtered_total - 200;
                                rsx! {
                                    div { class: "files-more",
                                        "+{extra} more matching files — use filter to narrow"
                                    }
                                }
                            }
                        }
                    } else if !job.files.is_empty() {
                        for (idx, f) in job.files.iter().enumerate().take(200) {
                            {
                                let num = idx + 1;
                                let sz = fmt::bytes(f.size);
                                rsx! {
                                    div { class: "file-row", key: "f-{idx}",
                                        span { class: "file-seq", "#{num}" }
                                        span { class: "file-path", "{f.path}" }
                                        span { class: "file-note", "{sz}" }
                                    }
                                }
                            }
                        }
                    } else if let Some(ext) = &job.extract_report {
                        div { class: "file-row",
                            span { class: "file-status-ok", "ZIP" }
                            span { class: "file-path",
                                "Extracted {ext.extracted} unique files ({ext.deduped} duplicate entries collapsed, {ext.renamed} collisions renamed)"
                            }
                        }
                        for (idx, bad) in ext.crc_failed.iter().enumerate() {
                            div { class: "file-row", key: "crc-{idx}",
                                span { class: "file-status-fail", "CRC" }
                                span { class: "file-path", "{bad}" }
                                span { class: "file-err", "CRC-32 mismatch" }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn HistorySection() -> Element {
    let app = use_context::<App>();
    let entries = app.history.read().clone();
    if entries.is_empty() {
        return rsx! {};
    }

    let count = entries.len();
    let open = *app.history_open.read();
    let mut open_sig = app.history_open;
    let mut app_clear = app.clone();

    rsx! {
        div { class: "section-head",
            Btn {
                small: true,
                kind: BtnKind::Ghost,
                icon: Some(if open { "chevron-down" } else { "chevron-right" }),
                onclick: move |_| open_sig.set(!open),
                "History ({count})"
            }
            div { class: "section-rule" }
            if open {
                Btn {
                    small: true,
                    kind: BtnKind::Ghost,
                    icon: Some("trash"),
                    onclick: move |_| app_clear.clear_history(),
                    "Clear history"
                }
            }
        }
        if open {
            div { class: "jobs-list",
                for entry in entries {
                    {
                        let key = entry.id;
                        let mode_tag = match entry.mode {
                            DownloadMode::Direct => "Files",
                            DownloadMode::ZipExtract => "ZIP extract",
                            DownloadMode::ZipRaw => "ZIP archive",
                        };
                        let badge_cls = entry.status.badge_class();
                        let badge_txt = entry.status.label();
                        let meta_line = if entry.file_count > 0 {
                            format!("{} files  ·  {}", entry.file_count, fmt::bytes(entry.file_size))
                        } else {
                            entry.out_dir.display().to_string()
                        };
                        let dest_opt = entry.dest_path.clone();
                        let entry_for_retry = entry.clone();
                        let app_open = app.clone();
                        let mut app_retry = app.clone();
                        let mut app_remove = app.clone();
                        rsx! {
                            div { class: "job-card", key: "hist-{key}",
                                div { class: "job-top",
                                    span { class: "job-title", "{entry.title}" }
                                    if entry.code != entry.title {
                                        span { class: "job-code", "{entry.code}" }
                                    }
                                    span { class: "flag-pill", "{mode_tag}" }
                                    div { class: "job-actions",
                                        span { class: "badge {badge_cls}", "{badge_txt}" }
                                        Btn {
                                            small: true,
                                            icon: Some("retry"),
                                            onclick: move |_| app_retry.retry_history_entry(entry_for_retry.clone()),
                                            "Re-download"
                                        }
                                        if let Some(dest) = dest_opt {
                                            Btn {
                                                small: true,
                                                icon: Some("open-folder"),
                                                onclick: move |_| {
                                                    if let Err(e) = platform::open_in_file_manager(&dest) {
                                                        app_open.toast(ToastKind::Error, "Couldn't open destination", Some(e));
                                                    }
                                                },
                                                "Open"
                                            }
                                        }
                                        Btn {
                                            small: true,
                                            kind: BtnKind::Ghost,
                                            icon: Some("x"),
                                            onclick: move |_| app_remove.remove_history_entry(key),
                                            "Remove"
                                        }
                                    }
                                }
                                div { class: "job-meta",
                                    span { class: "job-meta-left", "{meta_line}" }
                                }
                                if let Some(ref detail) = entry.detail {
                                    div { class: "job-error",
                                        Icon { name: "alert", size: 14 }
                                        span { "{detail}" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
