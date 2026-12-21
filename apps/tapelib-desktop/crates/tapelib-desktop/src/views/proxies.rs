//! Proxies & Edit view: choose local editing folder, generate tagged `__vl-` proxies locally
//! via GStreamer (optionally uploading them to s0), inspect local proxies, submit `.otio`/`.xml`/`.edl`
//! timelines, and download finished renders from `g0`.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use tapelib_workbench::proxy::RECIPE_CATALOG;

use crate::app::TapelibApp;
use crate::selectable_text::selectable_text;
use crate::theme::{
    ACCENT_INK, BG_ELEVATED, BORDER_SUBTLE, INK_PRIMARY, INK_SECONDARY, INK_TERTIARY, c,
    chip_button, fmt_bytes, muted_pill, panel, primary_button, secondary_button, section_label,
    view_header,
};

pub fn render(app: &TapelibApp, cx: &mut Context<TapelibApp>) -> AnyElement {
    let busy = app.active_job.is_some();
    let cfg = app.current_cfg();

    let header = div()
        .flex()
        .items_end()
        .justify_between()
        .child(view_header(
            "Proxies & Edit",
            "Generate offline-ready __vl- proxies locally, inspect your edit folder, and send timelines back to render on g0.",
        ))
        .child(
            div()
                .flex()
                .gap(px(8.0))
                .child(
                    secondary_button("prox-open-dir", "Open Folder", false)
                        .on_click(cx.listener(|this, _, _, cx| this.open_proxy_dir(cx))),
                )
                .child(
                    primary_button("prox-gen-files", "Generate Local Proxies…", busy).on_click(
                        cx.listener(|this, _, _, cx| this.pick_and_generate_local_proxies(cx)),
                    ),
                ),
        );

    // Local editing folder & recipe settings
    let mut recipe_chips = div().flex().flex_wrap().gap(px(6.0));
    for (idx, r) in RECIPE_CATALOG.iter().enumerate() {
        let name = r.name.to_owned();
        let active = app.proxy_recipe == r.name;
        recipe_chips =
            recipe_chips.child(chip_button(("prox-recipe", idx), r.label, active).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.set_recipe(name.clone(), cx);
                }),
            ));
    }

    let recipe_detail = RECIPE_CATALOG
        .iter()
        .find(|r| r.name == app.proxy_recipe)
        .map_or("", |r| r.detail);

    let config_card = panel()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(section_label("Local Proxy Folder"))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(INK_PRIMARY))
                                .child(selectable_text(
                                    "proxy-dir-path",
                                    cfg.proxy_dir.display().to_string(),
                                )),
                        ),
                )
                .child(
                    secondary_button("prox-change-dir", "Choose Folder…", busy)
                        .on_click(cx.listener(|this, _, _, cx| this.pick_proxy_dir(cx))),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(section_label("Local Encoding Recipe"))
                .child(recipe_chips)
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child(recipe_detail),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    chip_button(
                        "prox-upload-toggle",
                        if app.upload_local_proxies {
                            "[x] Also upload locally-generated proxies to s0"
                        } else {
                            "[ ] Keep locally-generated proxies on this machine only"
                        },
                        app.upload_local_proxies,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_upload_local_proxies(cx))),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(c(INK_TERTIARY))
                        .child("Tip: drop video files on this tab to generate proxies immediately"),
                ),
        );

    // Local proxies inventory
    let mut local_list = panel().flex().flex_col().gap(px(8.0)).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(section_label(format!(
                "Proxies Ready for Editing ({})",
                app.local_proxies.len()
            )))
            .child(
                secondary_button("prox-refresh-local", "Rescan Folder", false)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_local_proxies(cx))),
            ),
    );

    if app.local_proxies.is_empty() {
        local_list = local_list.child(
            div()
                .text_size(px(12.0))
                .text_color(c(INK_TERTIARY))
                .child("No __vl- proxies in this folder yet. Check out a shoot from Library or generate proxies from local files."),
        );
    } else {
        for (pidx, p) in app.local_proxies.iter().enumerate() {
            local_list = local_list.child(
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
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(INK_PRIMARY))
                                    .child(selectable_text(
                                        format!("local-prox-name-{pidx}"),
                                        p.file_name.clone(),
                                    )),
                            )
                            .child(div().text_size(px(11.0)).text_color(c(INK_TERTIARY)).child(
                                selectable_text(
                                    format!("local-prox-orig-{pidx}"),
                                    format!("Original: {}", p.original),
                                ),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(muted_pill(p.recipe.clone()))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(c(INK_SECONDARY))
                                    .child(fmt_bytes(p.bytes)),
                            ),
                    ),
            );
        }
    }

    // Send timeline & renders section
    let mut edit_card = panel()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(section_label("Send Edit Back for Full-Quality Render"))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(c(INK_SECONDARY))
                                .child("Export .otio, FCP7 .xml, or CMX .edl from Premiere, DaVinci Resolve, or Filmcraft."),
                        ),
                )
                .child(
                    secondary_button("send-project", "Send Timeline (.otio / .xml / .edl)…", busy)
                        .on_click(cx.listener(|this, _, _, cx| this.pick_and_send_project(cx))),
                ),
        );

    if let Some(snap) = &app.snapshot {
        if snap.projects.is_empty() {
            edit_card = edit_card.child(
                div()
                    .text_size(px(12.0))
                    .text_color(c(INK_TERTIARY))
                    .child("No timelines submitted yet."),
            );
        } else {
            for (idx, proj) in snap.projects.iter().enumerate() {
                let waiting = snap.waiting_renders.contains(&proj.project);
                let pid = proj.project;
                let pname = proj.name.clone();
                edit_card = edit_card.child(
                    div()
                        .p(px(10.0))
                        .rounded(px(7.0))
                        .bg(c(BG_ELEVATED))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c(INK_PRIMARY))
                                        .child(proj.name.clone()),
                                )
                                .child(muted_pill(proj.format.clone()))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(c(INK_SECONDARY))
                                        .child(format!("{} originals", proj.assets.len())),
                                ),
                        )
                        .child(if waiting {
                            div()
                                .text_size(px(12.0))
                                .text_color(c(ACCENT_INK))
                                .child("Waiting for render node (g0)…")
                                .into_any_element()
                        } else {
                            secondary_button(("dl-render", idx), "Download Render…", busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.download_render(pid, pname.clone(), cx);
                                }))
                                .into_any_element()
                        }),
                );
            }
        }
    }

    div()
        .id("proxies-scroll")
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(20.0))
        .child(header)
        .child(config_card)
        .child(local_list)
        .child(edit_card)
        .into_any_element()
}
