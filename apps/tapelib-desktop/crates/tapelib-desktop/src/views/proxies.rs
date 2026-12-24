//! Proxies & Edit view: choose local editing folder, generate tagged `__vl-` proxies locally
//! via GStreamer (optionally uploading them to s0), inspect local proxies, submit `.otio`/`.xml`/`.edl`
//! timelines, and download finished renders from `g0`.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use tapelib_workbench::config::ProxySelectionMode;
use tapelib_workbench::proxy::{
    ProxyCodec, ProxyColor, ProxyGop, ProxyScale, ProxyTarget, RECIPE_CATALOG,
};

use crate::app::TapelibApp;
use crate::selectable_text::selectable_text;
use crate::theme::{
    ACCENT_INK, BG_ELEVATED, BORDER_SUBTLE, INK_PRIMARY, INK_SECONDARY, INK_TERTIARY, c,
    chip_button, fmt_bytes, muted_pill, panel, primary_button, secondary_button, section_label,
    view_header,
};

/// Reusable Simple (curated presets) / Extended (orthogonal per-setting toggles) proxy selector.
pub fn render_proxy_selector(
    prefix: &'static str,
    app: &TapelibApp,
    cx: &mut Context<TapelibApp>,
) -> AnyElement {
    let mode = app.proxy_selection_mode;
    let spec = app.proxy_spec();

    let mode_toggle = div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(
            chip_button(
                (prefix, 9001usize),
                "Simple",
                mode == ProxySelectionMode::Simple,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.set_proxy_mode(ProxySelectionMode::Simple, cx);
            })),
        )
        .child(
            chip_button(
                (prefix, 9002usize),
                "Extended",
                mode == ProxySelectionMode::Extended,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.set_proxy_mode(ProxySelectionMode::Extended, cx);
            })),
        );

    let header_row = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(section_label("Target Resolution & Proxy Recipe"))
        .child(mode_toggle);

    // Resolution-independent target sizing row (Auto 540p / 720p / 1080p)
    let mut target_chips = div().flex().flex_wrap().gap(px(6.0));
    for (idx, &target) in ProxyTarget::AUTO_PRESETS.iter().enumerate() {
        let active = app.proxy_target == target;
        target_chips = target_chips.child(
            chip_button((prefix, 50 + idx), target.label(), active)
                .on_click(cx.listener(move |this, _, _, cx| this.set_proxy_target(target, cx))),
        );
    }
    let target_block = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(target_chips)
        .child(
            div()
                .text_size(px(11.0))
                .text_color(c(INK_TERTIARY))
                .child(app.proxy_target.detail()),
        );

    let body = match mode {
        ProxySelectionMode::Simple => {
            let mut recipe_chips = div().flex().flex_wrap().gap(px(6.0));
            for (idx, r) in RECIPE_CATALOG.iter().enumerate() {
                let name = r.name.to_owned();
                let active = app.proxy_recipe == r.name;
                recipe_chips =
                    recipe_chips.child(chip_button((prefix, 100 + idx), r.label, active).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.set_recipe(name.clone(), cx);
                        }),
                    ));
            }
            let detail = RECIPE_CATALOG
                .iter()
                .find(|r| r.name == app.proxy_recipe)
                .map_or_else(
                    || format!("Custom ({}): {}", app.proxy_recipe, spec.summary()),
                    |r| r.detail.to_owned(),
                );

            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(recipe_chips)
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(c(INK_SECONDARY))
                        .child(detail),
                )
                .into_any_element()
        }
        ProxySelectionMode::Extended => {
            let setting_row = |label: &'static str, chips: gpui::Div| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .w(px(116.0))
                            .flex_shrink_0()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c(INK_SECONDARY))
                            .child(label),
                    )
                    .child(chips)
            };

            let mut scale_chips = div().flex().flex_wrap().gap(px(6.0));
            for (idx, &scale) in ProxyScale::ALL.iter().enumerate() {
                let active = app.proxy_target == ProxyTarget::Fixed(scale);
                scale_chips = scale_chips.child(
                    chip_button((prefix, 200 + idx), scale.label(), active).on_click(
                        cx.listener(move |this, _, _, cx| this.set_proxy_scale(scale, cx)),
                    ),
                );
            }

            let mut codec_chips = div().flex().flex_wrap().gap(px(6.0));
            for (idx, &codec) in ProxyCodec::ALL.iter().enumerate() {
                codec_chips = codec_chips.child(
                    chip_button((prefix, 300 + idx), codec.label(), spec.codec == codec).on_click(
                        cx.listener(move |this, _, _, cx| this.set_proxy_codec(codec, cx)),
                    ),
                );
            }

            let mut gop_chips = div().flex().flex_wrap().gap(px(6.0));
            for (idx, &gop) in ProxyGop::ALL.iter().enumerate() {
                gop_chips = gop_chips.child(
                    chip_button((prefix, 400 + idx), gop.label(), spec.gop == gop)
                        .on_click(cx.listener(move |this, _, _, cx| this.set_proxy_gop(gop, cx))),
                );
            }

            let mut color_chips = div().flex().flex_wrap().gap(px(6.0));
            for (idx, &color) in ProxyColor::ALL.iter().enumerate() {
                color_chips = color_chips.child(
                    chip_button((prefix, 500 + idx), color.label(), spec.color == color).on_click(
                        cx.listener(move |this, _, _, cx| this.set_proxy_color(color, cx)),
                    ),
                );
            }

            div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(c(BG_ELEVATED))
                .border_1()
                .border_color(c(BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(setting_row("Fixed override", scale_chips))
                .child(setting_row("Codec", codec_chips))
                .child(setting_row("Frame structure", gop_chips))
                .child(setting_row("Color & chroma", color_chips))
                .child(
                    div()
                        .pt(px(6.0))
                        .border_t_1()
                        .border_color(c(BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap(px(8.0))
                        .child(muted_pill(app.proxy_recipe.clone()))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(c(INK_SECONDARY))
                                .child(spec.summary()),
                        ),
                )
                .when_some(app.proxy_adjust_note.clone(), |d, note| {
                    d.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(c(ACCENT_INK))
                            .child(note),
                    )
                })
                .into_any_element()
        }
    };

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(header_row)
        .child(target_block)
        .child(body)
        .into_any_element()
}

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
        .child(render_proxy_selector("prox", app, cx))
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

    // Project proxy pools (1-click load all files for a project tag + its inherited children)
    let mut project_pools = panel()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(section_label("Project Proxy Pools (Tag Inheritance)"));
    if let Some(snap) = &app.snapshot
        && !snap.tags.tags.is_empty()
    {
        for (pidx, t) in snap.tags.tags.iter().enumerate() {
            let ptag = t.tag.clone();
            let ptag_gen = t.tag.clone();
            let indent = (t.depth.min(3) as f32) * 14.0;
            let title = if t.depth > 0 {
                format!("↳ {}", t.tag)
            } else {
                t.tag.clone()
            };
            project_pools = project_pools.child(
                div()
                    .pl(px(indent))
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
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(INK_PRIMARY))
                                    .child(title),
                            )
                            .child(muted_pill(format!("{} clips", t.total_count))),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                secondary_button(("pool-co", pidx), "Check Out Existing", busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.sync_project_proxies_locally(ptag.clone(), false, cx);
                                    })),
                            )
                            .child(
                                primary_button(
                                    ("pool-sync", pidx),
                                    format!("Sync & Generate ({})", app.proxy_recipe),
                                    busy,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.sync_project_proxies_locally(
                                            ptag_gen.clone(),
                                            true,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ),
            );
        }
    } else {
        project_pools = project_pools.child(
            div()
                .text_size(px(12.0))
                .text_color(c(INK_TERTIARY))
                .child("No project tags yet. Select clips in Library (or tag an upload) to create a project pool — e.g. animal-documentary-part-10 automatically rolls up into animal-documentary."),
        );
    }

    // Quick System Benchmark card
    let mut bench_card = panel()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(section_label("System Benchmark & Recommended Settings"))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(c(INK_SECONDARY))
                                .child("Measures hardware decode, scrub latency, and CPU/RAM in ~3 seconds to propose optimal proxy settings for this machine."),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(6.0))
                        .child(
                            secondary_button("prox-run-bench", "Run Benchmark (~3s)", busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.run_system_benchmark(cx);
                                })),
                        )
                        .when(app.last_benchmark.is_some(), |d| {
                            d.child(
                                primary_button("prox-apply-bench", "Apply Recommended", busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.apply_benchmark_recommendation(cx);
                                    })),
                            )
                        }),
                ),
        );

    if let Some(bench) = &app.last_benchmark {
        bench_card = bench_card
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(muted_pill(format!(
                        "{} threads · {} GiB RAM",
                        bench.system.cpu_cores, bench.system.ram_gib
                    )))
                    .child(muted_pill(format!("Decode: {}", bench.system.h264_decoder)))
                    .child(muted_pill(format!("Encode: {}", bench.system.h264_encoder)))
                    .child(muted_pill(format!(
                        "Recommended: {} · {}",
                        bench.recommended_target.label(),
                        bench.recommended_spec.codec.short_label()
                    ))),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(c(INK_PRIMARY))
                    .child(bench.rationale.clone()),
            );
        for m in &bench.measurements {
            bench_card = bench_card.child(
                div()
                    .py(px(4.0))
                    .border_t_1()
                    .border_color(c(BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c(INK_PRIMARY))
                            .child(m.label.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(c(INK_SECONDARY))
                            .child(format!(
                                "Decode {:.0} fps ({:.1}× RT) · Scrub {:.0} ms · Encode {:.1}× RT",
                                m.decode_fps,
                                m.decode_x_realtime,
                                m.scrub_median_ms,
                                m.encode_x_realtime
                            )),
                    ),
            );
        }
    }

    // Local proxies inventory
    let mut local_list = panel().flex().flex_col().gap(px(8.0)).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(section_label(format!(
                "Proxies Ready for Editing ({})",
                app.local_proxies.len()
            )))
            .child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .when(!app.local_proxies.is_empty(), |d| {
                        d.child(
                            secondary_button(
                                "prox-switch-quality",
                                format!("Switch Folder to {}", app.proxy_target.label()),
                                busy,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.switch_local_proxy_quality(true, cx);
                            })),
                        )
                    })
                    .child(
                        secondary_button("prox-refresh-local", "Rescan Folder", false)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_local_proxies(cx))),
                    ),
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
                            .when_some(
                                match (
                                    p.original_width,
                                    p.original_height,
                                    p.proxy_width,
                                    p.proxy_height,
                                ) {
                                    (Some(ow), Some(oh), Some(pw), Some(ph)) => {
                                        Some(format!("{ow}×{oh} → {pw}×{ph}"))
                                    }
                                    (_, _, Some(pw), Some(ph)) => Some(format!("{pw}×{ph}")),
                                    _ => None,
                                },
                                |d, dims| d.child(muted_pill(dims)),
                            )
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

    // Select Reels (Rough Cuts) panel — export to OTIO/FCP7 or render directly on g0
    let mut selects_card = panel()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(section_label("Select Reels (Rough Cuts & NLE Export)"));
    if let Some(snap) = &app.snapshot
        && !snap.selects.is_empty()
    {
        for (ridx, reel) in snap.selects.iter().enumerate() {
            let rid_otio = reel.id.clone();
            let rname_otio = reel.name.clone();
            let rid_xml = reel.id.clone();
            let rname_xml = reel.name.clone();
            let rid_ren = reel.id.clone();
            let rname_ren = reel.name.clone();
            let rid_del = reel.id.clone();
            let rname_del = reel.name.clone();
            selects_card = selects_card.child(
                div()
                    .p(px(10.0))
                    .rounded(px(7.0))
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
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(INK_PRIMARY))
                                    .child(reel.name.clone()),
                            )
                            .child(muted_pill(format!("{} subclips", reel.items.len()))),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                secondary_button(("sel-otio", ridx), "Export .otio", busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.export_select_reel(
                                            rid_otio.clone(),
                                            rname_otio.clone(),
                                            "otio",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                secondary_button(("sel-xml", ridx), "Export FCP7 .xml", busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.export_select_reel(
                                            rid_xml.clone(),
                                            rname_xml.clone(),
                                            "fcp7",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                primary_button(("sel-render", ridx), "Render Full-Res", busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.render_select_reel(
                                            rid_ren.clone(),
                                            rname_ren.clone(),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                secondary_button(("sel-del", ridx), "Delete", busy).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.delete_select_reel(
                                            rid_del.clone(),
                                            rname_del.clone(),
                                            cx,
                                        );
                                    }),
                                ),
                            ),
                    ),
            );
        }
    } else {
        selects_card = selects_card.child(
            div()
                .text_size(px(12.0))
                .text_color(c(INK_TERTIARY))
                .child("No Select reels yet. Use Mark In / Mark Out → + Select Reel in the Library inspector to assemble rough cuts."),
        );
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
        .child(bench_card)
        .child(project_pools)
        .child(local_list)
        .child(selects_card)
        .child(edit_card)
        .into_any_element()
}
