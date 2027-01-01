//! Headless end-to-end tests for `rakuten-ui`, driving the real `DioxusDocument` + `blitz-dom`
//! layout/hit-testing tree and `rakuten-drive` against a local `wiremock::MockServer`.
//!
//! Runs under plain `cargo test --workspace` with no display server, GPU, or network access.

use std::any::Any;
use std::cell::RefCell;
use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use blitz_dom::{BaseDocument, Document};
use blitz_traits::events::{
    BlitzPointerEvent, BlitzPointerId, MouseEventButton, MouseEventButtons, Point, PointerCoords,
    PointerDetails, UiEvent,
};
use blitz_traits::shell::{ColorScheme, Viewport};
use dioxus_native::prelude::dioxus_html::PlatformEventData;
use dioxus_native::prelude::dioxus_vdom::{ElementId, VirtualDom};
use dioxus_native::prelude::document::NoOpDocument;
use dioxus_native::prelude::keyboard_types::Modifiers;
use dioxus_native::prelude::*;
use dioxus_native::{synthetic_form_event, DioxusDocument, DocumentConfig, NodeId};
use rakuten_drive::api::ApiClient;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use crate::history;
use crate::prefs::{self, DownloadMode};
use crate::state::App;
use crate::{parse_startup_args, use_app_state, AppShell, BootConfig, StartupArgs};

const FUTURE: i64 = 4_102_444_800; // year 2100

fn test_root() -> Element {
    let boot = consume_context::<BootConfig>();
    let _app = use_app_state(boot);
    rsx! { AppShell { include_fonts: false } }
}

struct Harness {
    doc: DioxusDocument,
    app: Rc<RefCell<Option<App>>>,
    _tmp: tempfile::TempDir,
}

impl Drop for Harness {
    fn drop(&mut self) {
        prefs::set_test_path(None);
        history::set_test_path(None);
    }
}

impl Harness {
    fn new(api_base: String, args: StartupArgs) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        prefs::set_test_path(Some(tmp.path().join("ui.toml")));
        history::set_test_path(Some(tmp.path().join("history.json")));

        let app_cell: Rc<RefCell<Option<App>>> = Rc::new(RefCell::new(None));
        let app_cb = Rc::clone(&app_cell);

        let boot = BootConfig {
            api: ApiClient::with_api_base(api_base),
            args,
            default_out_dir: None,
            startup_warning: None,
            on_init: Some(Rc::new(move |a| {
                *app_cb.borrow_mut() = Some(a);
            })),
        };

        let vdom = VirtualDom::new(test_root);
        vdom.provide_root_context(Rc::new(NoOpDocument) as Rc<dyn document::Document>);
        vdom.provide_root_context(boot);

        let mut doc = DioxusDocument::new(
            vdom,
            DocumentConfig {
                viewport: Some(Viewport::new(960, 760, 1.0, ColorScheme::Dark)),
                ..Default::default()
            },
        );
        doc.initial_build();
        doc.inner_mut().resolve(0.0);

