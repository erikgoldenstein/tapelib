//! Settings, Single-Artifact mTLS Pairing (`tapelib-enroll://v1/...`), and NLE Extension Bridge.

use gpui::{
    AnyElement, ClipboardItem, Context, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, div, px,
};
use tapelib_api::Role;
use tapelib_workbench::config::AuthMode;

use crate::app::{Notice, TapelibApp};
use crate::selectable_text::selectable_text;
use crate::theme::{
    ACCENT_INK, BG_ELEVATED, BORDER_SUBTLE, INK_PRIMARY, INK_SECONDARY, INK_TERTIARY, LEVEL_NONE,
    LEVEL_SAFE, c, chip_button, muted_pill, panel, primary_button, secondary_button, section_label,
    view_header,
};

pub fn render(app: &TapelibApp, cx: &mut Context<TapelibApp>) -> AnyElement {
    let busy = app.active_job.is_some();
    let cfg = app.current_cfg();

    let header = view_header(
        "Settings & Pairing",
        "Connect via tape.erik.gdn or pair this workstation directly over mTLS using a single-use CSR pairing artifact.",
    );

    let auth_summary = match &cfg.auth {
        AuthMode::HttpsProxy => "HTTPS Proxy (system TLS, zero local certs)".to_owned(),
        AuthMode::Mtls { tls_dir, identity } => {
            format!(
                "Direct mTLS · identity `{identity}` ({})",
                tls_dir.display()
            )
        }
    };

    let mut workers_card = panel().flex().flex_col().gap(px(10.0)).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(section_label("Connected Worker Nodes"))
            .child(muted_pill(app.snapshot.as_ref().map_or_else(
                || "—".into(),
                |s| format!("Analysis: {}", s.workers.analysis_mode),
            ))),
    );

    let worker_list = app
        .snapshot
        .as_ref()
        .map_or(&[][..], |s| s.workers.workers.as_slice());
    if worker_list.is_empty() {
        workers_card = workers_card.child(
            div()
                .text_size(px(12.0))
                .text_color(c(INK_SECONDARY))
                .child("No worker nodes have checked in since the server started. Pair a worker below (role: Worker) or start tapelib-worker on your GPU node."),
        );
    } else {
        for w in worker_list {
            let mut caps_row = div().flex().flex_wrap().gap(px(4.0));
            if let Some(enc) = &w.encoder {
                caps_row = caps_row.child(muted_pill(enc.clone()));
            }
            for cap in &w.capabilities {
                caps_row = caps_row.child(muted_pill(cap.clone()));
            }
            workers_card = workers_card.child(
                div()
                    .p(px(10.0))
                    .rounded(px(7.0))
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
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div().size(px(8.0)).rounded(px(999.0)).bg(c(if w.online {
                                            LEVEL_SAFE
                                        } else {
                                            LEVEL_NONE
                                        })),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c(INK_PRIMARY))
                                            .child(format!("worker:{}", w.name)),
                                    )
                                    .child(muted_pill(if w.online { "Online" } else { "Offline" })),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(c(INK_TERTIARY))
                                    .child(format!("seen {}s ago", w.last_seen_s_ago)),
                            ),
                    )
                    .child(caps_row)
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(c(INK_SECONDARY))
                            .child(format!(
                                "Derivatives: {} · Renders: {} · Last: {}",
                                w.derivatives_uploaded, w.renders_uploaded, w.last_route
                            )),
                    ),
            );
        }
    }

    let mut analyzers_card = panel().flex().flex_col().gap(px(8.0)).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(section_label("Modular Content Analyzers"))
            .child(muted_pill(app.snapshot.as_ref().map_or_else(
                || "—".into(),
                |s| format!("{} registered", s.analyzers.analyzers.len()),
            ))),
    );
    if let Some(snap) = &app.snapshot {
        for a in &snap.analyzers.analyzers {
            analyzers_card = analyzers_card.child(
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
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(INK_PRIMARY))
                                    .child(format!("{} v{}", a.manifest.id, a.manifest.version)),
                            )
                            .child(muted_pill(format!("{:?}", a.manifest.input.rendition)))
                            .child(muted_pill(format!("{:?}", a.manifest.privacy))),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(c(INK_SECONDARY))
                            .child(format!(
                                "{} pending · {} leased · {} done · {} fail",
                                a.queue.pending, a.queue.leased, a.queue.completed, a.queue.failed
                            )),
                    ),
            );
        }
    }

    let mut pending_card = panel().flex().flex_col().gap(px(8.0)).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(section_label("Jobs Waiting to Run"))
            .child(muted_pill(app.snapshot.as_ref().map_or_else(
                || "—".into(),
                |s| {
                    if s.work_overview.quarantined > 0 {
                        format!(
                            "{} waiting · {} quarantined",
                            s.work_overview.total_waiting, s.work_overview.quarantined
                        )
                    } else {
                        format!("{} waiting", s.work_overview.total_waiting)
                    }
                },
            ))),
    );
    if let Some(snap) = &app.snapshot {
        for q in &snap.work_overview.pending {
            pending_card = pending_card.child(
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
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(INK_PRIMARY))
                                    .child(format!("{} ({})", q.kind, q.recipe)),
                            )
                            .child(muted_pill(q.executor.clone())),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(if q.waiting > 0 {
                                c(ACCENT_INK)
                            } else {
                                c(INK_SECONDARY)
                            })
                            .child(format!("{} waiting · {} done", q.waiting, q.completed)),
                    ),
            );
        }
    }

    let mut log_card = panel()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(section_label("Work History & Logs"));
    if let Some(snap) = &app.snapshot {
        if snap.work_overview.logs.is_empty() {
            log_card = log_card.child(
                div()
                    .text_size(px(12.0))
                    .text_color(c(INK_SECONDARY))
                    .child("No completed work or logs recorded yet."),
            );
        } else {
            for entry in snap.work_overview.logs.iter().take(25) {
                let badge_hex = match entry.level.as_str() {
                    "ok" => LEVEL_SAFE,
                    "error" => LEVEL_NONE,
                    "warn" => 0xb86e00,
                    _ => BORDER_SUBTLE,
                };
                log_card = log_card.child(
                    div()
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(c(BG_ELEVATED))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(
                                            div()
                                                .px(px(5.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(c(badge_hex))
                                                .text_size(px(9.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(c(INK_PRIMARY))
                                                .child(entry.kind.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(c(INK_PRIMARY))
                                                .child(entry.summary.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(c(INK_TERTIARY))
                                        .child(entry.actor.clone()),
                                ),
                        ),
                );
            }
        }
    }

    // Connection settings card
    let connection_card = panel()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(section_label("Server Connection"))
                .child(muted_pill(auth_summary)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .w(px(130.0))
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child("Server URL"),
                )
                .child(app.server_url_input.clone()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .w(px(130.0))
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child("Direct mTLS URL"),
                )
                .child(app.direct_server_input.clone()),
        )
        .child(
            div()
                .flex()
                .gap(px(8.0))
                .child(
                    primary_button("save-conn", "Save & Reconnect", busy)
                        .on_click(cx.listener(|this, _, _, cx| this.save_server_settings(cx))),
                )
                .child(
                    secondary_button("use-https-proxy", "Use https://tape.erik.gdn", busy)
                        .on_click(cx.listener(|this, _, _, cx| this.switch_to_https_proxy(cx))),
                ),
        );

    // Pair THIS device with a single-use tapelib-enroll://v1/... artifact
    let enroll_card = panel()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(section_label("Pair This Device (mTLS CSR Enrollment)"))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(c(INK_SECONDARY))
                .child("Paste a single-use tapelib-enroll://v1/… URI. A fresh ECDSA P-256 keypair and PKCS#10 CSR are generated locally (your private key never leaves this computer), the CA is pinned by its SHA-256 fingerprint, and the signed cert is stored in ~/.config/tapelib/pki."),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(app.enroll_uri_input.clone())
                .child(
                    primary_button("redeem-enroll", "Enroll & Switch to mTLS", busy)
                        .on_click(cx.listener(|this, _, _, cx| this.redeem_enrollment(cx))),
                ),
        );

    // Mint a new single-use pairing artifact for another device (Admin)
    let roles = [
        (Role::Admin, "Admin"),
        (Role::Agent, "Agent (Ingest)"),
        (Role::Reader, "Reader"),
        (Role::Worker, "Worker"),
        (Role::Analyzer, "Analyzer"),
    ];
    let mut role_row = div().flex().gap(px(6.0));
    for (idx, (r, label)) in roles.into_iter().enumerate() {
        let active = app.mint_role == r;
        role_row = role_row.child(chip_button(("mint-role", idx), label, active).on_click(
            cx.listener(move |this, _, _, cx| {
                this.mint_role = r;
                cx.notify();
            }),
        ));
    }

    let mut mint_card = panel()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(section_label("Pair Another Device (Admin)"))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(c(INK_SECONDARY))
                .child("Generate a 10-minute, single-use tapelib-enroll://v1/… pairing URI for another laptop, workstation, or editing suite (requires tls.ca_key on tapelib-server)."),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .w(px(100.0))
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child("Device name"),
                )
                .child(app.mint_name_input.clone()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(role_row)
                .child(
                    secondary_button("mint-token", "Generate Pairing URI", busy)
                        .on_click(cx.listener(|this, _, _, cx| this.mint_enrollment_token(cx))),
                ),
        );

    if let Some(uri) = &app.minted_uri {
        let uri_copy = uri.clone();
        mint_card =
            mint_card.child(
                div()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(c(BG_ELEVATED))
                    .border_1()
                    .border_color(c(LEVEL_SAFE))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(11.0))
                            .text_color(c(INK_PRIMARY))
                            .child(selectable_text("minted-enroll-uri", uri.clone())),
                    )
                    .child(secondary_button("copy-minted", "Copy URI", false).on_click(
                        cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(uri_copy.clone()));
                            this.notice =
                                Some(Notice::Info("Copied pairing URI to clipboard".into()));
                            cx.notify();
                        }),
                    )),
            );
    }

    // NLE Extension Bridge status card
    let mut bridge_card = panel().flex().flex_col().gap(px(8.0)).child(section_label(
        "NLE Extension Bridge (Premiere · Resolve · Filmcraft)",
    ));

    if let Some(h) = &app.bridge {
        bridge_card = bridge_card
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(c(ACCENT_INK))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Running — local NLE extensions can connect with Bearer auth"),
            )
            .child(
                div()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(c(BG_ELEVATED))
                    .border_1()
                    .border_color(c(BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .text_size(px(12.0))
                    .text_color(c(INK_SECONDARY))
                    .child(selectable_text(
                        "bridge-disc",
                        format!("Discovery: {}", h.discovery_path.display()),
                    ))
                    .child(selectable_text(
                        "bridge-uds",
                        format!("Unix socket: {}", h.discovery.unix_socket.display()),
                    ))
                    .child(selectable_text(
                        "bridge-http",
                        format!(
                            "Loopback HTTP: {}",
                            h.discovery.http_url.as_deref().unwrap_or("disabled")
                        ),
                    )),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(c(INK_TERTIARY))
                    .child("Endpoints: GET /v1/{status,shoots,clips,proxies/local,cards} · POST /v1/{checkout,proxies/generate,projects/send,cards/check,ingest}"),
            );
    } else if let Some(err) = &app.bridge_error {
        bridge_card = bridge_card.child(
            div()
                .text_size(px(12.0))
                .text_color(c(LEVEL_NONE))
                .child(format!("Bridge failed to start: {err}")),
        );
    }

    div()
        .id("settings-scroll")
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(20.0))
        .child(header)
        .child(workers_card)
        .child(analyzers_card)
        .child(pending_card)
        .child(log_card)
        .child(connection_card)
        .child(enroll_card)
        .child(mint_card)
        .child(bridge_card)
        .into_any_element()
}
