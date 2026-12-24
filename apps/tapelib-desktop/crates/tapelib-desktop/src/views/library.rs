//! Library view: natural-language search, hierarchical project tags (0..N projects per clip),
//! multi-select clip selection (select all search results, deselect any single clip), and
//! selective local proxy pool generation / project sync.

use std::collections::{HashMap, HashSet};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, ObjectFit, ParentElement as _, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, div, img, px, relative,
};
use tapelib_analysis::proposal::ProposalStatus;
use tapelib_core::analysis::{MetricRange, SelectLens};
use tapelib_core::id::ContentId;
use tapelib_organize::Clip;
use tapelib_organize::search::{SearchableClip, matches_clip, parse_query};
use tapelib_organize::tags::tag_matches;

use crate::app::{LibraryFilter, NavTab, TapelibApp};
use crate::scrub::{BoundsCapture, BoundsKey};
use crate::selectable_text::selectable_text;
use crate::theme::{
    ACCENT_FILL, ACCENT_INK, BG_ELEVATED, BG_HOVER, BG_PANEL, BORDER_ACCENT, BORDER_SUBTLE,
    INK_PRIMARY, INK_SECONDARY, INK_TERTIARY, WHITE, c, chip_button, file_name, fmt_bytes,
    fmt_duration, ghost_button, muted_pill, panel, primary_button, secondary_button, section_label,
    view_header,
};