        Self {
            doc,
            app: app_cell,
            _tmp: tmp,
        }
    }

    fn app(&self) -> App {
        self.app.borrow().clone().expect("app initialized")
    }

    fn pump(&mut self) {
        for _ in 0..32 {
            if !self.doc.poll(None) {
                break;
            }
        }
        self.doc.inner_mut().resolve(0.0);
    }

    fn text(&self) -> String {
        let inner = self.doc.inner();
        inner
            .query_selector(".shell")
            .ok()
            .flatten()
            .and_then(|id| inner.get_node(id))
            .map(|n| normalize_ws(&n.text_content()))
            .unwrap_or_default()
    }

    fn query(&self, selector: &str) -> NodeId {
        self.doc
            .inner()
            .query_selector(selector)
            .unwrap_or_else(|e| panic!("invalid selector {selector:?}: {e:?}"))
            .unwrap_or_else(|| panic!("selector {selector:?} matched nothing"))
    }

    fn query_all(&self, selector: &str) -> Vec<NodeId> {
        self.doc
            .inner()
            .query_selector_all(selector)
            .unwrap_or_else(|e| panic!("invalid selector {selector:?}: {e:?}"))
            .into_iter()
            .collect()
    }

    fn node_text(&self, id: NodeId) -> String {
        self.doc
            .inner()
            .get_node(id)
            .map(|n| normalize_ws(&n.text_content()))
            .unwrap_or_default()
    }

    fn attr(&self, id: NodeId, name: &str) -> Option<String> {
        self.doc
            .inner()
            .get_node(id)
            .and_then(|n| n.element_data())
            .and_then(|el| el.attrs.iter().find(|a| *a.name.local == *name))
            .map(|a| a.value.clone())
    }

    fn find_button(&self, label: &str) -> NodeId {
        let mut seen = Vec::new();
        for id in self.query_all("button") {
            let t = self.node_text(id);
            if t == label || t.contains(label) {
                return id;
            }
            seen.push(t);
        }
        panic!("button {label:?} not found; visible: {seen:?}");
    }

    fn click(&mut self, id: NodeId) {
        self.pump();
        let (x, y) = {
            let inner = self.doc.inner();
            let node = inner.get_node(id).expect("click target");
            let size = node.final_layout().size;
            let pos = node.absolute_position(size.width * 0.5, size.height * 0.5);
            (pos.x, pos.y)
        };
        let down = pointer_event(x, y, MouseEventButton::Main, MouseEventButtons::Primary);
        let up = pointer_event(x, y, MouseEventButton::Main, MouseEventButtons::None);
        self.doc.handle_ui_event(UiEvent::PointerDown(down));
        self.doc.handle_ui_event(UiEvent::PointerUp(up));
        self.pump();
    }

    fn click_button(&mut self, label: &str) {
        let id = self.find_button(label);
        self.click(id);
    }

    fn set_input(&mut self, selector: &str, value: &str) {
        self.pump();
        let id = self.query(selector);
        let elem_id = {
            let inner = self.doc.inner();
            dioxus_id_of(&inner, id).expect("dioxus element id")
        };
        let data = synthetic_form_event(value, vec![]);
        let event = dioxus_native::prelude::dioxus_vdom::Event::new(
            Rc::new(PlatformEventData::new(data)) as Rc<dyn Any>,
            true,
        );
        self.doc
            .vdom
            .runtime()
            .handle_event("input", event, elem_id);
        self.pump();
    }

    async fn wait_text(&mut self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.pump();
            if self.text().contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?}\n--- DOM text ---\n{}",
                self.text()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn pointer_event(
    x: f32,
    y: f32,
    button: MouseEventButton,
    buttons: MouseEventButtons,
) -> BlitzPointerEvent {
    BlitzPointerEvent {
        id: BlitzPointerId::mouse(),
        is_primary: true,
        coords: PointerCoords {
            page_x: x,
            page_y: y,
            screen_x: x,
            screen_y: y,
            client_x: x,
            client_y: y,
        },
        button,
        buttons,
        mods: Modifiers::empty(),
        details: PointerDetails::default(),
        element: Point::default(),
        active_pointers: Default::default(),
    }
}

fn dioxus_id_of(doc: &BaseDocument, mut node_id: NodeId) -> Option<ElementId> {
    loop {
        let node = doc.get_node(node_id)?;
        if let Some(el) = node.element_data() {
            if let Some(attr) = el.attrs.iter().find(|a| *a.name.local == *"data-dioxus-id") {
                if let Ok(raw) = attr.value.parse::<usize>() {
                    return Some(ElementId::from_raw(raw));
                }
            }
        }
        node_id = node.parent?;
    }
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        w.start_file(*name, SimpleFileOptions::default()).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

async fn mount_transfer(server: &MockServer, code: &str, files: &[(&str, &[u8])]) {
    let total_size: u64 = files.iter().map(|(_, b)| b.len() as u64).sum();
    Mock::given(method("POST"))
        .and(path(format!("/transfer/v1/key/relay/query/{code}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "key": code,
            "transfer_id": format!("tid-{code}"),
            "server": server.uri(),
            "file_count": files.len(),
            "file_size": total_size,
            "expires_at": FUTURE,
            "has_password": false,
            "summary": format!("Album {code}")
        })))
        .mount(server)
        .await;

    let list_entries: Vec<serde_json::Value> = files
        .iter()
        .enumerate()
        .map(|(i, (p, b))| {
            json!({
                "path": p,
                "name": "",
                "size": b.len(),
                "prefix": "",
                "key": format!("k{i}"),
                "downloadable": true,
                "group": code
            })
        })
        .collect();

    Mock::given(method("GET"))
        .and(path(format!("/v1/link/{code}/list")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "files": list_entries
        })))
        .mount(server)
        .await;

    for (idx, (p, bytes)) in files.iter().enumerate() {
        let dl_route = format!("/dl/{code}/{idx}");
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{code}/view")))
            .and(wiremock::matchers::body_partial_json(json!({ "path": p })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "url": format!("{}{}", server.uri(), dl_route)
            })))
            .mount(server)
            .await;

        Mock::given(method("GET"))
            .and(path(dl_route))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
            .mount(server)
            .await;
    }

    // Also mount zip endpoints (`key/search` + `download/web` + `/zip/{code}`).
    Mock::given(method("POST"))
        .and(path(format!("/transfer/v1/key/search/{code}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/link/{code}/download/web")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "url": format!("{}/zip/{code}", server.uri())
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/zip/{code}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(make_zip(files)))
        .mount(server)
        .await;
}

