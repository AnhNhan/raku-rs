//! Shared Dioxus Native UI primitives: inline stroke icons, brand mark, buttons,
//! signal-focused inputs, custom checkbox, progress bar, empty state, and toast stack.

use dioxus_native::prelude::*;

use crate::state::{App, ToastKind};

#[component]
pub fn Icon(name: &'static str, #[props(default = 16)] size: u32) -> Element {
    let paths: &[&str] = match name {
        "download" => &[
            "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4",
            "M7 10l5 5 5-5",
            "M12 15V3",
        ],
        "folder" => &["M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"],
        "open-folder" => &[
            "M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v1H3z",
            "M3 10h18l-2 8a2 2 0 0 1-2 1.5H5.5A2 2 0 0 1 3.5 18z",
        ],
        "file" => &[
            "M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z",
            "M14 2v6h6",
        ],
        "archive" => &["M21 8v13H3V8", "M1 3h22v5H1z", "M10 12h4"],
        "link" => &[
            "M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71",
            "M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71",
        ],
        "copy" => &[
            "M9 9h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H9a2 2 0 0 1-2-2V11a2 2 0 0 1 2-2z",
            "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1",
        ],
        "paste" => &[
            "M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2",
            "M9 2h6v4H9z",
        ],
        "check" => &["M20 6L9 17l-5-5"],
        "x" => &["M18 6L6 18", "M6 6l12 12"],
        "alert" => &[
            "M10.29 3.86L1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z",
            "M12 9v4",
            "M12 17h.01",
        ],
        "eye" => &[
            "M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z",
            "M12 9a3 3 0 1 0 0 6 3 3 0 0 0 0-6z",
        ],
        "chevron-down" => &["M6 9l6 6 6-6"],
        "chevron-right" => &["M9 18l6-6-6-6"],
        "terminal" => &["M4 17l6-6-6-6", "M12 19h8"],
        "trash" => &[
            "M3 6h18",
            "M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6",
            "M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2",
            "M10 11v6",
            "M14 11v6",
        ],
        "retry" => &["M1 4v6h6", "M3.51 15a9 9 0 1 0 2.13-9.36L1 10"],
        "bell" => &[
            "M18 8A6 6 0 0 0 6 8c0 7-3 9-3 9h18s-3-2-3-9",
            "M13.73 21a2 2 0 0 1-3.46 0",
        ],
        "bell-off" => &[
            "M13.73 21a2 2 0 0 1-3.46 0",
            "M18.63 13A17.89 17.89 0 0 1 18 8",
            "M6.26 6.26A5.86 5.86 0 0 0 6 8c0 7-3 9-3 9h14",
            "M18 8a6 6 0 0 0-9.33-5",
            "M1 1l22 22",
        ],
        "settings" => &[
            "M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6z",
            "M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z",
        ],
        _ => &["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z"],
    };
    rsx! {
        svg {
            width: "{size}",
            height: "{size}",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "1.85",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            for d in paths.iter() {
                path { d: "{d}" }
            }
        }
    }
}

/// Inline brand mark matching `assets/rakuten-ui.svg`.
#[component]
pub fn BrandMark(#[props(default = 32)] size: u32) -> Element {
    rsx! {
        svg { width: "{size}", height: "{size}", view_box: "0 0 128 128", fill: "none",
            defs {
                linearGradient {
                    id: "rakuten-plate",
                    x1: "12%",
                    y1: "6%",
                    x2: "88%",
                    y2: "94%",
                    stop { offset: "0%", stop_color: "#e5383b" }
                    stop { offset: "52%", stop_color: "#bf0000" }
                    stop { offset: "100%", stop_color: "#850000" }
                }
                linearGradient {
                    id: "rakuten-tray",
                    x1: "0%",
                    y1: "0%",
                    x2: "100%",
                    y2: "100%",
                    stop { offset: "0%", stop_color: "#ffffff" }
                    stop { offset: "100%", stop_color: "#ffe5e5" }
                }
            }
            path {
                d: "M 64 8 C 22 8 8 22 8 64 C 8 106 22 120 64 120 C 106 120 120 106 120 64 C 120 22 106 8 64 8 Z",
                fill: "url(#rakuten-plate)",
            }
            path {
                d: "M 32 76 L 32 90 C 32 95.5 36.5 100 42 100 L 86 100 C 91.5 100 96 95.5 96 90 L 96 76",
                stroke: "url(#rakuten-tray)",
                stroke_width: "10",
                stroke_linecap: "round",
                stroke_linejoin: "round",
            }
            path {
                d: "M 64 28 L 64 74 M 45 56 L 64 76 L 83 56",
                stroke: "#ffffff",
                stroke_width: "11",
                stroke_linecap: "round",
                stroke_linejoin: "round",
            }
        }
    }
}

