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
        .child(connection_card)
        .child(enroll_card)
        .child(mint_card)
        .child(bridge_card)
        .into_any_element()
}