#[tokio::test]
async fn startup_cli_flags_hydrate_controls_and_cli_preview() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let links_file = dir.path().join("batch.txt");
    std::fs::write(
        &links_file,
        "CODEA\nhttps://www.rakuten-drive.com/dl/CODEB\n",
    )
    .unwrap();

    let out_dir = dir.path().join("downloads");
    let (parsed, warn) = parse_startup_args(vec![
        "rakuten-ui".into(),
        "--out".into(),
        out_dir.display().to_string(),
        "--zip=extract".into(),
        "--concurrency".into(),
        "16".into(),
        "--links-file".into(),
        links_file.display().to_string(),
        "--quiet".into(),
        "--skip-existing".into(),
        "CODEC".into(),
    ]);
    assert!(warn.is_none());

    let mut h = Harness::new(server.uri(), parsed);
    let app = h.app();
    assert_eq!(*app.mode.peek(), DownloadMode::ZipExtract);
    assert_eq!(*app.concurrency.peek(), 16);
    assert!(*app.quiet.peek());
    assert!(*app.skip_existing.peek());
    assert!(h.text().contains("3 links"));

    let preview = h
        .attr(h.query("#cli-preview-text"), "title")
        .unwrap_or_default();
    assert!(preview.contains("--zip=extract"));
    assert!(preview.contains("--quiet"));
    assert!(preview.contains("CODEC"));
    assert!(preview.contains("CODEA"));
    assert!(preview.contains("CODEB"));

    // Switch back to Direct files via UI segmented button and verify --concurrency appears in CLI preview.
    let direct_btn = h.query("#mode-direct");
    h.click(direct_btn);
    let preview2 = h
        .attr(h.query("#cli-preview-text"), "title")
        .unwrap_or_default();
    assert!(preview2.contains("--concurrency 16"));
    assert!(preview2.contains("--skip-existing"));
    assert!(!preview2.contains("--zip"));
}

#[tokio::test]
async fn inspect_card_upgrades_in_place_on_download() {
    let server = MockServer::start().await;
    mount_transfer(
        &server,
        "ALBUM42",
        &[("a.jpg", b"1234"), ("b.jpg", b"5678")],
    )
    .await;

    let out = tempfile::tempdir().unwrap();
    let mut h = Harness::new(
        server.uri(),
        StartupArgs {
            out: Some(PathBuf::from(out.path())),
            ..Default::default()
        },
    );

    h.set_input(
        "#links-input",
        "https://www.rakuten-drive.com/transfer/download/ALBUM42",
    );
    h.click_button("Inspect");
    h.wait_text("Inspected").await;
    assert_eq!(h.query_all(".job-card").len(), 1);

    // Downloading the same link replaces the Inspected card rather than leaving a duplicate.
    h.click_button("Download");
    h.wait_text("Done").await;
    assert_eq!(h.query_all(".job-card").len(), 1);
    assert!(!h.text().contains("Inspected"));
    assert!(out.path().join("ALBUM42/a.jpg").exists());
}

