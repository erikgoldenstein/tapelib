//! SD Cards & Removable Media view: native UDisks2 detection, read-only custody checking
//! ("Safe to format" vs "New / One copy"), verified card ingest, and safe ejection.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};

use crate::app::TapelibApp;
use crate::selectable_text::selectable_text;
use crate::theme::{
    BG_ELEVATED, BORDER_SUBTLE, INK_PRIMARY, INK_SECONDARY, INK_TERTIARY, LEVEL_INGESTED,
    LEVEL_NONE, LEVEL_SAFE, c, chip_button, fmt_bytes, ghost_button, level_badge, muted_pill,
    panel, primary_button, secondary_button, section_label, view_header,
};

pub fn render(app: &TapelibApp, cx: &mut Context<TapelibApp>) -> AnyElement {
    let busy = app.active_job.is_some();

    let header = div()
        .flex()
        .items_end()
        .justify_between()
        .child(view_header(
            "SD Cards & Removable Media",
            "Detects camera cards via UDisks2, mounts strictly read-only, checks every file against s0, and runs verified ingests.",
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    chip_button(
                        "card-also-proxy",
                        if app.card_also_proxy {
                            "[x] Make local proxies on ingest"
                        } else {
                            "[ ] Make local proxies on ingest"
                        },
                        app.card_also_proxy,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.card_also_proxy = !this.card_also_proxy;
                        cx.notify();
                    })),
                )
                .child(
                    secondary_button("rescan-cards", "Rescan Cards", busy)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_cards(cx))),
                ),
        );

    let mut cards_panel = panel()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(section_label(format!(
            "Detected Removable Volumes ({})",
            app.cards.len()
        )));

    if let Some(err) = &app.cards_error {
        cards_panel = cards_panel.child(
            div()
                .text_size(px(12.0))
                .text_color(c(LEVEL_NONE))
                .child(format!("UDisks2 unavailable: {err}")),
        );
    } else if app.cards.is_empty() {
        cards_panel = cards_panel.child(
            div()
                .py(px(16.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(INK_PRIMARY))
                        .child("No SD cards or removable drives detected"),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child("Insert an SD card, CFexpress reader, or USB drive, then click Rescan Cards."),
                ),
        );
    } else {
        for (idx, card) in app.cards.iter().enumerate() {
            let card_check = card.clone();
            let card_ingest = card.clone();
            let card_eject = card.clone();
            let fs_badge = card.fs_type.clone().unwrap_or_else(|| "unknown fs".into());
            let mp_text = if card.mount_points.is_empty() {
                "Unmounted (will mount read-only)".to_owned()
            } else {
                format!("Mounted at {}", card.mount_points.join(", "))
            };
            let cid_line = card
                .sd_cid
                .as_ref()
                .map(|c_id| format!("SD CID: {c_id}"))
                .unwrap_or_default();

            cards_panel = cards_panel.child(
                div()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(c(BG_ELEVATED))
                    .border_1()
                    .border_color(c(BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c(INK_PRIMARY))
                                            .child(card.display_name()),
                                    )
                                    .child(muted_pill(fs_badge))
                                    .child(muted_pill(card.device.clone())),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(c(INK_SECONDARY))
                                    .child(selectable_text(format!("card-mp-{idx}"), mp_text)),
                            )
                            .when(!cid_line.is_empty(), |d| {
                                d.child(
                                    div().text_size(px(11.0)).text_color(c(INK_TERTIARY)).child(
                                        selectable_text(format!("card-cid-{idx}"), cid_line),
                                    ),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                secondary_button(("check-card", idx), "Check Custody", busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.check_card(card_check.clone(), cx);
                                    })),
                            )
                            .child(
                                primary_button(("ingest-card", idx), "Ingest Read-Only", busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ingest_card(card_ingest.clone(), cx);
                                    })),
                            )
                            .child(ghost_button(("eject-card", idx), "Eject").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.eject_card(card_eject.clone(), cx);
                                }),
                            )),
                    ),
            );
        }
    }

    // Custody report section (after clicking Check Custody)
    let report_panel =
        app.card_report.as_ref().map(|rep| {
            let border = if rep.safe_to_format {
                LEVEL_SAFE
            } else if rep.new_files > 0 || rep.unreadable_files > 0 {
                LEVEL_NONE
            } else {
                LEVEL_INGESTED
            };
            let verdict = if rep.safe_to_format {
                "SAFE TO FORMAT — every file on this card has ≥ 2 verified copies."
            } else if rep.new_files > 0 {
                "DO NOT FORMAT — this card contains files not yet archived on s0."
            } else {
                "DO NOT FORMAT YET — files are on s0, but only 1 verified copy exists."
            };

            let mut p = panel()
                .border_color(c(border))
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
                                .items_center()
                                .gap(px(8.0))
                                .child(section_label(format!(
                                    "Custody Audit: {}",
                                    rep.card.display_name()
                                )))
                                .child(level_badge(rep.overall_level)),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(c(INK_SECONDARY))
                                .child(format!(
                                    "{} files · {}",
                                    rep.total_files,
                                    fmt_bytes(rep.total_bytes)
                                )),
                        ),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(INK_PRIMARY))
                        .child(verdict),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(12.0))
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child(format!("New: {}", rep.new_files))
                        .child(format!("One copy: {}", rep.one_copy_files))
                        .child(format!("Safe to format: {}", rep.safe_to_format_files))
                        .child(format!("Errors: {}", rep.unreadable_files)),
                );

            for (fidx, f) in rep.files.iter().take(40).enumerate() {
                p =
                    p.child(
                        div()
                            .py(px(5.0))
                            .border_b_1()
                            .border_color(c(BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .child(div().text_size(px(12.0)).text_color(c(INK_PRIMARY)).child(
                                selectable_text(format!("card-file-{fidx}"), f.path.clone()),
                            ))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(c(INK_TERTIARY))
                                            .child(fmt_bytes(f.size)),
                                    )
                                    .child(level_badge(f.level)),
                            ),
                    );
            }
            p
        });

    div()
        .id("cards-scroll")
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(20.0))
        .child(header)
        .child(cards_panel)
        .children(report_panel)
        .into_any_element()
}
