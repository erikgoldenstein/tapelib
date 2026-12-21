//! Upload & Ingest view: native file/folder picker + drag-and-drop verified ingest with true
//! `O_DIRECT` re-reads and optional simultaneous local proxy generation.

use crate::app::TapelibApp;
use crate::selectable_text::selectable_text;
use crate::theme::{
    ACCENT_INK, BG_ELEVATED, BORDER_DEFAULT, BORDER_SUBTLE, INK_PRIMARY, INK_SECONDARY,
    INK_TERTIARY, c, chip_button, ghost_button, level_badge, panel, primary_button,
    secondary_button, section_label, view_header,
};
use crate::views::proxies::render_proxy_selector;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};

pub fn render(app: &TapelibApp, cx: &mut Context<TapelibApp>) -> AnyElement {
    let busy = app.active_job.is_some();
    let cfg = app.current_cfg();

    let header = view_header(
        "Upload & Ingest",
        "Verified local ingest (BLAKE3 + XXH64 + O_DIRECT re-read) with optional instant local proxy generation.",
    );

    let dropzone = panel()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            div()
                .p(px(20.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(c(BORDER_DEFAULT))
                .bg(c(BG_ELEVATED))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(INK_PRIMARY))
                        .child("Drop files or camera folders anywhere in this window"),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child("Reads local files directly with O_DIRECT verification — already-archived files are deduplicated automatically."),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(
                            secondary_button("pick-files", "Choose Files…", busy)
                                .on_click(cx.listener(|this, _, _, cx| this.pick_upload_files(cx))),
                        )
                        .child(
                            secondary_button("pick-folder", "Choose Folder…", busy)
                                .on_click(cx.listener(|this, _, _, cx| this.pick_upload_folder(cx))),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .w(px(104.0))
                        .flex_shrink_0()
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child("Ingest label"),
                )
                .child(app.upload_label.clone()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .w(px(104.0))
                        .flex_shrink_0()
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child("Project tag(s)"),
                )
                .child(app.upload_tags.clone()),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            chip_button(
                                "toggle-also-proxy",
                                if app.upload_also_proxy {
                                    "[x] Generate local proxies for checked files after sealing"
                                } else {
                                    "[ ] Generate local proxies after sealing (select files below)"
                                },
                                app.upload_also_proxy,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.upload_also_proxy = !this.upload_also_proxy;
                                cx.notify();
                            })),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(c(INK_TERTIARY))
                                .child(format!("Target: {}", cfg.proxy_dir.display())),
                        ),
                )
                .when(app.upload_also_proxy, |this| {
                    this.child(render_proxy_selector("upload", app, cx))
                }),
        );

    let mut staged_section = panel().flex().flex_col().gap(px(10.0)).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(section_label(format!(
                "Queued Paths ({})",
                app.staged_paths.len()
            )))
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .when(!app.staged_paths.is_empty(), |d| {
                        d.child(ghost_button("clear-staged", "Clear").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.staged_paths.clear();
                                this.staged_proxy_paths.clear();
                                cx.notify();
                            },
                        )))
                    })
                    .child(
                        primary_button(
                            "start-upload",
                            "Start Verified Upload",
                            busy || app.staged_paths.is_empty(),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.start_upload(cx))),
                    ),
            ),
    );

    if app.staged_paths.is_empty() {
        staged_section = staged_section.child(
            div()
                .text_size(px(12.0))
                .text_color(c(INK_TERTIARY))
                .child("No files queued yet."),
        );
    } else {
        for (idx, p) in app.staged_paths.iter().enumerate() {
            let p_str = p.display().to_string();
            let p_clone = p.clone();
            let make_proxy = app.staged_proxy_paths.contains(p);
            let kind = if p.is_dir() { "Folder" } else { "File" };
            staged_section = staged_section.child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(c(BG_ELEVATED))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .when(app.upload_also_proxy, |d| {
                                d.child(
                                    chip_button(
                                        ("staged-proxy", idx),
                                        if make_proxy { "[x] proxy" } else { "[ ] proxy" },
                                        make_proxy,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.toggle_staged_proxy_path(&p_clone, cx);
                                        },
                                    )),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(c(ACCENT_INK))
                                    .child(kind),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(c(INK_PRIMARY))
                                    .child(selectable_text(format!("staged-{idx}"), p_str)),
                            ),
                    )
                    .child(
                        ghost_button(("rm-staged", idx), "Remove").on_click(cx.listener(
                            move |this, _, _, cx| {
                                if idx < this.staged_paths.len() {
                                    let removed = this.staged_paths.remove(idx);
                                    this.staged_proxy_paths.remove(&removed);
                                    cx.notify();
                                }
                            },
                        )),
                    ),
            );
        }
    }

    // Recent ingests table
    let mut history = panel()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(section_label("Recent Ingests"));

    if let Some(snap) = &app.snapshot {
        if snap.ingests.is_empty() {
            history = history.child(
                div()
                    .text_size(px(12.0))
                    .text_color(c(INK_TERTIARY))
                    .child("No ingests recorded yet."),
            );
        } else {
            for ing in snap.ingests.iter().take(12) {
                history = history.child(
                    div()
                        .py(px(6.0))
                        .border_b_1()
                        .border_color(c(BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c(INK_PRIMARY))
                                        .child(selectable_text(
                                            format!("ing-id-{}", ing.id),
                                            ing.id.clone(),
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(c(INK_SECONDARY))
                                        .child(
                                            ing.source_kind.clone().unwrap_or_else(|| "—".into()),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(c(INK_SECONDARY))
                                        .child(ing.state.clone()),
                                )
                                .children(ing.level.map(level_badge)),
                        )
                        .child(
                            div().text_size(px(11.0)).text_color(c(INK_TERTIARY)).child(
                                selectable_text(
                                    format!("ing-note-{}", ing.id),
                                    ing.reason
                                        .clone()
                                        .or_else(|| ing.reduced_guarantee.clone())
                                        .unwrap_or_default(),
                                ),
                            ),
                        ),
                );
            }
        }
    }

    div()
        .id("upload-scroll")
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(20.0))
        .child(header)
        .child(dropzone)
        .child(staged_section)
        .child(history)
        .into_any_element()
}