#[tokio::test]
async fn direct_download_and_per_link_error_isolation() {
    let server = MockServer::start().await;
    mount_transfer(
        &server,
        "GOOD123",
        &[("photo1.jpg", b"hello"), ("nested/photo2.jpg", b"world!")],
    )
    .await;

    // Second link in the batch is expired (exit 4).
    Mock::given(method("POST"))
        .and(path("/transfer/v1/key/relay/query/OLD999"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "key": "OLD999",
            "transfer_id": "tid-old",
            "server": server.uri(),
            "file_count": 1,
            "file_size": 10,
            "expires_at": 1,
            "has_password": false
        })))
        .mount(&server)
        .await;

    // Third link is password-protected (exit 5).
    Mock::given(method("POST"))
        .and(path("/transfer/v1/key/relay/query/LOCKED777"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "key": "LOCKED777",
            "transfer_id": "tid-lock",
            "server": server.uri(),
            "file_count": 1,
            "file_size": 10,
            "expires_at": FUTURE,
            "has_password": true
        })))
        .mount(&server)
        .await;

    let out = tempfile::tempdir().unwrap();
    let mut h = Harness::new(server.uri(), StartupArgs::default());

    h.set_input(
        "#links-input",
        "https://www.rakuten-drive.com/dl/GOOD123\nOLD999\nLOCKED777",
    );
    h.set_input("#out-input", &out.path().display().to_string());

    h.click_button("Download 3 links");

    h.wait_text("Batch exit 5").await;
    let dom = h.text();
    assert!(dom.contains("Album GOOD123"));
    assert!(dom.contains("Done"));
    assert!(dom.contains("Expired (exit 4)"));
    assert!(dom.contains("Password-protected (exit 5)"));

    // Verify GOOD123 wrote its files preserving folder structure despite the two failing links.
    assert_eq!(
        std::fs::read(out.path().join("GOOD123/photo1.jpg")).unwrap(),
        b"hello"
    );
    assert_eq!(
        std::fs::read(out.path().join("GOOD123/nested/photo2.jpg")).unwrap(),
        b"world!"
    );
}

#[tokio::test]
async fn verified_zip_extract_and_raw_zip_modes() {
    let server = MockServer::start().await;
    // Duplicate whitespace-variant entry inside Rakuten's zip ("dup .txt" and "dup.txt").
    mount_transfer(
        &server,
        "ZIPCODE1",
        &[("dup .txt", b"samebytes"), ("dup.txt", b"samebytes")],
    )
    .await;

    let out = tempfile::tempdir().unwrap();
    let mut h = Harness::new(
        server.uri(),
        StartupArgs {
            out: Some(PathBuf::from(out.path())),
            ..Default::default()
        },
    );

    // 1. Verified ZIP (--zip=extract)
    h.set_input("#links-input", "ZIPCODE1");
    let extract_btn = h.query("#mode-zip-extract");
    h.click(extract_btn);
    h.click_button("Download");

    h.wait_text("1 extracted · 1 deduped").await;
    assert_eq!(
        std::fs::read(out.path().join("ZIPCODE1/dup.txt")).unwrap(),
        b"samebytes"
    );
    assert!(!out.path().join("ZIPCODE1/dup .txt").exists());
    // Unzip-as-we-go: no temp archive was ever written next to the output.
    assert!(!out.path().join("ZIPCODE1.zip").exists());

    // 2. Raw ZIP (--zip)
    let raw_btn = h.query("#mode-zip-raw");
    h.click(raw_btn);
    h.click_button("Download");

    h.wait_text("Batch OK (exit 0)").await;
    let raw_zip_path = out.path().join("ZIPCODE1.zip");
    assert!(raw_zip_path.exists());
}

