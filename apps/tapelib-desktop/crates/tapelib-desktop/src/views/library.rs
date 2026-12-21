//! Library view: browse shoots, inspect clips with real thumbnails, check out server proxies,
//! or generate local proxies on demand.

use std::collections::HashMap;

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, StyledImage as _, div, img,
    px,
};
use tapelib_core::id::ContentId;
use tapelib_organize::Clip;

use crate::app::{NavTab, TapelibApp};
use crate::selectable_text::selectable_text;
use crate::theme::{
    ACCENT_FILL, BG_ELEVATED, BG_HOVER, BG_PANEL, BORDER_ACCENT, BORDER_SUBTLE, INK_PRIMARY,
    INK_SECONDARY, INK_TERTIARY, WHITE, c, file_name, fmt_bytes, fmt_duration, muted_pill, panel,
    primary_button, secondary_button, section_label, view_header,
};

pub fn render(app: &TapelibApp, cx: &mut Context<TapelibApp>) -> AnyElement {
    let header = div()
        .flex()
        .items_end()
        .justify_between()
        .child(view_header(
            "Library",
            "Browse archived shoots and clips, check out proxies from s0, or generate proxies locally.",
        ))
        .child(
            div()
                .flex()
                .gap(px(8.0))
                .child(
                    secondary_button("lib-open-proxies", "Open Proxy Folder", false)
                        .on_click(cx.listener(|this, _, _, cx| this.open_proxy_dir(cx))),
                )
                .child(
                    primary_button("lib-go-upload", "Upload Footage", false).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.tab = NavTab::Upload;
                            cx.notify();
                        }),
                    ),
                ),
        );

    let Some(snap) = &app.snapshot else {
        let msg = app
            .connection_error
            .as_deref()
            .unwrap_or("Loading library from tapelib server…");
        return div()
            .flex()
            .flex_col()
            .size_full()
            .gap(px(20.0))
            .child(header)
            .child(
                panel().child(
                    div()
                        .text_size(px(14.0))
                        .text_color(c(INK_SECONDARY))
                        .child(msg.to_owned()),
                ),
            )
            .into_any_element();
    };

    if snap.shoots.is_empty() {
        let sealed_ingests = snap.ingests.iter().filter(|i| i.state == "sealed").count();
        let (title, detail) = if sealed_ingests > 0 {
            (
                format!("{sealed_ingests} sealed ingest(s), but 0 recognized media clips"),
                "The uploaded file(s) are safely archived, but the server's organizer did not classify their file extension as media (for example, .ts requires updating tapelib-server on s0).".to_owned(),
            )
        } else {
            (
                "No shoots in the archive yet".to_owned(),
                "Upload local files or insert an SD card to run your first verified ingest."
                    .to_owned(),
            )
        };
        return div()
            .flex()
            .flex_col()
            .size_full()
            .gap(px(20.0))
            .child(header)
            .child(
                panel()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(INK_PRIMARY))
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(c(INK_SECONDARY))
                            .child(detail),
                    ),
            )
            .into_any_element();
    }

    let clips_by_id: HashMap<ContentId, &Clip> = snap.clips.iter().map(|c| (c.id, c)).collect();
    let active_shoot = snap
        .shoots
        .iter()
        .find(|s| Some(s.id) == app.selected_shoot)
        .or_else(|| snap.shoots.first());

    // Left column: shoot selector list
    let mut shoots_col = div()
        .w(px(240.0))
        .h_full()
        .bg(c(BG_PANEL))
        .border_1()
        .border_color(c(BORDER_SUBTLE))
        .rounded(px(10.0))
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .overflow_hidden()
        .child(section_label(format!("Shoots ({})", snap.shoots.len())));

    let mut shoots_list = div()
        .id("shoots-scroll")
        .flex_1()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(4.0));
    for (idx, sh) in snap.shoots.iter().enumerate() {
        let is_active = active_shoot.is_some_and(|a| a.id == sh.id);
        let sh_id = sh.id;
        let title = sh
            .name
            .clone()
            .or_else(|| sh.suggested_name.clone())
            .unwrap_or_else(|| sh.start.strftime("%Y-%m-%d").to_string());
        let subtitle = format!("{} clip(s)", sh.clips.len());
        let mut item = div()
            .id(("shoot", idx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected_shoot = Some(sh_id);
                this.selected_clip = None;
                cx.notify();
            }))
            .p(px(10.0))
            .rounded(px(7.0))
            .cursor_pointer()
            .flex()
            .flex_col()
            .gap(px(2.0));
        item = if is_active {
            item.bg(c(ACCENT_FILL)).text_color(c(WHITE))
        } else {
            item.bg(c(BG_ELEVATED))
                .hover(|s| s.bg(c(BG_HOVER)))
                .text_color(c(INK_PRIMARY))
        };
        item = item
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(if is_active {
                        c(0xdbe9f7)
                    } else {
                        c(INK_TERTIARY)
                    })
                    .child(subtitle),
            );
        shoots_list = shoots_list.child(item);
    }
    shoots_col = shoots_col.child(shoots_list);

    // Center column: clips grid for active shoot
    let mut center = div()
        .flex_1()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .overflow_hidden();

    if let Some(sh) = active_shoot {
        let shoot_clips_ids = sh.clips.clone();
        let shoot_title = sh
            .name
            .clone()
            .or_else(|| sh.suggested_name.clone())
            .unwrap_or_else(|| sh.start.strftime("%B %d, %Y").to_string());
        let busy = app.active_job.is_some();

        center = center.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(16.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(INK_PRIMARY))
                                .child(shoot_title),
                        )
                        .child(muted_pill(format!("{} clips", sh.clips.len()))),
                )
                .child(
                    secondary_button("checkout-shoot", "Check Out Shoot Proxies", busy).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.checkout_contents(shoot_clips_ids.clone(), cx);
                        }),
                    ),
                ),
        );

        let mut grid = div()
            .id("clips-grid")
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_wrap()
            .content_start()
            .gap(px(12.0));

        for (idx, cid) in sh.clips.iter().enumerate() {
            let Some(clip) = clips_by_id.get(cid) else {
                continue;
            };
            let is_sel = app.selected_clip == Some(*cid);
            let has_local = app.local_proxies.iter().any(|p| p.content == Some(*cid));
            let cid_copy = *cid;

            let thumb_area = if let Some(Some(render_img)) = app.thumbs.get(cid) {
                div()
                    .w_full()
                    .h(px(116.0))
                    .rounded(px(6.0))
                    .overflow_hidden()
                    .bg(c(0x10100f))
                    .child(
                        img(render_img.clone())
                            .w_full()
                            .h_full()
                            .object_fit(ObjectFit::Cover),
                    )
            } else {
                div()
                    .w_full()
                    .h(px(116.0))
                    .rounded(px(6.0))
                    .bg(c(0x131312))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(c(INK_TERTIARY))
                    .child("No thumbnail yet")
            };

            let card = div()
                .id(("clip", idx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected_clip = Some(cid_copy);
                    cx.notify();
                }))
                .w(px(214.0))
                .p(px(10.0))
                .rounded(px(9.0))
                .bg(c(BG_PANEL))
                .border_1()
                .border_color(if is_sel {
                    c(BORDER_ACCENT)
                } else {
                    c(BORDER_SUBTLE)
                })
                .hover(|s| s.bg(c(BG_ELEVATED)))
                .cursor_pointer()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(thumb_area)
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(INK_PRIMARY))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(file_name(&clip.primary).to_owned()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.0))
                        .text_color(c(INK_SECONDARY))
                        .child(fmt_duration(clip.duration_s))
                        .child(if has_local {
                            muted_pill("Local proxy")
                        } else {
                            div().child(fmt_bytes(cid.size))
                        }),
                );

            grid = grid.child(card);
        }
        center = center.child(grid);
    }

    // Right inspector for selected clip
    let inspector = app.selected_clip.and_then(|cid| {
        let clip = clips_by_id.get(&cid)?;
        let busy = app.active_job.is_some();
        let orig = clip.primary.clone();
        let local_entry = app.local_proxies.iter().find(|p| p.content == Some(cid));
        let recipe = app.proxy_recipe.clone();

        let mut p = div()
            .w(px(280.0))
            .h_full()
            .bg(c(BG_PANEL))
            .border_1()
            .border_color(c(BORDER_SUBTLE))
            .rounded(px(10.0))
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(section_label("Clip Inspector"))
            .child(
                div()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(INK_PRIMARY))
                    .child(selectable_text(
                        format!("insp-name-{cid}"),
                        file_name(&clip.primary).to_owned(),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .text_size(px(12.0))
                    .text_color(c(INK_SECONDARY))
                    .child(format!("Size: {}", fmt_bytes(cid.size)))
                    .child(format!("Duration: {}", fmt_duration(clip.duration_s)))
                    .child(format!(
                        "Device: {}",
                        clip.device.as_deref().unwrap_or("Unknown")
                    ))
                    .child(format!("Sidecars: {}", clip.sidecars.len()))
                    .child(selectable_text(
                        format!("insp-tag-{cid}"),
                        format!("Tag: __vl-{}", tapelib_edit::asset_tag(&cid)),
                    ))
                    .child(selectable_text(
                        format!("insp-cid-{cid}"),
                        format!("ID: {cid}"),
                    )),
            );

        if let Some(local) = local_entry {
            p = p.child(
                div()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(c(BG_ELEVATED))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(section_label("Local Proxy Ready"))
                    .child(div().text_size(px(12.0)).text_color(c(INK_PRIMARY)).child(
                        selectable_text(format!("insp-proxy-{cid}"), local.file_name.clone()),
                    ))
                    .child(div().text_size(px(11.0)).text_color(c(INK_TERTIARY)).child(
                        selectable_text(
                            format!("insp-proxy-path-{cid}"),
                            local.path.display().to_string(),
                        ),
                    ))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(c(INK_TERTIARY))
                            .child(format!("{} · {}", local.recipe, fmt_bytes(local.bytes))),
                    ),
            );
        }

        p = p.child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    primary_button("insp-checkout", "Check Out Server Proxy", busy).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.checkout_contents(vec![cid], cx);
                        }),
                    ),
                )
                .child(
                    secondary_button(
                        "insp-gen-local",
                        format!("Generate Local Proxy ({recipe})"),
                        busy,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.generate_local_proxy_for_clip(cid, orig.clone(), cx);
                    })),
                ),
        );

        Some(p)
    });

    div()
        .flex()
        .flex_col()
        .size_full()
        .gap(px(20.0))
        .child(header)
        .child(
            div()
                .flex_1()
                .flex()
                .gap(px(16.0))
                .overflow_hidden()
                .child(shoots_col)
                .child(center)
                .children(inspector),
        )
        .into_any_element()
}
