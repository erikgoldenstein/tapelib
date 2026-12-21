//! Library view: natural-language search, hierarchical project tags (0..N projects per clip),
//! multi-select clip selection (select all search results, deselect any single clip), and
//! selective local proxy pool generation / project sync.

use std::collections::{HashMap, HashSet};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, StyledImage as _, div, img,
    px,
};
use tapelib_core::id::ContentId;
use tapelib_organize::Clip;
use tapelib_organize::search::{SearchableClip, matches_clip, parse_query};
use tapelib_organize::tags::tag_matches;

use crate::app::{LibraryFilter, NavTab, TapelibApp};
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
            matches_clip(
                &parsed_q,
                &SearchableClip {
                    clip,
                    tags: clip_tags,
                    shoot_name: shoot_name_for.get(&clip.id).map(String::as_str),
                    carrier_label: None,
                    make: None,
                    model: None,
                },
            )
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

    for (idx, clip) in visible_clips.iter().enumerate() {
        let cid = clip.id;
        let is_inspected = app.selected_clip == Some(cid);
        let is_checked = app.selected_clips.contains(&cid);
        let has_local = app.local_proxies.iter().any(|p| p.content == Some(cid));
        let clip_tags = snap.tags.tags_of(cid);

        let thumb_area = if let Some(Some(render_img)) = app.thumbs.get(&cid) {
            div()
                .w_full()
                .h(px(110.0))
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
                .h(px(110.0))
                .rounded(px(6.0))
                .bg(c(0x131312))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .text_color(c(INK_TERTIARY))
                .child(clip.device.clone().unwrap_or_else(|| "Clip".into()))
        };

        let mut tags_row = div().flex().flex_wrap().gap(px(4.0));
        for t in clip_tags.iter().take(3) {
            tags_row = tags_row.child(muted_pill(format!("#{t}")));
        }

        let card = div()
            .id(("clip", idx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected_clip = Some(cid);
                cx.notify();
            }))
            .w(px(222.0))
            .p(px(10.0))
            .rounded(px(9.0))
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
            .gap(px(7.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        chip_button(
                            ("clip-chk", idx),
                            if is_checked {
                                "[x] Selected"
                            } else {
                                "[ ] Select"
                            },
                            is_checked,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_clip_selected(cid, cx);
                        })),
                    )
                    .when(has_local, |d| d.child(muted_pill("Proxy"))),
            )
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
                    .child(
                        clip.time
                            .map_or_else(|| "—".into(), |t| t.strftime("%d.%m.%Y").to_string()),
                    )
                    .child(format!(
                        "{} · {}",
                        fmt_duration(clip.duration_s),
                        fmt_bytes(cid.size)
                    )),
            )
            .when(!clip_tags.is_empty(), |d| d.child(tags_row));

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

        let mut p = div()
            .id("insp-scroll")
            .w(px(285.0))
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