#[tokio::test]
async fn verified_zip_count_mismatch_warns_but_stays_done() {
    let server = MockServer::start().await;
    let code = "ZIPMISS";
    let zip = make_zip(&[("a.jpg", b"hello"), ("b.jpg", b"world!")]);
    // relay claims 3 files; the archive holds 2 -> completeness warning, not failure.
    Mock::given(method("POST"))
        .and(path(format!("/transfer/v1/key/relay/query/{code}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "key": code, "transfer_id": "tid", "server": server.uri(),
            "file_count": 3, "file_size": 11, "expires_at": FUTURE,
            "has_password": false, "summary": "Album"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/transfer/v1/key/search/{code}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/link/{code}/download/web")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "url": format!("{}/zip/{code}", server.uri())
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/zip/{code}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(zip))
        .mount(&server)
        .await;

    let out = tempfile::tempdir().unwrap();
    let mut h = Harness::new(
        server.uri(),
        StartupArgs {
            out: Some(PathBuf::from(out.path())),
            ..Default::default()
        },
    );
    h.set_input("#links-input", code);
    let extract_btn = h.query("#mode-zip-extract");
    h.click(extract_btn);
    h.click_button("Download");

    // Warning banner appears, but the batch still succeeds (warn, not fail).
    h.wait_text("Expected 3 files").await;
    assert!(!h.query_all(".job-warn").is_empty());
    h.wait_text("Batch OK (exit 0)").await;
    assert_eq!(
        std::fs::read(out.path().join(format!("{code}/a.jpg"))).unwrap(),
        b"hello"
    );
}

#[tokio::test]
async fn out_dir_reset_reverts_to_default_and_clears_pref() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri(), StartupArgs::default());

    let default_out = h.app().default_out_dir.clone();
    assert!(!*h.app().out_dir_user_set.peek());

    h.app().set_out_dir("/tmp/custom-rakuten-out".into());
    h.pump();
    assert_eq!(h.app().out_dir.peek().as_str(), "/tmp/custom-rakuten-out");
    assert!(*h.app().out_dir_user_set.peek());
    assert_eq!(
        prefs::load().out_dir.as_deref(),
        Some("/tmp/custom-rakuten-out")
    );

    h.click_button("Reset");
    assert_eq!(h.app().out_dir.peek().as_str(), default_out);
    assert!(!*h.app().out_dir_user_set.peek());
    assert_eq!(prefs::load().out_dir, None);
}

#[tokio::test]
async fn failed_job_can_be_retried_and_records_history() {
    let server = MockServer::start().await;
    let code = "RETRYCODE99";
    Mock::given(method("POST"))
        .and(path(format!("/transfer/v1/key/relay/query/{code}")))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"error": "invalid_key"})))
        .mount(&server)
        .await;

    let mut h = Harness::new(server.uri(), StartupArgs::default());
    h.set_input("#links-input", code);
    h.click_button("Download");

    h.wait_text("Invalid link (exit 3)").await;
    // Recorded in persisted history and exposed as a collapsible History section.
    assert_eq!(h.app().history.peek().len(), 1);
    assert_eq!(history::load().len(), 1);
    assert!(h.text().contains("History (1)"));

    // Retry button is present on the failed card and re-runs the job.
    h.click_button("Retry");
    h.wait_text("History (2)").await;
    assert_eq!(h.app().history.peek().len(), 2);

    // Expanding History reveals per-entry Remove; removing an entry updates state and disk.
    h.app().history_open.set(true);
    h.pump();
    let _remove_btn = h.find_button("Remove");
    let first_id = h.app().history.peek()[0].id;
    h.app().remove_history_entry(first_id);
    h.pump();
    assert_eq!(h.app().history.peek().len(), 1);
    assert_eq!(history::load().len(), 1);
    assert!(h.text().contains("History (1)"));
}

#[tokio::test]
async fn inspect_selective_download_filters_and_downloads_subset_only() {
    let server = MockServer::start().await;
    let code = "SELCODE1";
    mount_transfer(
        &server,
        code,
        &[
            ("photos/a.jpg", b"aaa" as &[u8]),
            ("photos/b.jpg", b"bbbb"),
            ("docs/readme.txt", b"hello"),
        ],
    )
    .await;

    let out = tempfile::tempdir().unwrap();
    let mut h = Harness::new(
        server.uri(),
        StartupArgs {
            out: Some(PathBuf::from(out.path())),
            ..Default::default()
        },
    );
    h.set_input("#links-input", code);
    h.click_button("Inspect");
    h.wait_text("Inspected").await;

    let job_id = h.app().jobs.peek()[0].id;
    assert_eq!(h.app().jobs.peek()[0].inspected_selection.len(), 3);

    // Filter to ".jpg" and deselect matching files -> only docs/readme.txt remains selected.
    h.app().set_inspected_filter(job_id, ".jpg".into());
    h.app().select_inspected_matching(job_id, false);
    h.pump();
    assert_eq!(h.app().jobs.peek()[0].inspected_selection.len(), 1);
    assert!(h.text().contains("Download 1/3 (5 B)"));

    // Switching to ZIP mode disables partial selection and shows the inline hint.
    h.app().set_mode(DownloadMode::ZipExtract);
    h.pump();
    assert!(h
        .text()
        .contains("Switch to Files (Fast) to pick individual files"));

    // Switch back to Files (Fast) and download only the 1 selected file.
    h.app().set_mode(DownloadMode::Direct);
    h.pump();
    h.app().download_inspected_job(job_id);
    h.wait_text("Batch OK (exit 0)").await;

    assert!(out.path().join(format!("{code}/docs/readme.txt")).exists());
    assert!(!out.path().join(format!("{code}/photos/a.jpg")).exists());
    assert!(!out.path().join(format!("{code}/photos/b.jpg")).exists());
}

