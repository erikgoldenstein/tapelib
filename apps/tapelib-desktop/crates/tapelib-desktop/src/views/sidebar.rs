//! Left navigation rail + live connection status + compact Protection custody summary.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use tapelib_workbench::config::AuthMode;

use crate::app::{NavTab, TapelibApp};
use crate::theme::{
    ACCENT_FILL, ACCENT_INK, BG_ELEVATED, BG_HOVER, BG_PANEL, BORDER_SUBTLE, INK_PRIMARY,
    INK_SECONDARY, INK_TERTIARY, LEVEL_NONE, LEVEL_SAFE, WHITE, c, fmt_age, level_badge_str,
    muted_pill, section_label,
};

pub fn render(app: &TapelibApp, cx: &mut Context<TapelibApp>) -> AnyElement {
    let cfg = app.current_cfg();
    let connected = app.snapshot.is_some() && app.connection_error.is_none();
    let auth_label = match &cfg.auth {
        AuthMode::HttpsProxy => "HTTPS Proxy".to_owned(),
        AuthMode::Mtls { identity, .. } => format!("mTLS: {identity}"),
    };

    let shoots_count = app.snapshot.as_ref().map_or(0, |s| s.shoots.len());
    let cards_count = app.cards.len();
    let local_proxy_count = app.local_proxies.len();

    let nav_items: &[(NavTab, &str, Option<usize>)] = &[
        (NavTab::Library, "Library", Some(shoots_count)),
        (NavTab::Upload, "Upload & Ingest", None),
        (NavTab::Cards, "SD Cards", Some(cards_count)),
        (NavTab::Proxies, "Proxies & Edit", Some(local_proxy_count)),
        (NavTab::Settings, "Settings & Pairing", None),
    ];

    let mut nav = div().flex().flex_col().gap(px(4.0));
    for (idx, (tab, label, count)) in nav_items.iter().enumerate() {
        let active = app.tab == *tab;
        let tab_copy = *tab;
        let mut row = div()
            .id(("nav", idx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.tab = tab_copy;
                if tab_copy == NavTab::Cards {
                    this.refresh_cards(cx);
                } else if tab_copy == NavTab::Proxies {
                    this.refresh_local_proxies(cx);
                }
                cx.notify();
            }))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .text_size(px(13.0));

        row = if active {
            row.bg(c(ACCENT_FILL))
                .text_color(c(WHITE))
                .font_weight(FontWeight::SEMIBOLD)
        } else {
            row.text_color(c(INK_SECONDARY))
                .hover(|s| s.bg(c(BG_HOVER)).text_color(c(INK_PRIMARY)))
        };

        row = row.child(*label);
        if let Some(n) = count
            && *n > 0
        {
            row = row.child(
                div()
                    .px(px(7.0))
                    .py(px(1.0))
                    .rounded(px(999.0))
                    .bg(if active { c(0x23496d) } else { c(BG_ELEVATED) })
                    .text_size(px(11.0))
                    .text_color(if active { c(WHITE) } else { c(INK_SECONDARY) })
                    .child(n.to_string()),
            );
        }
        nav = nav.child(row);
    }

    let protection = render_protection_card(app);

    div()
        .w(px(252.0))
        .h_full()
        .bg(c(BG_PANEL))
        .border_r_1()
        .border_color(c(BORDER_SUBTLE))
        .p(px(16.0))
        .flex()
        .flex_col()
        .justify_between()
        .gap(px(20.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(16.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(18.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(INK_PRIMARY))
                                .child("tapelib"),
                        )
                        .child(
                            crate::theme::ghost_button("refresh-all", "Refresh").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.refresh_snapshot(cx);
                                    this.refresh_cards(cx);
                                    this.refresh_local_proxies(cx);
                                }),
                            ),
                        ),
                )
                .child(
                    div()
                        .p(px(10.0))
                        .rounded(px(8.0))
                        .bg(c(BG_ELEVATED))
                        .border_1()
                        .border_color(c(BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(div().size(px(8.0)).rounded(px(999.0)).bg(c(if connected {
                                    LEVEL_SAFE
                                } else {
                                    LEVEL_NONE
                                })))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c(INK_PRIMARY))
                                        .child(if connected {
                                            "Connected"
                                        } else if app.loading_snapshot {
                                            "Connecting…"
                                        } else {
                                            "Offline"
                                        }),
                                )
                                .child(muted_pill(auth_label)),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(c(INK_TERTIARY))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(cfg.server_url),
                        ),
                )
                .child(nav),
        )
        .child(protection)
        .into_any_element()
}

fn render_protection_card(app: &TapelibApp) -> AnyElement {
    let mut box_div = div()
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(c(BG_ELEVATED))
        .border_1()
        .border_color(c(BORDER_SUBTLE))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(section_label("Protection"));

    if let Some(err) = &app.connection_error {
        return box_div
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(c(LEVEL_NONE))
                    .child(format!("Unreachable: {err}")),
            )
            .into_any_element();
    }

    let Some(snap) = &app.snapshot else {
        return box_div
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(c(INK_TERTIARY))
                    .child("Loading custody metrics…"),
            )
            .into_any_element();
    };

    let m = &snap.metrics;
    let not_safe = ["None", "Ingested", "TravelSafe"]
        .iter()
        .map(|k| *m.by_level.get(*k).unwrap_or(&0))
        .sum::<u64>();

    box_div = box_div.child(div().text_size(px(12.0)).text_color(c(INK_PRIMARY)).child(
        if not_safe == 0 {
            format!("{} originals · all safe", m.contents)
        } else {
            format!("{} originals · {} not safe yet", m.contents, not_safe)
        },
    ));

    let mut levels = div().flex().flex_wrap().gap(px(4.0));
    for key in ["None", "Ingested", "TravelSafe", "SafeToFormat", "Archived"] {
        if let Some(&n) = m.by_level.get(key)
            && n > 0
        {
            levels = levels.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(level_badge_str(key))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(c(INK_SECONDARY))
                            .child(n.to_string()),
                    ),
            );
        }
    }
    box_div = box_div.child(levels);

    for loc in &m.locations {
        box_div = box_div.child(
            div()
                .text_size(px(11.0))
                .text_color(c(INK_SECONDARY))
                .child(format!(
                    "{}: {} verified ({})",
                    loc.id,
                    loc.current,
                    fmt_age(loc.oldest_s)
                )),
        );
    }

    if let Some(fill) = m.pool_fill {
        box_div = box_div.child(
            div()
                .text_size(px(11.0))
                .text_color(c(if fill > 0.8 { LEVEL_NONE } else { INK_TERTIARY }))
                .child(format!("Pool {} % full", (fill * 100.0).round() as u64)),
        );
    }

    if app.bridge.is_some() {
        box_div = box_div.child(
            div()
                .text_size(px(11.0))
                .text_color(c(ACCENT_INK))
                .child("NLE Bridge active"),
        );
    }

    box_div.into_any_element()
}