pub fn render(app: &TapelibApp, cx: &mut Context<TapelibApp>) -> AnyElement {
    let busy = app.active_job.is_some();

    let header = div()
        .flex()
        .items_end()
        .justify_between()
        .child(view_header(
            "Library",
            "Search clips by date, camera, or project tag, multi-select to build a project's proxy pool, or sync a whole project locally.",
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

    if snap.clips.is_empty() {
        let sealed_ingests = snap.ingests.iter().filter(|i| i.state == "sealed").count();
        let (title, detail) = if sealed_ingests > 0 {
            (
                format!("{sealed_ingests} sealed ingest(s), but 0 recognized media clips"),
                "The uploaded file(s) are safely archived, but the server's organizer did not classify their file extension as media.".to_owned(),
            )
        } else {
            (
                "No clips in the archive yet".to_owned(),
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

    // Build lookup tables for filtering & search.
    let clips_by_id: HashMap<ContentId, &Clip> = snap.clips.iter().map(|c| (c.id, c)).collect();
    let mut shoot_name_for: HashMap<ContentId, String> = HashMap::new();
    for sh in &snap.shoots {
        let name = sh
            .name
            .clone()
            .or_else(|| sh.suggested_name.clone())
            .unwrap_or_else(|| sh.start.strftime("%Y-%m-%d").to_string());
        for &cid in &sh.clips {
            shoot_name_for.insert(cid, name.clone());
        }
    }

    let search_text = app.library_search.read(cx).value().to_owned();
    let parsed_q = parse_query(&search_text);

    // Determine candidate clips from active sidebar filter, then apply search query.
    let shoot_filter_set: Option<HashSet<ContentId>> = match &app.library_filter {
        LibraryFilter::Shoot(sid) => snap
            .shoots
            .iter()
            .find(|s| s.id == *sid)
            .map(|s| s.clips.iter().copied().collect()),
        _ => None,
    };

    let mut visible_clips: Vec<&Clip> = snap
        .clips
        .iter()
        .filter(|clip| {
            let clip_tags = snap.tags.tags_of(clip.id);
            match &app.library_filter {
                LibraryFilter::All => {}
                LibraryFilter::Untagged => {
                    if !clip_tags.is_empty() {
                        return false;
                    }
                }
                LibraryFilter::Project(proj) => {
                    if !clip_tags.iter().any(|ct| tag_matches(ct, proj)) {
                        return false;
                    }
                }
                LibraryFilter::Shoot(_) => {
                    if let Some(set) = &shoot_filter_set
                        && !set.contains(&clip.id)
                    {
                        return false;
                    }
                }
            }
            if !matches_clip(
                &parsed_q,
                &SearchableClip {
                    clip,
                    tags: clip_tags,
                    shoot_name: shoot_name_for.get(&clip.id).map(String::as_str),
                    carrier_label: None,
                    make: None,
                    model: None,
                    analysis: snap.analysis.of(clip.id),
                    transcript: None,
                },
            ) {
                return false;
            }
            if app.filter_by_scales {
                let Some(sum) = snap.analysis.of(clip.id) else {
                    return false;
                };
                if app.custom_filter.evaluate_summary(sum).1 <= 0.0 {
                    return false;
                }
            }
            true
        })
        .collect();
    visible_clips.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| a.id.cmp(&b.id)));

    let visible_ids: Vec<ContentId> = visible_clips.iter().map(|c| c.id).collect();
    let untagged_count = snap
        .clips
        .iter()
        .filter(|c| snap.tags.tags_of(c.id).is_empty())
        .count();

    // Left column: All / Untagged, Hierarchical Projects (Tags), and Shoots
    let mut left_scroll = div()
        .id("library-left-scroll")
        .flex_1()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(4.0));

    let nav_row =
        |id: (&'static str, usize), label: String, sub: String, indent: f32, active: bool| {
            let mut item = div()
                .id(id)
                .pl(px(10.0 + indent))
                .pr(px(10.0))
                .py(px(7.0))
                .rounded(px(7.0))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0));
            item = if active {
                item.bg(c(ACCENT_FILL)).text_color(c(WHITE))
            } else {
                item.bg(c(BG_ELEVATED))
                    .hover(|s| s.bg(c(BG_HOVER)))
                    .text_color(c(INK_PRIMARY))
            };
            item.child(
                div()
                    .text_size(px(12.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(label),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(if active { c(0xdbe9f7) } else { c(INK_TERTIARY) })
                    .child(sub),
            )
        };

    left_scroll = left_scroll
        .child(
            nav_row(
                ("lib-nav", 0),
                "All Clips".into(),
                snap.clips.len().to_string(),
                0.0,
                app.library_filter == LibraryFilter::All,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.library_filter = LibraryFilter::All;
                cx.notify();
            })),
        )
        .child(
            nav_row(
                ("lib-nav", 1),
                "Untagged".into(),
                untagged_count.to_string(),
                0.0,
                app.library_filter == LibraryFilter::Untagged,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.library_filter = LibraryFilter::Untagged;
                cx.notify();
            })),
        );

    // Projects (hierarchical tags)
    left_scroll = left_scroll.child(div().pt(px(10.0)).pb(px(2.0)).child(section_label(format!(
        "Projects ({})",
        snap.tags.tags.len()
    ))));
    if snap.tags.tags.is_empty() {
        left_scroll = left_scroll.child(
            div()
                .px(px(4.0))
                .text_size(px(11.5))
                .text_color(c(INK_TERTIARY))
                .child("Select clips and add a project tag (e.g. animal-documentary-part-10)."),
        );
    } else {
        for (idx, t) in snap.tags.tags.iter().enumerate() {
            let tag_name = t.tag.clone();
            let active = matches!(&app.library_filter, LibraryFilter::Project(p) if p == &tag_name);
            let display = if t.depth > 0 {
                format!("↳ {}", t.tag)
            } else {
                t.tag.clone()
            };
            let indent = (t.depth.min(3) as f32) * 10.0;
            left_scroll = left_scroll.child(
                nav_row(
                    ("lib-proj", idx),
                    display,
                    t.total_count.to_string(),
                    indent,
                    active,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.library_filter = LibraryFilter::Project(tag_name.clone());
                    cx.notify();
                })),
            );
        }
    }

    // Shoots
    left_scroll = left_scroll.child(
        div()
            .pt(px(10.0))
            .pb(px(2.0))
            .child(section_label(format!("Shoots ({})", snap.shoots.len()))),
    );
    for (idx, sh) in snap.shoots.iter().enumerate() {
        let sh_id = sh.id;
        let active = app.library_filter == LibraryFilter::Shoot(sh_id);
        let title = sh
            .name
            .clone()
            .or_else(|| sh.suggested_name.clone())
            .unwrap_or_else(|| sh.start.strftime("%Y-%m-%d").to_string());
        left_scroll = left_scroll.child(
            nav_row(
                ("lib-shoot", idx),
                title,
                sh.clips.len().to_string(),
                0.0,
                active,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.library_filter = LibraryFilter::Shoot(sh_id);
                this.selected_shoot = Some(sh_id);
                cx.notify();
            })),
        );
    }

    let left_col = div()
        .w(px(250.0))
        .h_full()
        .bg(c(BG_PANEL))
        .border_1()
        .border_color(c(BORDER_SUBTLE))
        .rounded(px(10.0))
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .overflow_hidden()
        .child(left_scroll);

    // Center column: Search bar + Selection & Project Proxy Pool bar + Clips grid
    let filter_heading = match &app.library_filter {
        LibraryFilter::All => "All Clips".to_owned(),
        LibraryFilter::Untagged => "Untagged Clips".to_owned(),
        LibraryFilter::Project(p) => format!("Project: {p}"),
        LibraryFilter::Shoot(sid) => snap.shoots.iter().find(|s| s.id == *sid).map_or_else(
            || "Shoot".into(),
            |sh| {
                sh.name
                    .clone()
                    .or_else(|| sh.suggested_name.clone())
                    .unwrap_or_else(|| sh.start.strftime("%B %d, %Y").to_string())
            },
        ),
    };

    let search_bar = div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(app.library_search.clone())
        .when(!search_text.is_empty(), |d| {
            d.child(
                ghost_button("lib-search-clear", "Clear").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.library_search
                            .update(cx, |inp, cx| inp.set_value("", cx));
                        cx.notify();
                    },
                )),
            )
        })
        .child(muted_pill(format!(
            "{} / {} clips",
            visible_clips.len(),
            snap.clips.len()
        )));

    let selected_count = app.selected_clips.len();
    let selected_ids_vec: Vec<ContentId> = app.selected_clips.iter().copied().collect();
    let selected_pairs: Vec<(ContentId, String)> = visible_clips
        .iter()
        .filter(|c| app.selected_clips.contains(&c.id))
        .map(|c| (c.id, c.primary.clone()))
        .chain(
            app.selected_clips
                .iter()
                .filter(|cid| !visible_ids.contains(cid))
                .filter_map(|cid| clips_by_id.get(cid).map(|c| (c.id, c.primary.clone()))),
        )
        .collect();
    let visible_ids_for_select = visible_ids.clone();

    let active_project_for_sync = match &app.library_filter {
        LibraryFilter::Project(p) => Some(p.clone()),
        _ => None,
    };

    let mut action_bar = panel().flex().flex_col().gap(px(8.0)).child(
        div()
            .flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(INK_PRIMARY))
                            .child(filter_heading),
                    )
                    .child(
                        secondary_button(
                            "sel-all-visible",
                            format!("Select All Shown ({})", visible_ids.len()),
                            visible_ids.is_empty(),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_clips(visible_ids_for_select.clone(), cx);
                        })),
                    )
                    .when(selected_count > 0, |d| {
                        d.child(
                            ghost_button(
                                "sel-clear",
                                format!("Clear Selection ({selected_count})"),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_clip_selection(cx);
                            })),
                        )
                    }),
            )
            .when_some(active_project_for_sync, |d, proj_tag| {
                let p_sync = proj_tag.clone();
                d.child(
                    primary_button(
                        "sync-project-proxies",
                        format!("Sync '{proj_tag}' Proxies Locally"),
                        busy,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.sync_project_proxies_locally(p_sync.clone(), true, cx);
                    })),
                )
            }),
    );

    let active_lens = app.active_lens;
    let lens_filter = app.custom_filter;
    let active_lens_label = if app.use_custom_scales {
        "Custom"
    } else {
        active_lens.short_label()
    };
    if app.sort_by_lens {
        visible_clips.sort_by(|a, b| {
            let sa = snap
                .analysis
                .of(a.id)
                .map_or(-1.0_f32, |s| lens_filter.evaluate_summary(s).1);
            let sb = snap
                .analysis
                .of(b.id)
                .map_or(-1.0_f32, |s| lens_filter.evaluate_summary(s).1);
            sb.total_cmp(&sa)
        });
    }

    // Transparent "Read as:" strip when search query contains structured / natural-language constraints
    let has_parsed_chips = !parsed_q.is_empty() || !parsed_q.notes.is_empty();
    if has_parsed_chips {
        let mut parsed_row = div().flex().items_center().flex_wrap().gap(px(4.0)).child(
            div()
                .text_size(px(10.5))
                .text_color(c(INK_TERTIARY))
                .child("Read as:"),
        );
        for d in &parsed_q.dates {
            parsed_row = parsed_row.child(muted_pill(format!("date {d}")));
        }
        for t in &parsed_q.tags {
            parsed_row = parsed_row.child(muted_pill(format!("#{t}")));
        }
        for dev in &parsed_q.devices {
            parsed_row = parsed_row.child(muted_pill(format!("camera {dev}")));
        }
        if let Some(l) = &parsed_q.lens {
            parsed_row = parsed_row.child(muted_pill(format!("lens {l}")));
        }
        if parsed_q.impacts_only {
            parsed_row = parsed_row.child(muted_pill("impacts only"));
        }
        for m in &parsed_q.metrics {
            parsed_row = parsed_row.child(muted_pill(m.label.clone()));
        }
        for sp in &parsed_q.speech_phrases {
            parsed_row = parsed_row.child(muted_pill(format!("speech \"{sp}\" (audio later)")));
        }
        for term in &parsed_q.terms {
            parsed_row = parsed_row.child(muted_pill(format!("\"{term}\"")));
        }
        for note in &parsed_q.notes {
            parsed_row = parsed_row.child(
                div()
                    .text_size(px(10.5))
                    .text_color(c(0xf2c16b))
                    .child(note.clone()),
            );
        }
        action_bar = action_bar.child(parsed_row);
    }

    // Compact Selects Lens + Custom Scales bar (Cutdown-style live filtering & re-scoring)
    let mut lens_chips = div().flex().items_center().flex_wrap().gap(px(4.0)).child(
        div()
            .text_size(px(11.0))
            .text_color(c(INK_TERTIARY))
            .pr(px(4.0))
            .child("Selects lens:"),
    );
    for (lidx, &lens) in SelectLens::ALL.iter().enumerate() {
        let is_active = !app.use_custom_scales && active_lens == lens;
        lens_chips = lens_chips.child(
            chip_button(("lib-lens", lidx), lens.short_label(), is_active)
                .on_click(cx.listener(move |this, _, _, cx| this.set_select_lens(lens, cx))),
        );
    }
    lens_chips = lens_chips
        .child(
            chip_button(
                "lib-custom-scales-toggle",
                if app.show_custom_scales {
                    "Custom Scales ▴"
                } else {
                    "Custom Scales ▾"
                },
                app.use_custom_scales || app.show_custom_scales,
            )
            .on_click(cx.listener(|this, _, _, cx| this.toggle_show_custom_scales(cx))),
        )
        .child(
            chip_button(
                "lib-lens-filter",
                if app.filter_by_scales {
                    "[x] Only matching"
                } else {
                    "[ ] Only matching"
                },
                app.filter_by_scales,
            )
            .on_click(cx.listener(|this, _, _, cx| this.toggle_filter_by_scales(cx))),
        )
        .child(
            chip_button(
                "lib-lens-sort",
                if app.sort_by_lens {
                    "[x] Sort by match"
                } else {
                    "[ ] Sort by match"
                },
                app.sort_by_lens,
            )
            .on_click(cx.listener(|this, _, _, cx| this.toggle_sort_by_lens(cx))),
        );

    action_bar = action_bar.child(lens_chips);

    if app.show_custom_scales {
        let scale_row = |idx: usize,
                         key: &'static str,
                         label: &'static str,
                         col: u32,
                         range: MetricRange,
                         cx: &mut Context<TapelibApp>| {
            let lo = (range.min * 100.0).round() as u32;
            let hi = (range.max * 100.0).round() as u32;
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap(px(5.0))
                .child(
                    div()
                        .w(px(62.0))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(col))
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(c(INK_SECONDARY))
                        .w(px(64.0))
                        .child(format!("{lo}%–{hi}%")),
                )
                .child(
                    chip_button(("sc-lo-m", idx), "min−", false).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.adjust_metric_scale(key, -0.10, 0.0, false, cx);
                        },
                    )),
                )
                .child(
                    chip_button(("sc-lo-p", idx), "min+", false).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.adjust_metric_scale(key, 0.10, 0.0, false, cx);
                        },
                    )),
                )
                .child(
                    chip_button(("sc-hi-m", idx), "max−", false).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.adjust_metric_scale(key, 0.0, -0.10, false, cx);
                        },
                    )),
                )
                .child(
                    chip_button(("sc-hi-p", idx), "max+", false).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.adjust_metric_scale(key, 0.0, 0.10, false, cx);
                        },
                    )),
                )
                .child(
                    chip_button(
                        ("sc-inv", idx),
                        if range.invert { "[x] Invert" } else { "Invert" },
                        range.invert,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.adjust_metric_scale(key, 0.0, 0.0, true, cx);
                    })),
                )
        };

        action_bar =
            action_bar.child(
                div()
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(c(BG_ELEVATED))
                    .border_1()
                    .border_color(c(BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(scale_row(
                        0,
                        "focus",
                        "Focus",
                        0x67c5e8,
                        lens_filter.focus,
                        cx,
                    ))
                    .child(scale_row(
                        1,
                        "exposure",
                        "Exposure",
                        0xeab55a,
                        lens_filter.exposure,
                        cx,
                    ))
                    .child(scale_row(
                        2,
                        "motion",
                        "Motion",
                        0xb58ef5,
                        lens_filter.motion,
                        cx,
                    ))
                    .child(scale_row(
                        3,
                        "shake",
                        "Shake",
                        0xf07b75,
                        lens_filter.shake,
                        cx,
                    ))
                    .child(scale_row(
                        4,
                        "highlights",
                        "Overexp.",
                        0xeab55a,
                        lens_filter.highlights,
                        cx,
                    ))
                    .child(scale_row(
                        5,
                        "shadows",
                        "Shadows",
                        INK_SECONDARY,
                        lens_filter.shadows,
                        cx,
                    ))
                    .child(scale_row(
                        6,
                        "artifacts",
                        "Artifacts",
                        0xe879c2,
                        lens_filter.artifacts,
                        cx,
                    ))
                    .child(
                        div()
                            .pt(px(4.0))
                            .border_t_1()
                            .border_color(c(BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        chip_button(
                                            "sc-impacts-only",
                                            if lens_filter.impacts_only {
                                                "[x] Impacts only"
                                            } else {
                                                "[ ] Impacts only"
                                            },
                                            lens_filter.impacts_only,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.toggle_impacts_only(cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(c(INK_TERTIARY))
                                            .child("Audio/speech (said:\"…\"): planned later"),
                                    ),
                            )
                            .child(ghost_button("sc-reset", "Reset Scales").on_click(
                                cx.listener(|this, _, _, cx| this.reset_custom_scales(cx)),
                            )),
                    ),
            );
    }

    if selected_count > 0 {
        let sel_ids_co = selected_ids_vec.clone();
        let sel_pairs_gen = selected_pairs.clone();
        let active_proj_subdir = match &app.library_filter {
            LibraryFilter::Project(p) => Some(p.clone()),
            _ => None,
        };
        let recipe = app.proxy_recipe.clone();

        let mut quick_proj_chips = div().flex().flex_wrap().gap(px(4.0));
        for (pidx, t) in snap.tags.tags.iter().take(6).enumerate() {
            let tag_add = t.tag.clone();
            let cids_add = selected_ids_vec.clone();
            quick_proj_chips = quick_proj_chips.child(
                chip_button(("quick-tag", pidx), format!("+ {}", t.tag), false).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.mutate_tags(cids_add.clone(), vec![tag_add.clone()], Vec::new(), cx);
                    }),
                ),
            );
        }

        action_bar = action_bar
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(app.project_tag_input.clone())
                    .child(
                        secondary_button("add-sel-to-proj", "Add Selected to Project", false)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.add_input_tag_to_selection(cx);
                            })),
                    )
                    .child(
                        primary_button(
                            "gen-sel-proxies",
                            format!("Generate Proxies for Selected ({selected_count}) · {recipe}"),
                            busy,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.generate_local_proxies_for_clips(
                                sel_pairs_gen.clone(),
                                active_proj_subdir.clone(),
                                cx,
                            );
                        })),
                    )
                    .child(
                        secondary_button(
                            "co-sel-proxies",
                            format!("Check Out Selected ({selected_count})"),
                            busy,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.checkout_contents(sel_ids_co.clone(), cx);
                        })),
                    ),
            )
            .when(!snap.tags.tags.is_empty(), |d| d.child(quick_proj_chips));
    }

    let mut grid = div()
        .id("clips-grid")
        .flex_1()
        .overflow_y_scroll()
        .flex()
        .flex_wrap()
        .content_start()
        .gap(px(12.0));

    if visible_clips.is_empty() {
        grid = grid.child(
            panel().child(
                div()
                    .text_size(px(13.0))
                    .text_color(c(INK_SECONDARY))
                    .child("No clips match this filter or search query."),
            ),
        );
    }

    // Count clips per ingest so each vertical ingest divider displays its clip count & date.
    let mut ingest_counts: HashMap<tapelib_core::id::IngestId, usize> = HashMap::new();
    for clip in &visible_clips {
        *ingest_counts.entry(clip.ingest).or_insert(0) += 1;
    }
    let mut prev_ingest: Option<tapelib_core::id::IngestId> = None;

    for (idx, clip) in visible_clips.iter().enumerate() {
        if !app.sort_by_lens && prev_ingest != Some(clip.ingest) {
            prev_ingest = Some(clip.ingest);
            let ingest_key = clip.ingest.to_string();
            let ing = snap.ingests.iter().find(|i| i.id == ingest_key);
            let ing_date = clip
                .time
                .map(|t| t.strftime("%d %b %Y").to_string())
                .or_else(|| {
                    ing.and_then(|i| i.dir.as_deref())
                        .and_then(|d| d.get(..8))
                        .filter(|d| d.bytes().all(|b| b.is_ascii_digit()))
                        .map(|d| format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..8]))
                })
                .unwrap_or_else(|| "—".into());
            let ing_label = clip
                .device
                .clone()
                .or_else(|| ing.and_then(|i| i.source_kind.clone()))
                .unwrap_or_else(|| "Ingest".into());
            let ing_count = ingest_counts.get(&clip.ingest).copied().unwrap_or(1);
            let divider = div()
                .id(("ingest-div", idx))
                .w(px(66.0))
                .min_h(px(184.0))
                .pl(px(7.0))
                .pr(px(3.0))
                .py(px(6.0))
                .border_l_2()
                .border_color(c(BORDER_ACCENT))
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c(ACCENT_INK))
                        .child(ing_date),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(INK_PRIMARY))
                        .child(ing_label),
                )
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(c(INK_TERTIARY))
                        .child(format!(
                            "{ing_count} clip{}",
                            if ing_count == 1 { "" } else { "s" }
                        )),
                );
            grid = grid.child(divider);
        }

        let cid = clip.id;
        let clip_dur = clip.duration_s;
        let is_inspected = app.selected_clip == Some(cid);
        let is_checked = app.selected_clips.contains(&cid);
        let has_local = app.local_proxies.iter().any(|p| p.content == Some(cid));
        let clip_tags = snap.tags.tags_of(cid);
        let clip_summary = snap.analysis.of(cid);

        let active_hover = app
            .hover_scrub
            .as_ref()
            .filter(|h| h.cid == cid && h.active);
        let sprite = app.sprites.get(&cid).and_then(Option::as_ref);
        let sprite_loading = app.sprites_in_flight.contains(&cid);
        let scrub_frame = active_hover.and_then(|h| sprite.and_then(|s| s.frame_at(h.frac)));
        let display_img =
            scrub_frame.or_else(|| app.thumbs.get(&cid).and_then(Option::as_ref).cloned());

        // Frame-first editorial clip card matching Web UI: full-bleed 16:9 frame (~82% of card),
        // translucent corner scrims for selection/lens/duration, flush metric hairline, 2-line footer.
        let mut thumb_box = div()
            .id(("clip-thumb", idx))
            .relative()
            .w_full()
            .h(px(142.0))
            .overflow_hidden()
            .bg(c(0x0e0e0d))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.set_clip_hover(cid, *hovered, clip_dur, cx);
            }))
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                this.update_clip_hover_x(cid, ev.position.x, cx);
            }))
            .child(BoundsCapture::new(
                app.thumb_bounds.clone(),
                BoundsKey::CardThumb(cid),
            ));

        if let Some(render_img) = display_img {
            thumb_box = thumb_box.child(
                img(render_img)
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Cover),
            );
        } else {
            thumb_box = thumb_box.child(
                div()
                    .size_full()
                    .bg(c(0x131312))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .text_color(c(INK_TERTIARY))
                    .child(clip.device.clone().unwrap_or_else(|| "Clip".into())),
            );
        }

        // Top-left selection toggle overlay (compact, unobtrusive)
        thumb_box = thumb_box.child(
            div()
                .id(("clip-chk", idx))
                .absolute()
                .top(px(5.0))
                .left(px(5.0))
                .px(px(5.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .bg(c(if is_checked { ACCENT_FILL } else { 0x10100f }))
                .opacity(if is_checked { 0.96 } else { 0.72 })
                .text_size(px(9.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c(if is_checked { WHITE } else { INK_SECONDARY }))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_clip_selected(cid, cx);
                }))
                .child(if is_checked { "✓" } else { "○" }),
        );

        // Top-right high-signal editorial pills (match %, zoom, impact, proxy)
        thumb_box = thumb_box.child(
            div()
                .absolute()
                .top(px(5.0))
                .right(px(5.0))
                .flex()
                .items_center()
                .gap(px(3.0))
                .when_some(clip_summary, |d, s| {
                    let (_, ratio) = lens_filter.evaluate_summary(s);
                    let pct = (ratio * 100.0).round() as u32;
                    let max_z = s.max_zoom.unwrap_or(1.0);
                    let (bg_hex, fg_hex) = if ratio >= 0.2 {
                        (0x143425, 0x6ee0a8)
                    } else {
                        (0x121210, INK_SECONDARY)
                    };
                    d.child(
                        div()
                            .px(px(5.0))
                            .py(px(1.5))
                            .rounded(px(4.0))
                            .bg(c(bg_hex))
                            .opacity(0.90)
                            .text_size(px(9.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(fg_hex))
                            .child(format!("{pct}%")),
                    )
                    .when(max_z >= 1.18, |d2| {
                        d2.child(
                            div()
                                .px(px(4.5))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(c(0x10302d))
                                .opacity(0.90)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(0x64dcc8))
                                .child(format!("{max_z:.1}×")),
                        )
                    })
                    .when(s.impact_count > 0, |d2| {
                        d2.child(
                            div()
                                .px(px(4.5))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(c(0x441616))
                                .opacity(0.92)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(0xff948e))
                                .child(format!("{}⚡", s.impact_count)),
                        )
                    })
                })
                .when(has_local, |d| {
                    d.child(
                        div()
                            .px(px(4.5))
                            .py(px(1.5))
                            .rounded(px(4.0))
                            .bg(c(0x141413))
                            .opacity(0.88)
                            .text_size(px(9.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(ACCENT_INK))
                            .child("P"),
                    )
                }),
        );

        if let Some(hover) = active_hover {
            let pct = (hover.frac * 100.0).round() as u32;
            let loaded_n = sprite.map_or(0, |s| s.loaded);
            let total_n = sprite.map_or(20, |s| s.frames.len());
            let badge_text = if sprite_loading && loaded_n == 0 {
                "Loading preview…".to_owned()
            } else {
                let time_part = if let Some(dur) = hover.duration_s {
                    let at = f64::from(hover.frac) * dur;
                    format!("{} · {pct}%", fmt_duration(Some(at)))
                } else {
                    format!("{pct}%")
                };
                if sprite_loading && loaded_n < total_n {
                    format!("{time_part} ({loaded_n}/{total_n})")
                } else {
                    time_part
                }
            };
            thumb_box = thumb_box
                .child(
                    div()
                        .absolute()
                        .right(px(5.0))
                        .bottom(px(8.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(c(0x121210))
                        .border_1()
                        .border_color(c(BORDER_SUBTLE))
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(WHITE))
                        .child(badge_text),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(0.0))
                        .right(px(0.0))
                        .bottom(px(0.0))
                        .h(px(3.0))
                        .bg(c(0x282826))
                        .child(
                            div()
                                .h_full()
                                .w(relative(hover.frac.clamp(0.02, 1.0)))
                                .bg(c(ACCENT_INK)),
                        ),
                );
        } else if clip.duration_s.is_some_and(|d| d > 0.0) {
            thumb_box = thumb_box.child(
                div()
                    .absolute()
                    .right(px(5.0))
                    .bottom(px(5.0))
                    .px(px(5.0))
                    .py(px(1.5))
                    .rounded(px(4.0))
                    .bg(c(0x10100f))
                    .opacity(0.84)
                    .text_size(px(9.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(0xf3f2ed))
                    .child(fmt_duration(clip.duration_s)),
            );
        }

        let mut tags_row = div().flex().items_center().gap(px(3.0));
        for t in clip_tags.iter().take(2) {
            tags_row = tags_row.child(
                div()
                    .px(px(4.0))
                    .py(px(0.5))
                    .rounded(px(4.0))
                    .bg(c(0x1d2936))
                    .text_size(px(9.0))
                    .text_color(c(ACCENT_INK))
                    .child(format!("#{t}")),
            );
        }

        let card = div()
            .id(("clip", idx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_clip(cid, cx);
            }))
            .w(px(252.0))
            .rounded(px(8.0))
            .overflow_hidden()
            .bg(c(BG_PANEL))
            .border_1()
            .border_color(if is_checked || is_inspected {
                c(BORDER_ACCENT)
            } else {
                c(BORDER_SUBTLE)
            })
            .hover(|s| s.bg(c(BG_ELEVATED)))
            .cursor_pointer()
            .flex()
            .flex_col()
            .child(thumb_box)
            .when_some(clip_summary, |d, s| {
                let (matched, _) = lens_filter.evaluate_summary(s);
                let mut match_strip = div().w_full().h(px(3.0)).flex().gap(px(1.0));
                for hit in matched {
                    match_strip = match_strip.child(div().flex_1().h_full().bg(c(if hit {
                        0x3b9a6d
                    } else {
                        0x222220
                    })));
                }
                let mut motion_strip = div().w_full().h(px(2.0)).flex().gap(px(1.0));
                if !s.shake_strip.is_empty() {
                    for (bi, &sh) in s.shake_strip.iter().enumerate() {
                        let mo = s.motion_strip.get(bi).copied().unwrap_or(0);
                        let art = s.artifact_strip.get(bi).copied().unwrap_or(0);
                        let dig = s.digital_strip.get(bi).copied().unwrap_or(0);
                        let an = s.analog_strip.get(bi).copied().unwrap_or(0);
                        let act = s.activity_strip.get(bi).copied().unwrap_or(0);
                        let col = if sh >= 42 {
                            0xe05252
                        } else if art >= 35 {
                            if dig > an { 0xf29f4b } else { 0xe879c2 }
                        } else if mo >= 14 {
                            0x9364e8
                        } else if act >= 22 {
                            0x37a794
                        } else {
                            0x1c1c1a
                        };
                        motion_strip = motion_strip.child(div().flex_1().h_full().bg(c(col)));
                    }
                }
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .bg(c(0x10100f))
                        .child(match_strip)
                        .when(!s.shake_strip.is_empty(), |d2| d2.child(motion_strip)),
                )
            })
            .child(
                div()
                    .px(px(8.0))
                    .py(px(5.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c(INK_PRIMARY))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(file_name(&clip.primary).to_owned()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(c(INK_TERTIARY))
                                    .whitespace_nowrap()
                                    .child(clip.device.clone().unwrap_or_default()),
                            ),
                    )
                    .when(clip_summary.is_some() || !clip_tags.is_empty(), |d| {
                        let metrics_str = clip_summary.map(|s| {
                            let f_pct = (s.mean_sharpness * 100.0).round() as u32;
                            let e_pct = (s.mean_exposure * 100.0).round() as u32;
                            let m_pct = (s.mean_motion * 100.0).round() as u32;
                            let sh_pct =
                                (s.max_shake.max(1.0 - s.mean_stability) * 100.0).round() as u32;
                            let sc_part = s
                                .mean_activity
                                .map(|a| (a * 100.0).round() as u32)
                                .filter(|&a| a >= 22)
                                .map(|a| format!(" · Sc{a}"))
                                .unwrap_or_default();
                            let z_part = s
                                .max_zoom
                                .filter(|&z| z >= 1.18)
                                .map(|z| format!(" · Z{z:.1}×"))
                                .unwrap_or_default();
                            let art_part = s
                                .mean_artifacts
                                .map(|a| (a * 100.0).round() as u32)
                                .filter(|&a| a >= 15)
                                .map(|a| format!(" · A{a}"))
                                .unwrap_or_default();
                            format!("F{f_pct} · E{e_pct} · M{m_pct} · S{sh_pct}{sc_part}{z_part}{art_part}")
                        });
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(4.0))
                                .when_some(metrics_str, |d2, m| {
                                    d2.child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .text_size(px(9.5))
                                            .text_color(c(INK_TERTIARY))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .child(m),
                                    )
                                })
                                .when(!clip_tags.is_empty(), |d2| d2.child(tags_row)),
                        )
                    }),
            );

        grid = grid.child(card);
    }

    let center = div()
        .flex_1()
        .h_full()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .overflow_hidden()
        .child(search_bar)
        .child(action_bar)
        .child(grid);

    // Right inspector for focused clip (shows 0..N project tags with add/remove)
    let inspector = app.selected_clip.and_then(|cid| {
        let clip = clips_by_id.get(&cid)?;
        let orig = clip.primary.clone();
        let local_entry = app.local_proxies.iter().find(|p| p.content == Some(cid));
        let recipe = app.proxy_recipe.clone();
        let clip_tags = snap.tags.tags_of(cid);

        let mut tags_block = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(section_label(format!("Projects ({})", clip_tags.len())));
        if clip_tags.is_empty() {
            tags_block = tags_block.child(
                div()
                    .text_size(px(11.5))
                    .text_color(c(INK_TERTIARY))
                    .child("Untagged — select this clip or type a project tag below to add it to 1 or more projects."),
            );
        } else {
            let mut row = div().flex().flex_wrap().gap(px(4.0));
            for (tidx, t) in clip_tags.iter().enumerate() {
                let rm = t.clone();
                row = row.child(
                    chip_button(("insp-rm-tag", tidx), format!("#{t} ×"), true).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.mutate_tags(vec![cid], Vec::new(), vec![rm.clone()], cx);
                        }),
                    ),
                );
            }
            tags_block = tags_block.child(row);
        }

        // Quick-add buttons for other existing projects this clip isn't in yet
        let other_projects: Vec<String> = snap
            .tags
            .tags
            .iter()
            .filter(|t| !clip_tags.iter().any(|ct| ct == &t.tag))
            .take(5)
            .map(|t| t.tag.clone())
            .collect();
        if !other_projects.is_empty() {
            let mut add_row = div().flex().flex_wrap().gap(px(4.0));
            for (oidx, proj) in other_projects.into_iter().enumerate() {
                let p_add = proj.clone();
                add_row = add_row.child(
                    chip_button(("insp-add-tag", oidx), format!("+ {proj}"), false).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.mutate_tags(vec![cid], vec![p_add.clone()], Vec::new(), cx);
                        }),
                    ),
                );
            }
            tags_block = tags_block.child(add_row);
        }

        let insp_dur = clip.duration_s;
        let active_preview = app.preview_player.as_ref().filter(|p| p.cid == cid);
        let is_playing = active_preview.is_some_and(|p| p.player.is_some() && !p.paused);
        let is_loading_preview = active_preview.is_some_and(|p| p.loading);
        let is_muted = active_preview.is_some_and(|p| p.muted);
        let insp_sprite = app.sprites.get(&cid).and_then(Option::as_ref);
        let scrub_frac = app.inspector_scrub_frac;
        let play_frac = active_preview
            .and_then(|p| insp_dur.filter(|&d| d > 0.0).map(|d| (p.position_s / d) as f32))
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        let timeline_frac = scrub_frac.unwrap_or(play_frac);

        // Priority for inspector viewport: hovered scrub frame (when paused) > live decoded
        // video frame > static clip poster.
        let insp_frame = if is_playing {
            active_preview
                .and_then(|p| p.frame.clone())
                .or_else(|| app.thumbs.get(&cid).and_then(Option::as_ref).cloned())
        } else {
            scrub_frac
                .and_then(|f| insp_sprite.and_then(|s| s.frame_at(f)))
                .or_else(|| active_preview.and_then(|p| p.frame.clone()))
                .or_else(|| app.thumbs.get(&cid).and_then(Option::as_ref).cloned())
        };

        let status_badge = if is_loading_preview {
            Some("Buffering…".to_owned())
        } else if let Some(p) = active_preview {
            Some(if is_playing {
                p.source_label.to_owned()
            } else {
                format!("Paused · {}", p.source_label)
            })
        } else if let Some(f) = scrub_frac {
            let pct = (f * 100.0).round() as u32;
            Some(format!("Scrub · {pct}%"))
        } else {
            insp_sprite.map(|s| format!("Hover to scrub ({}/{}f)", s.loaded, s.frames.len()))
        };

        let mut preview_viewport = div()
            .id("insp-preview-viewport")
            .relative()
            .w_full()
            .h(px(144.0))
            .rounded(px(7.0))
            .overflow_hidden()
            .bg(c(0x0f0f0e))
            .border_1()
            .border_color(c(BORDER_SUBTLE))
            .cursor_pointer()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.set_inspector_hover(*hovered, cx);
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                this.update_inspector_hover_x(BoundsKey::InspectorPreview, ev.position.x, cx);
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_preview_play(cid, insp_dur, cx);
            }))
            .child(BoundsCapture::new(
                app.thumb_bounds.clone(),
                BoundsKey::InspectorPreview,
            ));

        if let Some(frame_img) = insp_frame {
            preview_viewport = preview_viewport.child(
                img(frame_img)
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Contain),
            );
        } else {
            preview_viewport = preview_viewport.child(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(c(INK_TERTIARY))
                    .child("Click to play preview"),
            );
        }

        if let Some(badge) = status_badge {
            preview_viewport = preview_viewport.child(
                div()
                    .absolute()
                    .left(px(6.0))
                    .bottom(px(6.0))
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(c(0x141412))
                    .border_1()
                    .border_color(c(BORDER_SUBTLE))
                    .text_size(px(10.0))
                    .text_color(c(INK_PRIMARY))
                    .child(badge),
            );
        }

        let current_time_s = if let Some(f) = scrub_frac {
            insp_dur.map(|d| f64::from(f) * d)
        } else {
            active_preview.map(|p| p.position_s)
        };

        let timeline_bar = div()
            .id("insp-timeline")
            .relative()
            .w_full()
            .h(px(14.0))
            .flex()
            .items_center()
            .cursor_pointer()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.set_inspector_hover(*hovered, cx);
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                this.update_inspector_hover_x(BoundsKey::InspectorTimeline, ev.position.x, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.seek_preview_click(cid, ev.position.x, insp_dur, cx);
                }),
            )
            .child(BoundsCapture::new(
                app.thumb_bounds.clone(),
                BoundsKey::InspectorTimeline,
            ))
            .child(
                div()
                    .w_full()
                    .h(px(5.0))
                    .rounded(px(999.0))
                    .bg(c(BG_ELEVATED))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative(timeline_frac.clamp(0.0, 1.0)))
                            .bg(c(ACCENT_INK)),
                    ),
            );

        let preview_error = active_preview.and_then(|p| p.error.clone());
        let full_analysis = app.clip_analyses.get(&cid).and_then(Option::as_ref);
        let summary_analysis = snap.analysis.of(cid);
        let analyzing_now = app.analysis_in_flight.contains(&cid);
        let host_can_analyze =
            snap.analysis.mode == "host" || snap.analysis.mode == "both";

        let quality_section = if let Some(analysis) = full_analysis {
            let moments = lens_filter.extract_moments(analysis);
            let mut sel_lane = div()
                .w_full()
                .h(px(8.0))
                .rounded(px(3.0))
                .overflow_hidden()
                .flex()
                .gap(px(1.0))
                .bg(c(0x1b1b19));
            let mut focus_lane = div()
                .w_full()
                .h(px(14.0))
                .flex()
                .items_end()
                .gap(px(1.0))
                .bg(c(0x1b1b19));
            let mut exp_lane = div()
                .w_full()
                .h(px(14.0))
                .flex()
                .items_end()
                .gap(px(1.0))
                .bg(c(0x1b1b19));
            let mut motion_lane = div()
                .w_full()
                .h(px(14.0))
                .flex()
                .items_end()
                .gap(px(1.0))
                .bg(c(0x1b1b19));
            let mut shake_lane = div()
                .w_full()
                .h(px(14.0))
                .flex()
                .items_end()
                .gap(px(1.0))
                .bg(c(0x1b1b19));
            let has_dynamics = analysis.segments.iter().any(|s| s.dynamics.is_some());
            let mut scene_lane = div()
                .w_full()
                .h(px(14.0))
                .flex()
                .items_end()
                .gap(px(1.0))
                .bg(c(0x1b1b19));
            let has_artifacts = analysis.segments.iter().any(|s| s.artifacts.is_some());
            let mut art_lane = div()
                .w_full()
                .h(px(14.0))
                .flex()
                .items_end()
                .gap(px(1.0))
                .bg(c(0x1b1b19));
            let has_zoom = analysis.segments.iter().any(|s| s.zoom_level.is_some());
            let zoom_scale_max = analysis.zoom_max.unwrap_or(2.0).max(2.0);
            let mut zoom_lane = div()
                .w_full()
                .h(px(14.0))
                .flex()
                .items_end()
                .gap(px(1.0))
                .bg(c(0x1b1b19));

            for (sidx, seg) in analysis.segments.iter().enumerate() {
                let start_s = seg.start_s;
                let hit = lens_filter.matches_segment(seg);
                let conf = seg.confidence.unwrap_or_default();
                let low_valid = seg.valid_fraction.is_some_and(|v| v < 0.20);
                let mut scell = div()
                    .id(("insp-qseg", sidx))
                    .flex_1()
                    .h_full()
                    .bg(c(if hit { 0x3b9a6d } else { 0x262624 }))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.jump_preview_to_time(cid, start_s, insp_dur, cx);
                    }));
                if seg.impact {
                    scell = scell.border_b_2().border_color(c(0xff3b30));
                }
                if seg.scene_cut {
                    scell = scell.border_l_1().border_color(c(WHITE));
                }
                sel_lane = sel_lane.child(scell);

                let f_h = (seg.sharpness.clamp(0.08, 1.0) * 14.0).round();
                let f_col = if low_valid || conf.sharpness < 0.20 {
                    0x2e4b56
                } else {
                    0x38a9d4
                };
                focus_lane = focus_lane.child(
                    div()
                        .id(("insp-fseg", sidx))
                        .flex_1()
                        .h_full()
                        .flex()
                        .items_end()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.jump_preview_to_time(cid, start_s, insp_dur, cx);
                        }))
                        .child(div().w_full().h(px(f_h)).bg(c(f_col))),
                );

                let e_h = (seg.exposure.clamp(0.08, 1.0) * 14.0).round();
                let clipped = seg.highlight_clip > 0.22 || seg.shadow_clip > 0.35;
                let e_col = if low_valid || conf.exposure < 0.20 {
                    0x54482e
                } else if clipped {
                    0xe05252
                } else {
                    0xd49a35
                };
                exp_lane = exp_lane.child(
                    div()
                        .id(("insp-eseg", sidx))
                        .flex_1()
                        .h_full()
                        .flex()
                        .items_end()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.jump_preview_to_time(cid, start_s, insp_dur, cx);
                        }))
                        .child(div().w_full().h(px(e_h)).bg(c(e_col))),
                );

                let m_h = (seg.motion.clamp(0.06, 1.0) * 14.0).round();
                let m_col = if low_valid || conf.motion < 0.20 {
                    0x44355e
                } else {
                    0x9364e8
                };
                motion_lane = motion_lane.child(
                    div()
                        .id(("insp-mseg", sidx))
                        .flex_1()
                        .h_full()
                        .flex()
                        .items_end()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.jump_preview_to_time(cid, start_s, insp_dur, cx);
                        }))
                        .child(div().w_full().h(px(m_h)).bg(c(m_col))),
                );

                let sh_val = if seg.shake > 0.0 || seg.motion > 0.0 || seg.confidence.is_some() {
                    seg.shake
                } else {
                    1.0 - seg.stability
                };
                let sh_h = (sh_val.clamp(0.06, 1.0) * 14.0).round();
                let sh_col = if seg.impact {
                    0xff3b30
                } else if low_valid || conf.shake < 0.20 {
                    0x573331
                } else {
                    0xd95750
                };
                shake_lane = shake_lane.child(
                    div()
                        .id(("insp-shseg", sidx))
                        .flex_1()
                        .h_full()
                        .flex()
                        .items_end()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.jump_preview_to_time(cid, start_s, insp_dur, cx);
                        }))
                        .child(div().w_full().h(px(sh_h)).bg(c(sh_col))),
                );

                if has_dynamics {
                    let act_val = seg.dynamics.as_ref().map_or(0.0, |d| d.activity);
                    let act_h = (act_val.clamp(0.06, 1.0) * 14.0).round();
                    let act_col = match seg
                        .dynamics
                        .as_ref()
                        .map_or(tapelib_core::analysis::ActivityKind::Static, |d| {
                            d.activity_kind
                        }) {
                        tapelib_core::analysis::ActivityKind::Subject => 0xe6a23c,
                        tapelib_core::analysis::ActivityKind::Mixed => 0x6ec49c,
                        tapelib_core::analysis::ActivityKind::Ambient
                        | tapelib_core::analysis::ActivityKind::Static => 0x37a794,
                    };
                    scene_lane = scene_lane.child(
                        div()
                            .id(("insp-scseg", sidx))
                            .flex_1()
                            .h_full()
                            .flex()
                            .items_end()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_preview_to_time(cid, start_s, insp_dur, cx);
                            }))
                            .child(div().w_full().h(px(act_h)).bg(c(act_col))),
                    );
                }

                if has_artifacts {
                    let a_val = seg.artifacts.unwrap_or(0.0);
                    let a_h = (a_val.clamp(0.06, 1.0) * 14.0).round();
                    let a_col = if seg.digital_artifacts.unwrap_or(0.0)
                        > seg.analog_artifacts.unwrap_or(0.0)
                    {
                        0xf29f4b
                    } else {
                        0xe879c2
                    };
                    art_lane = art_lane.child(
                        div()
                            .id(("insp-aseg", sidx))
                            .flex_1()
                            .h_full()
                            .flex()
                            .items_end()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_preview_to_time(cid, start_s, insp_dur, cx);
                            }))
                            .child(div().w_full().h(px(a_h)).bg(c(a_col))),
                    );
                }

                if has_zoom {
                    let zl = seg.zoom_level.unwrap_or(1.0).max(1.0);
                    let norm_z = (zl.log2() / zoom_scale_max.log2()).clamp(0.0, 1.0);
                    let z_h = (2.0 + norm_z * 12.0).round();
                    let z_col = if seg.zoom_level.is_none()
                        || seg.zoom_confidence.unwrap_or(1.0) < 0.25
                    {
                        0x264440
                    } else {
                        0x3ab8a5
                    };
                    zoom_lane = zoom_lane.child(
                        div()
                            .id(("insp-zseg", sidx))
                            .flex_1()
                            .h_full()
                            .flex()
                            .items_end()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_preview_to_time(cid, start_s, insp_dur, cx);
                            }))
                            .child(div().w_full().h(px(z_h)).bg(c(z_col))),
                    );
                }
            }

            let lane_row = |lbl: &'static str, col: u32, lane: gpui::Div| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w(px(52.0))
                            .flex_shrink_0()
                            .text_size(px(9.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(col))
                            .child(lbl),
                    )
                    .child(div().flex_1().child(lane))
            };

            let mut moment_row = div().flex().flex_wrap().gap(px(4.0));
            for (midx, m) in moments.iter().take(6).enumerate() {
                let t = m.start_s;
                let label = format!(
                    "▶ {}–{}{}",
                    fmt_duration(Some(m.start_s)),
                    fmt_duration(Some(m.end_s)),
                    if m.has_impact { " ⚡" } else { "" }
                );
                moment_row = moment_row.child(
                    chip_button(("insp-moment", midx), label, false).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.jump_preview_to_time(cid, t, insp_dur, cx);
                        },
                    )),
                );
            }

            let sharp_pct = (analysis.mean_sharpness * 100.0).round() as u32;
            let exp_pct = (analysis.mean_exposure * 100.0).round() as u32;
            let mot_pct = (analysis.mean_motion * 100.0).round() as u32;
            let sh_pct =
                (analysis.max_shake.max(1.0 - analysis.mean_stability) * 100.0).round() as u32;
            let art_summary = analysis
                .mean_artifacts
                .map(|a| {
                    let mean_a = (a * 100.0).round() as u32;
                    let peak_a = (analysis.max_artifacts.unwrap_or(a) * 100.0).round() as u32;
                    let an = (analysis.mean_analog_artifacts.unwrap_or(0.0) * 100.0).round() as u32;
                    let dig =
                        (analysis.mean_digital_artifacts.unwrap_or(0.0) * 100.0).round() as u32;
                    if mean_a >= 5 || peak_a >= 15 {
                        format!(" · Art {mean_a}% (pk {peak_a}%, A {an}%/D {dig}%)")
                    } else {
                        format!(" · Art {mean_a}%")
                    }
                })
                .unwrap_or_default();
            let scene_summary = if has_dynamics {
                let mut act_sum = 0.0_f32;
                let mut act_n = 0u32;
                for s in &analysis.segments {
                    if let Some(d) = s.dynamics.as_ref() {
                        act_sum += d.activity;
                        act_n += 1;
                    }
                }
                if act_n > 0 {
                    let pct = ((act_sum / act_n as f32) * 100.0).round() as u32;
                    format!(" · Scene {pct}%")
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            let zoom_summary = analysis
                .zoom_change
                .filter(|&zc| zc >= 1.15)
                .map(|zc| format!(" · Zoom {zc:.1}×"))
                .unwrap_or_default();

            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(c(BG_ELEVATED))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(0x7be0ad))
                                .child(format!(
                                    "{active_lens_label}: {} moment(s)",
                                    moments.len()
                                )),
                        )
                        .when(host_can_analyze && !analyzing_now, |d| {
                            d.child(
                                chip_button(
                                    "insp-reanalyze",
                                    if analysis.version
                                        < tapelib_core::analysis::CLIP_QUALITY_VERSION
                                    {
                                        "Upgrade v6"
                                    } else {
                                        "Re-analyze"
                                    },
                                    false,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.run_clip_analysis(cid, true, cx);
                                })),
                            )
                        }),
                )
                .child(lane_row("SELECTS", 0x7be0ad, sel_lane))
                .child(lane_row("FOCUS", 0x67c5e8, focus_lane))
                .child(lane_row("EXPOS", 0xeab55a, exp_lane))
                .child(lane_row("MOTION", 0xb58ef5, motion_lane))
                .child(lane_row("SHAKE", 0xf07b75, shake_lane))
                .when(has_dynamics, |d| d.child(lane_row("SCENE", 0x6ad3b3, scene_lane)))
                .when(has_artifacts, |d| {
                    d.child(lane_row("ARTIFACTS", 0xe879c2, art_lane))
                })
                .when(has_zoom, |d| d.child(lane_row("ZOOM", 0x5cd4c0, zoom_lane)))
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(c(INK_SECONDARY))
                        .child(format!(
                            "Focus {sharp_pct}% · Exp {exp_pct}% · Motion {mot_pct}% · Peak Shake {sh_pct}%{scene_summary}{art_summary}{zoom_summary}"
                        )),
                )
                .when(!moments.is_empty(), |d| d.child(moment_row))
                .into_any_element()
        } else if let Some(sum) = summary_analysis {
            div()
                .text_size(px(11.0))
                .text_color(c(INK_SECONDARY))
                .child(format!("Loading granular metrics ({})…", sum.summary))
                .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(c(INK_TERTIARY))
                        .child(if analyzing_now {
                            "Analyzing clip metrics…".to_owned()
                        } else if snap.analysis.mode == "worker" {
                            "Waiting for worker analysis…".to_owned()
                        } else if snap.analysis.mode == "off" {
                            "Clip analysis disabled".to_owned()
                        } else {
                            "Not analyzed yet".to_owned()
                        }),
                )
                .when(host_can_analyze && !analyzing_now, |d| {
                    d.child(
                        chip_button("insp-analyze-now", "Analyze", false).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.run_clip_analysis(cid, false, cx);
                            },
                        )),
                    )
                })
                .into_any_element()
        };

        let preview_panel = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(preview_viewport)
            .child(timeline_bar)
            .child(quality_section)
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
                            .gap(px(4.0))
                            .child(
                                chip_button(
                                    "insp-play-btn",
                                    if is_loading_preview {
                                        "…"
                                    } else if is_playing {
                                        "Pause"
                                    } else {
                                        "Play"
                                    },
                                    is_playing,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_preview_play(cid, insp_dur, cx);
                                })),
                            )
                            .when(active_preview.is_some(), |d| {
                                d.child(
                                    chip_button(
                                        "insp-mute-btn",
                                        if is_muted { "Muted" } else { "Audio" },
                                        !is_muted,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_preview_mute(cx);
                                    })),
                                )
                                .child(
                                    chip_button("insp-stop-btn", "Stop", false).on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.stop_preview(cx);
                                        }),
                                    ),
                                )
                            })
                            .child(
                                chip_button("insp-open-web", "Web", false).on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.open_clip_in_web(cid, cx);
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(c(INK_SECONDARY))
                            .child(format!(
                                "{} / {}",
                                fmt_duration(current_time_s.or(Some(0.0))),
                                fmt_duration(insp_dur)
                            )),
                    ),
            )
            .when_some(preview_error, |d, err| {
                d.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(c(0xe07070))
                        .child(format!("Preview error: {err}")),
                )
            });

        let mut p = div()
            .id("insp-scroll")
            .w(px(300.0))
            .h_full()
            .overflow_y_scroll()
            .bg(c(BG_PANEL))
            .border_1()
            .border_color(c(BORDER_SUBTLE))
            .rounded(px(10.0))
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(section_label("Clip Inspector"))
            .child(preview_panel)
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
                    .child(format!(
                        "Recorded: {}",
                        clip.time.map_or_else(
                            || "Unknown".into(),
                            |t| t.strftime("%d.%m.%Y %H:%M").to_string()
                        )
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
            )
            .child(tags_block);

        // Field Candidates & Proposals (unified with Web Review inspector)
        let clip_fields = app.clip_fields.get(&cid);
        let clip_proposals = app
            .clip_proposals
            .get(&cid)
            .map_or(&[][..], Vec::as_slice);
        if clip_fields.is_some() || !clip_proposals.is_empty() {
            let mut fp_card = div()
                .p(px(10.0))
                .rounded(px(7.0))
                .bg(c(BG_ELEVATED))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(section_label("Field Candidates & Proposals"));
            if let Some(cf) = clip_fields {
                if !cf.capture_time.candidates.is_empty() {
                    let chosen = cf
                        .capture_time
                        .effective_value()
                        .map_or("—", String::as_str);
                    fp_card = fp_card.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(c(INK_SECONDARY))
                            .child(format!(
                                "Time: {chosen} ({} candidate(s))",
                                cf.capture_time.candidates.len()
                            )),
                    );
                }
                for conflict in &cf.capture_time.conflicts {
                    fp_card = fp_card.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(c(0xeab55a))
                            .child(format!("Conflict: {}", conflict.reason)),
                    );
                }
                if let Some(loc) = cf.location.effective_value() {
                    fp_card = fp_card.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(c(INK_SECONDARY))
                            .child(format!(
                                "GPS: {:.5}, {:.5} ({} candidate(s))",
                                loc.lat,
                                loc.lon,
                                cf.location.candidates.len()
                            )),
                    );
                }
                if let Some(proj) = cf.project.effective_value() {
                    fp_card = fp_card.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(c(INK_SECONDARY))
                            .child(format!("Project: {proj}")),
                    );
                }
            }
            for (pidx, prop) in clip_proposals.iter().take(6).enumerate() {
                let pid_acc = prop.id.clone();
                let pid_rej = prop.id.clone();
                let is_pending = prop.status == ProposalStatus::Pending;
                let status_lbl = match prop.status {
                    ProposalStatus::Pending => "pending",
                    ProposalStatus::Accepted => "accepted",
                    ProposalStatus::Rejected => "rejected",
                    ProposalStatus::Superseded => "superseded",
                };
                fp_card = fp_card.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(4.0))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(c(INK_PRIMARY))
                                .child(format!(
                                    "{} · {:.0}% ({status_lbl})",
                                    prop.kind,
                                    prop.confidence * 100.0
                                )),
                        )
                        .when(is_pending, |d| {
                            d.child(
                                div()
                                    .flex()
                                    .gap(px(4.0))
                                    .child(
                                        chip_button(("prop-acc", pidx), "Accept", true).on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.accept_proposal(cid, pid_acc.clone(), cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        chip_button(("prop-rej", pidx), "Reject", false).on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.reject_proposal(cid, pid_rej.clone(), cx);
                                            }),
                                        ),
                                    ),
                            )
                        }),
                );
            }
            p = p.child(fp_card);
        }

        // Workbench parity cards: Chapters & Select In/Out, Markers, Transcript, Visually Similar
        let wb = app.clip_workbench.get(&cid);
        let clip_dur = clip.duration_s;

        // 1. Scene Chapters & In/Out Select Reel controls
        {
            let cur_in = app.mark_in_s.unwrap_or(0.0);
            let cur_out = app.mark_out_s.or(clip_dur).unwrap_or(cur_in + 5.0);
            let orig_label = orig.clone();
            let mut ch_card = div()
                .p(px(10.0))
                .rounded(px(7.0))
                .bg(c(BG_ELEVATED))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(section_label("Chapters & Selects"))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(4.0))
                        .child(
                            chip_button(
                                "insp-mark-in",
                                match app.mark_in_s {
                                    Some(t) => format!("In {t:.1}s"),
                                    None => "Mark In".to_owned(),
                                },
                                app.mark_in_s.is_some(),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_mark_in(cid, clip_dur, cx);
                            })),
                        )
                        .child(
                            chip_button(
                                "insp-mark-out",
                                match app.mark_out_s {
                                    Some(t) => format!("Out {t:.1}s"),
                                    None => "Mark Out".to_owned(),
                                },
                                app.mark_out_s.is_some(),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_mark_out(cid, clip_dur, cx);
                            })),
                        )
                        .child(
                            chip_button("insp-add-select", "+ Select Reel", true)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.add_range_to_select(
                                        cid,
                                        cur_in,
                                        cur_out,
                                        orig_label.clone(),
                                        cx,
                                    );
                                })),
                        ),
                );
            if let Some(wb) = wb
                && !wb.chapters.is_empty()
            {
                for (cidx, ch) in wb.chapters.iter().take(8).enumerate() {
                    let st_s = ch.start_s;
                    let en_s = ch.end_s;
                    let ch_lbl = ch.label.clone();
                    ch_card = ch_card.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(4.0))
                            .child(
                                chip_button(
                                    ("insp-ch", cidx),
                                    format!(
                                        "{:.1}s–{:.1}s · {}",
                                        ch.start_s, ch.end_s, ch.camera_mode
                                    ),
                                    false,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.seek_preview_to_s(cid, st_s, clip_dur, cx);
                                })),
                            )
                            .child(
                                chip_button(("insp-ch-sel", cidx), "+Reel", false).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.add_range_to_select(
                                            cid,
                                            st_s,
                                            en_s,
                                            ch_lbl.clone(),
                                            cx,
                                        );
                                    }),
                                ),
                            ),
                    );
                }
            }
            p = p.child(ch_card);
        }

        // 2. Timecode Markers
        {
            let mut mk_card = div()
                .p(px(10.0))
                .rounded(px(7.0))
                .bg(c(BG_ELEVATED))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(section_label("Timecode Markers"))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(4.0))
                        .child(
                            chip_button("mk-good", "+ Good", false).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.add_quick_marker(cid, clip_dur, "Good", "GREEN", cx);
                                }),
                            ),
                        )
                        .child(
                            chip_button("mk-cut", "+ Cut", false).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.add_quick_marker(cid, clip_dur, "Cut", "BLUE", cx);
                                }),
                            ),
                        )
                        .child(
                            chip_button("mk-fix", "+ Fix", false).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.add_quick_marker(cid, clip_dur, "Fix", "RED", cx);
                                }),
                            ),
                        ),
                );
            if let Some(wb) = wb {
                for (midx, mk) in wb.markers.iter().take(10).enumerate() {
                    let st_s = mk.start_s;
                    let mid = mk.id.clone();
                    mk_card = mk_card.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(4.0))
                            .child(
                                chip_button(
                                    ("insp-mk-jump", midx),
                                    format!("{:.1}s · {}", mk.start_s, mk.label),
                                    false,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.seek_preview_to_s(cid, st_s, clip_dur, cx);
                                })),
                            )
                            .child(
                                chip_button(("insp-mk-del", midx), "×", false).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.delete_marker(cid, mid.clone(), cx);
                                    }),
                                ),
                            ),
                    );
                }
            }
            p = p.child(mk_card);
        }

        // 3. Speech Transcript (Whisper)
        {
            let mut tr_card = div()
                .p(px(10.0))
                .rounded(px(7.0))
                .bg(c(BG_ELEVATED))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(section_label("Transcript (Whisper)"))
                        .child(
                            chip_button("q-whisper", "Queue", false).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.queue_analyzer_for_clip(cid, "speech.whisper", cx);
                                }),
                            ),
                        ),
                );
            if let Some(wb) = wb
                && !wb.transcript.segments.is_empty()
            {
                for (tidx, seg) in wb.transcript.segments.iter().take(12).enumerate() {
                    let st_s = seg.start_s;
                    tr_card = tr_card.child(
                        div()
                            .id(("insp-tr", tidx))
                            .cursor_pointer()
                            .text_size(px(11.0))
                            .text_color(c(INK_SECONDARY))
                            .child(format!("[{:.1}s] {}", seg.start_s, seg.text))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.seek_preview_to_s(cid, st_s, clip_dur, cx);
                            })),
                    );
                }
            } else {
                tr_card = tr_card.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(c(INK_TERTIARY))
                        .child("No transcript yet — click Queue to transcribe on worker."),
                );
            }
            p = p.child(tr_card);
        }

        // 4. Visually Similar Clips (CLIP/SigLIP)
        {
            let mut sim_card = div()
                .p(px(10.0))
                .rounded(px(7.0))
                .bg(c(BG_ELEVATED))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(section_label("Visually Similar"))
                        .child(
                            chip_button("q-visual", "Embed", false).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.queue_analyzer_for_clip(cid, "visual.embed", cx);
                                }),
                            ),
                        ),
                );
            if let Some(wb) = wb
                && !wb.similar.is_empty()
            {
                for (sidx, m) in wb.similar.iter().take(6).enumerate() {
                    let target_cid = m.content_id;
                    let target_name = snap
                        .clips
                        .iter()
                        .find(|x| x.id == target_cid)
                        .map_or_else(|| target_cid.to_string()[..10].to_owned(), |x| x.primary.clone());
                    sim_card = sim_card.child(
                        chip_button(
                            ("insp-sim", sidx),
                            format!("{target_name} · {:.0}% ({:.1}s)", m.score * 100.0, m.time_s),
                            false,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_clip(target_cid, cx);
                        })),
                    );
                }
            } else {
                sim_card = sim_card.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(c(INK_TERTIARY))
                        .child("No visual embeddings yet — click Embed to index on GPU worker."),
                );
            }
            p = p.child(sim_card);
        }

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
                            .text_color(c(ACCENT_INK))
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
        .gap(px(16.0))
        .child(header)
        .child(
            div()
                .flex_1()
                .flex()
                .gap(px(14.0))
                .overflow_hidden()
                .child(left_col)
                .child(center)
                .children(inspector),
        )
        .into_any_element()
}