#[tokio::test]
async fn desktop_notifications_respect_focus_notify_and_quiet() {
    let server = MockServer::start().await;
    let code = "NOTIF1";
    mount_transfer(&server, code, &[("a.txt", b"ok" as &[u8])]).await;

    let out = tempfile::tempdir().unwrap();
    let mut h = Harness::new(
        server.uri(),
        StartupArgs {
            out: Some(PathBuf::from(out.path())),
            ..Default::default()
        },
    );
    let _ = crate::platform::take_captured_notifications();

    // 1. Focused window -> suppressed.
    h.app().set_window_focused(true);
    h.set_input("#links-input", code);
    h.click_button("Download");
    h.wait_text("Batch OK (exit 0)").await;
    assert!(crate::platform::take_captured_notifications().is_empty());

    // 2. Unfocused window + notify on + quiet off -> fires once.
    h.app().set_window_focused(false);
    h.click_button("Download");
    h.wait_text("History (2)").await;
    let notifs = crate::platform::take_captured_notifications();
    assert_eq!(notifs.len(), 1);
    assert!(notifs[0].0.contains("raku-rs"));

    // 3. Unfocused window + quiet on -> suppressed.
    h.app().set_quiet(true);
    h.click_button("Download");
    h.wait_text("History (3)").await;
    assert!(crate::platform::take_captured_notifications().is_empty());
}

#[tokio::test]
async fn settings_drawer_opens_edits_prefs_and_closes() {
    let server = MockServer::start().await;
    let mut h = Harness::new(server.uri(), StartupArgs::default());

    assert!(h.query_all("#settings-drawer").is_empty());
    assert!(h.text().contains(&format!("v{}", rakuten_drive::VERSION)));
    assert!(h.text().contains("8 parallel · 2 transfers"));

    // Open drawer via topbar Settings button.
    h.click_button("Settings");
    assert!(!h.query_all("#settings-drawer").is_empty());
    let drawer_text = h.text();
    assert!(drawer_text.contains("About & Disclaimer"));
    assert!(drawer_text.contains("solely responsible"));

    // Adjust Max Transfers and Quiet inside the drawer.
    let mt_inc = h.query("#max-transfers-inc");
    h.click(mt_inc);
    assert_eq!(*h.app().max_concurrent_transfers.peek(), 3);

    let quiet = h.query("#quiet-toggle");
    h.click(quiet);
    assert!(*h.app().quiet.peek());
    assert!(h.text().contains("8 parallel · 3 transfers · Quiet"));

    // Resume (--skip-existing) toggles independently and shows in the summary pill.
    let resume = h.query("#skip-existing-toggle");
    h.click(resume);
    assert!(*h.app().skip_existing.peek());
    assert!(h.text().contains("Quiet · Resume"));
    let preview = h
        .attr(h.query("#cli-preview-text"), "title")
        .unwrap_or_default();
    assert!(preview.contains("--skip-existing"), "{preview}");

    // Close drawer via Close button.
    h.click_button("Close");
    assert!(h.query_all("#settings-drawer").is_empty());
}

#[test]
fn startup_args_version_and_help_include_disclaimer() {
    use clap::CommandFactory;
    let cmd = StartupArgs::command();
    let ver = cmd.render_version();
    assert!(ver.contains(rakuten_drive::VERSION));
    assert!(ver.contains("Unofficial client"));
    assert!(ver.contains("solely responsible"));

    let mut cmd_help = StartupArgs::command();
    let help = cmd_help.render_help().to_string();
    assert!(help.contains("solely responsible"));
}