#[component]
pub fn Spinner(#[props(default = 15)] size: u32) -> Element {
    rsx! {
        span { class: "spinner",
            svg { width: "{size}", height: "{size}", view_box: "0 0 24 24", fill: "none",
                circle { cx: "12", cy: "12", r: "9", stroke: "currentColor", stroke_width: "2.5", opacity: "0.2" }
                path { d: "M21 12a9 9 0 0 0-9-9", stroke: "currentColor", stroke_width: "2.5", stroke_linecap: "round" }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BtnKind {
    Primary,
    Normal,
    Danger,
    Ghost,
}

#[component]
pub fn Btn(
    #[props(default = BtnKind::Normal)] kind: BtnKind,
    #[props(default)] icon: Option<&'static str>,
    #[props(default)] small: bool,
    #[props(default)] disabled: bool,
    #[props(default)] busy: bool,
    onclick: Callback<MouseEvent>,
    children: Element,
) -> Element {
    let kind_class = match kind {
        BtnKind::Primary => "btn-primary",
        BtnKind::Normal => "",
        BtnKind::Danger => "btn-danger",
        BtnKind::Ghost => "btn-ghost",
    };
    let disabled = disabled || busy;
    let icon_size = if small { 13 } else { 15 };
    rsx! {
        button {
            class: "btn {kind_class}",
            class: if small { "btn-sm" },
            disabled,
            onclick: move |evt| onclick.call(evt),
            if busy {
                Spinner { size: icon_size }
            } else if let Some(ic) = icon {
                Icon { name: ic, size: icon_size }
            }
            {children}
        }
    }
}

/// Custom checkbox avoiding Blitz's unstyled native white `<input type="checkbox">` box.
#[component]
pub fn CheckBox(
    checked: bool,
    #[props(default)] disabled: bool,
    ontoggle: Callback<bool>,
) -> Element {
    rsx! {
        button {
            class: "checkbox",
            class: if checked { "on" },
            class: if disabled { "disabled" },
            r#type: "button",
            disabled,
            onclick: move |evt| {
                evt.stop_propagation();
                if !disabled {
                    ontoggle.call(!checked);
                }
            },
            if checked {
                Icon { name: "check", size: 11 }
            }
        }
    }
}

#[component]
pub fn Bar(
    frac: f64,
    #[props(default)] state: &'static str,
    #[props(default)] thin: bool,
) -> Element {
    let pct = (frac * 100.0).clamp(0.0, 100.0);
    rsx! {
        div { class: "progress", class: if thin { "thin" },
            div { class: "progress-fill {state}", style: "width: {pct:.2}%" }
        }
    }
}

#[component]
pub fn Empty(icon: &'static str, title: &'static str, sub: &'static str) -> Element {
    rsx! {
        div { class: "empty",
            div { class: "empty-icon", Icon { name: icon, size: 24 } }
            div { class: "empty-title", "{title}" }
            div { class: "empty-sub", "{sub}" }
        }
    }
}

#[component]
pub fn Toasts() -> Element {
    let app = use_context::<App>();
    let list = app.toasts.read().clone();
    if list.is_empty() {
        return rsx! {};
    }
    rsx! {
        div { class: "toasts",
            for t in list {
                {
                    let kind_cls = match t.kind {
                        ToastKind::Ok => "ok",
                        ToastKind::Error => "err",
                        ToastKind::Info => "",
                    };
                    let icon_name = match t.kind {
                        ToastKind::Ok => "check",
                        ToastKind::Error => "alert",
                        ToastKind::Info => "link",
                    };
                    let id = t.id;
                    let mut app_dismiss = app.clone();
                    rsx! {
                        div { class: "toast {kind_cls}", key: "{id}",
                            Icon { name: icon_name, size: 15 }
                            div { class: "toast-body",
                                div { class: "toast-title", "{t.title}" }
                                if let Some(detail) = &t.detail {
                                    div { class: "toast-detail", "{detail}" }
                                }
                            }
                            button {
                                class: "btn btn-ghost btn-sm",
                                onclick: move |_| app_dismiss.dismiss_toast(id),
                                Icon { name: "x", size: 13 }
                            }
                        }
                    }
                }
            }
        }
    }
}
