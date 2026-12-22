//! Local proxy generation (`tapelib-media-gstreamer`) and server proxy checkout.
//!
//! Proxies always carry the `<stem>__vl-<16-hex-blake3>.<ext>` tag (`tapelib_edit::proxy_file_name`)
//! and are indexed in `<out_dir>/manifest.json` so any NLE (Premiere, DaVinci Resolve, Filmcraft,
//! Kdenlive) can cut offline and send `.otio`/`.xml`/`.edl` back for frame-accurate rendering on `g0`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;
use tapelib_edit::Dimensions;
use tapelib_edit::conform::{MediaTarget, conform_fcp7_xml, conform_otio};
use tapelib_io::durable::{create_dir_all_durable, write_durable};
use tapelib_media_gstreamer::proxy;
pub use tapelib_media_gstreamer::proxy::{
    ProxyCodec, ProxyColor, ProxyGop, ProxyScale, ProxySpec, ProxyTarget, RECIPES_VERSION, Recipe,
};
pub use tapelib_media_gstreamer::sysbench::{SystemBenchmark, SystemInfo, TierMeasurement};

use crate::session::{Checkout, CheckoutItem, Session};

/// Runs the quick (~2–4 s) local system benchmark to recommend optimal proxy settings.
pub fn run_system_benchmark() -> anyhow::Result<SystemBenchmark> {
    ensure_gstreamer()?;
    tapelib_media_gstreamer::sysbench::run()
}

static GST_INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();

pub fn ensure_gstreamer() -> anyhow::Result<()> {
    GST_INIT
        .get_or_init(|| tapelib_media_gstreamer::init().map_err(|e| e.to_string()))
        .clone()
        .map_err(|e| anyhow::anyhow!("GStreamer init failed: {e}"))
}

#[derive(Debug, Clone, Copy)]
pub struct RecipeInfo {
    pub name: &'static str,
    pub label: &'static str,
    pub detail: &'static str,
}

/// Curated descriptions of every supported proxy recipe.
pub const RECIPE_CATALOG: &[RecipeInfo] = &[
    RecipeInfo {
        name: "h264-gop12-half",
        label: "H.264 1/2 res (Default)",
        detail: "Small MOV, fast scrub — matches g0 default",
    },
    RecipeInfo {
        name: "h264-gop12-quarter",
        label: "H.264 1/4 res (Travel)",
        detail: "Tiny MOV for laptops and slow links",
    },
    RecipeInfo {
        name: "h264-intra-half",
        label: "H.264 All-Intra 1/2 res",
        detail: "8-bit 4:2:0 MOV · frame-exact reverse scrub",
    },
    RecipeInfo {
        name: "h264-intra-quarter",
        label: "H.264 All-Intra 1/4 res (Laptop)",
        detail: "8-bit 4:2:0 MOV · instant scrub, small files, hardware-friendly H.264",
    },
    RecipeInfo {
        name: "prores-proxy-half",
        label: "ProRes Proxy 1/2 res",
        detail: "10-bit 4:2:2 MOV — native for Resolve / Premiere",
    },
    RecipeInfo {
        name: "prores-proxy-quarter",
        label: "ProRes Proxy 1/4 res",
        detail: "10-bit 4:2:2 MOV, quarter resolution",
    },
    RecipeInfo {
        name: "dnxhr-lb-half",
        label: "DNxHR LB 1/2 res",
        detail: "MXF — Avid / Resolve standard offline codec",
    },
    RecipeInfo {
        name: "dnxhr-lb-quarter",
        label: "DNxHR LB 1/4 res",
        detail: "MXF, quarter resolution",
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyProgress {
    pub done: usize,
    pub total: usize,
    pub current: String,
    pub stage: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedProxy {
    pub content: ContentId,
    pub original: String,
    pub recipe: String,
    pub file_name: String,
    pub proxy_path: PathBuf,
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    pub uploaded_to_server: bool,
    pub upload_note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckoutReport {
    pub out_dir: PathBuf,
    pub downloaded: usize,
    pub skipped_existing: usize,
    pub missing: Vec<ContentId>,
    pub items: Vec<LocalProxyEntry>,
}

/// A proxy file currently present in a local editing folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalProxyEntry {
    pub content: Option<ContentId>,
    pub original: String,
    pub recipe: String,
    pub file_name: String,
    pub path: PathBuf,
    pub bytes: u64,
    #[serde(default)]
    pub original_width: Option<u32>,
    #[serde(default)]
    pub original_height: Option<u32>,
    #[serde(default)]
    pub proxy_width: Option<u32>,
    #[serde(default)]
    pub proxy_height: Option<u32>,
}

/// Summary of switching an existing editing folder's proxies to a new target quality in place.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxySwitchReport {
    pub out_dir: PathBuf,
    pub target: ProxyTarget,
    pub switched: usize,
    pub unchanged: usize,
    pub missing: Vec<ContentId>,
    pub projects_updated: usize,
    pub transforms_rescaled: usize,
}

fn resolve_for_source(
    src: &Path,
    target: Option<ProxyTarget>,
    fallback_recipe: &Recipe,
) -> (Recipe, Option<tapelib_media_gstreamer::Source>) {
    let info = tapelib_media_gstreamer::discover(src).ok();
    let recipe = match (target, &info) {
        (Some(t), Some(s)) if s.width > 0 && s.height > 0 => {
            t.resolve_recipe(fallback_recipe.spec(), s.width, s.height)
        }
        _ => *fallback_recipe,
    };
    (recipe, info)
}

fn make_checkout_item(
    content: ContentId,
    original: String,
    recipe_name: String,
    file_name: String,
    made: &proxy::Made,
    src_info: Option<&tapelib_media_gstreamer::Source>,
) -> anyhow::Result<CheckoutItem> {
    Ok(CheckoutItem {
        content,
        original,
        recipe: recipe_name,
        file_name,
        made: serde_json::to_value(made)?,
        original_width: (made.source_width > 0)
            .then_some(made.source_width)
            .or_else(|| src_info.map(|s| s.width).filter(|&w| w > 0)),
        original_height: (made.source_height > 0)
            .then_some(made.source_height)
            .or_else(|| src_info.map(|s| s.height).filter(|&h| h > 0)),
        original_fps: src_info
            .map(|s| s.fps)
            .filter(|f| *f > 0.0)
            .or_else(|| (made.fps.1 > 0).then(|| f64::from(made.fps.0) / f64::from(made.fps.1))),
        original_duration_s: src_info.map(|s| s.duration_s).filter(|d| *d > 0.0),
        original_start_tc: None,
        proxy_width: (made.width > 0).then_some(made.width),
        proxy_height: (made.height > 0).then_some(made.height),
    })
}

/// Generates local proxies for local video file(s) into `out_dir`, updating `manifest.json`.
/// When `upload_to_server` is true and `session` is provided, uploads each proxy to `s0`.
pub fn generate_for_local_files(
    session: Option<&Session>,
    sources: &[PathBuf],
    out_dir: &Path,
    recipe_name: &str,
    upload_to_server: bool,
    on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<Vec<GeneratedProxy>> {
    generate_for_local_files_with_target(
        session,
        sources,
        out_dir,
        None,
        recipe_name,
        upload_to_server,
        on_progress,
    )
}

/// Target-aware local proxy generation: when `target` is `Some(Auto540p | Auto720p | Auto1080p)`,
/// deterministically resolves the scale divisor per source file while keeping the codec/GOP/color
/// from `recipe_name`.
pub fn generate_for_local_files_with_target(
    session: Option<&Session>,
    sources: &[PathBuf],
    out_dir: &Path,
    target: Option<ProxyTarget>,
    recipe_name: &str,
    upload_to_server: bool,
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<Vec<GeneratedProxy>> {
    ensure_gstreamer()?;
    let base_recipe = Recipe::find(recipe_name)
        .ok_or_else(|| anyhow::anyhow!("unknown proxy recipe {recipe_name:?}"))?;
    create_dir_all_durable(out_dir)?;

    let mut manifest = load_manifest(out_dir);
    let mut results = Vec::new();
    let total = sources.len();

    for (idx, src) in sources.iter().enumerate() {
        let name = src.file_name().map_or_else(
            || src.display().to_string(),
            |s| s.to_string_lossy().into_owned(),
        );
        on_progress(ProxyProgress {
            done: idx,
            total,
            current: name.clone(),
            stage: "Hashing & inspecting source".into(),
        });

        let digests = tapelib_io::hash_reader(std::fs::File::open(src)?)?;
        let cid = digests.id;
        let (recipe, src_info) = resolve_for_source(src, target, &base_recipe);
        let (_, ext) = recipe.container();
        let file_name = tapelib_edit::proxy_file_name(&name, &cid, ext);
        let out_file = out_dir.join(&file_name);
        let part = out_dir.join(format!(".{file_name}.part"));

        on_progress(ProxyProgress {
            done: idx,
            total,
            current: name.clone(),
            stage: format!("Encoding {}", recipe.name),
        });

        let made = proxy::make(src, &recipe, &cid.to_string(), &part)?;
        std::fs::rename(&part, &out_file)?;

        let mut uploaded = false;
        let mut upload_note = None;
        if upload_to_server && let Some(s) = session {
            on_progress(ProxyProgress {
                done: idx,
                total,
                current: name.clone(),
                stage: "Uploading proxy to server".into(),
            });
            match s.upload_derived(
                cid,
                recipe.name,
                &out_file,
                "proxy",
                RECIPES_VERSION,
                ext,
                serde_json::to_value(&made)?,
                concat!("tapelib-desktop/", env!("CARGO_PKG_VERSION")),
            ) {
                Ok(()) => uploaded = true,
                Err(e) => upload_note = Some(format!("kept locally (server upload skipped: {e})")),
            }
        }

        let item = make_checkout_item(
            cid,
            name.clone(),
            recipe.name.to_owned(),
            file_name.clone(),
            &made,
            src_info.as_ref(),
        )?;
        upsert_manifest_item(&mut manifest, item);

        results.push(GeneratedProxy {
            content: cid,
            original: name,
            recipe: recipe.name.to_owned(),
            file_name,
            proxy_path: out_file,
            bytes: made.bytes,
            width: made.width,
            height: made.height,
            uploaded_to_server: uploaded,
            upload_note,
        });
    }

    save_manifest(out_dir, &manifest)?;
    on_progress(ProxyProgress {
        done: total,
        total,
        current: String::new(),
        stage: "Done".into(),
    });
    Ok(results)
}

/// Downloads an archived original from `s0` to a temporary file, encodes a local proxy into
/// `out_dir`, updates `manifest.json`, and optionally uploads the proxy back to `s0`.
pub fn generate_for_archived_clip(
    session: &Session,
    content: ContentId,
    original_name: &str,
    out_dir: &Path,
    recipe_name: &str,
    upload_to_server: bool,
    on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<GeneratedProxy> {
    generate_for_archived_clip_with_target(
        session,
        content,
        original_name,
        out_dir,
        None,
        recipe_name,
        upload_to_server,
        on_progress,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn generate_for_archived_clip_with_target(
    session: &Session,
    content: ContentId,
    original_name: &str,
    out_dir: &Path,
    target: Option<ProxyTarget>,
    recipe_name: &str,
    upload_to_server: bool,
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<GeneratedProxy> {
    ensure_gstreamer()?;
    let base_recipe = Recipe::find(recipe_name)
        .ok_or_else(|| anyhow::anyhow!("unknown proxy recipe {recipe_name:?}"))?;
    create_dir_all_durable(out_dir)?;

    let display_name = original_name.rsplit('/').next().unwrap_or(original_name);
    on_progress(ProxyProgress {
        done: 0,
        total: 1,
        current: display_name.to_owned(),
        stage: "Downloading original from server".into(),
    });

    let tmp = tempfile::tempdir()?;
    let ext_orig = display_name.rsplit_once('.').map_or("bin", |(_, e)| e);
    let src_tmp = tmp.path().join(format!("source.{ext_orig}"));
    session.download_original(content, &src_tmp)?;

    let (recipe, src_info) = resolve_for_source(&src_tmp, target, &base_recipe);
    let (_, ext) = recipe.container();
    let file_name = tapelib_edit::proxy_file_name(original_name, &content, ext);
    let out_file = out_dir.join(&file_name);
    let part = out_dir.join(format!(".{file_name}.part"));

    on_progress(ProxyProgress {
        done: 0,
        total: 1,
        current: display_name.to_owned(),
        stage: format!("Encoding {}", recipe.name),
    });

    let made = proxy::make(&src_tmp, &recipe, &content.to_string(), &part)?;
    std::fs::rename(&part, &out_file)?;

    let mut uploaded = false;
    let mut upload_note = None;
    if upload_to_server {
        on_progress(ProxyProgress {
            done: 0,
            total: 1,
            current: display_name.to_owned(),
            stage: "Uploading proxy to server".into(),
        });
        match session.upload_derived(
            content,
            recipe.name,
            &out_file,
            "proxy",
            RECIPES_VERSION,
            ext,
            serde_json::to_value(&made)?,
            concat!("tapelib-desktop/", env!("CARGO_PKG_VERSION")),
        ) {
            Ok(()) => uploaded = true,
            Err(e) => upload_note = Some(format!("kept locally (server upload skipped: {e})")),
        }
    }

    let mut manifest = load_manifest(out_dir);
    let item = make_checkout_item(
        content,
        original_name.to_owned(),
        recipe.name.to_owned(),
        file_name.clone(),
        &made,
        src_info.as_ref(),
    )?;
    upsert_manifest_item(&mut manifest, item);
    save_manifest(out_dir, &manifest)?;

    on_progress(ProxyProgress {
        done: 1,
        total: 1,
        current: display_name.to_owned(),
        stage: "Done".into(),
    });

    Ok(GeneratedProxy {
        content,
        original: original_name.to_owned(),
        recipe: recipe.name.to_owned(),
        file_name,
        proxy_path: out_file,
        bytes: made.bytes,
        width: made.width,
        height: made.height,
        uploaded_to_server: uploaded,
        upload_note,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSyncReport {
    pub project: String,
    pub out_dir: PathBuf,
    pub total_clips: usize,
    pub downloaded: usize,
    pub generated: usize,
    pub skipped_existing: usize,
    pub missing: Vec<ContentId>,
}

/// Generates local proxies for an arbitrary selected batch of archived clips (e.g. search
/// selection minus deselected clips, or missing clips of a project), skipping clips that already
/// have a local proxy matching `recipe_name` in `out_dir`.
pub fn generate_for_archived_clips(
    session: &Session,
    clips: &[(ContentId, String)],
    out_dir: &Path,
    recipe_name: &str,
    upload_to_server: bool,
    on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<Vec<GeneratedProxy>> {
    generate_for_archived_clips_with_target(
        session,
        clips,
        out_dir,
        None,
        recipe_name,
        upload_to_server,
        on_progress,
    )
}

pub fn generate_for_archived_clips_with_target(
    session: &Session,
    clips: &[(ContentId, String)],
    out_dir: &Path,
    target: Option<ProxyTarget>,
    recipe_name: &str,
    upload_to_server: bool,
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<Vec<GeneratedProxy>> {
    ensure_gstreamer()?;
    let recipe = Recipe::find(recipe_name)
        .ok_or_else(|| anyhow::anyhow!("unknown proxy recipe {recipe_name:?}"))?;
    create_dir_all_durable(out_dir)?;

    let existing = load_manifest(out_dir);
    let total = clips.len();
    let mut out = Vec::new();
    for (idx, (cid, orig)) in clips.iter().enumerate() {
        let already = existing.items.iter().find(|x| {
            let matches_recipe = match (target, x.original_width, x.original_height) {
                (Some(t), Some(ow), Some(oh)) if ow > 0 && oh > 0 => {
                    x.recipe == t.resolve_recipe(recipe.spec(), ow, oh).name
                }
                _ => x.recipe == recipe.name,
            };
            x.content == *cid && matches_recipe && out_dir.join(&x.file_name).is_file()
        });
        if already.is_some() {
            continue;
        }
        let made = generate_for_archived_clip_with_target(
            session,
            *cid,
            orig,
            out_dir,
            target,
            recipe_name,
            upload_to_server,
            |pp| {
                on_progress(ProxyProgress {
                    done: idx,
                    total,
                    current: pp.current,
                    stage: format!("[{}/{}] {}", idx + 1, total, pp.stage),
                });
            },
        )?;
        out.push(made);
    }
    on_progress(ProxyProgress {
        done: total,
        total,
        current: String::new(),
        stage: "Done".into(),
    });
    Ok(out)
}

/// Loads all proxies needed for a project tag (including inherited child tags) into `out_dir`:
/// downloads any already-built server proxies first, and optionally generates missing ones
/// locally using `recipe_name`.
#[allow(clippy::too_many_arguments)]
pub fn sync_project_proxies(
    session: &Session,
    project: &str,
    clips: &[(ContentId, String)],
    out_dir: &Path,
    recipe_name: &str,
    generate_missing: bool,
    upload_to_server: bool,
    on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<ProjectSyncReport> {
    sync_project_proxies_with_target(
        session,
        project,
        clips,
        out_dir,
        None,
        recipe_name,
        generate_missing,
        upload_to_server,
        on_progress,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn sync_project_proxies_with_target(
    session: &Session,
    project: &str,
    clips: &[(ContentId, String)],
    out_dir: &Path,
    target: Option<ProxyTarget>,
    recipe_name: &str,
    generate_missing: bool,
    upload_to_server: bool,
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<ProjectSyncReport> {
    let contents: Vec<ContentId> = clips.iter().map(|(c, _)| *c).collect();
    let recipes = vec![recipe_name.to_owned()];
    let co = checkout_from_server_with_target(
        session,
        &contents,
        out_dir,
        target,
        &recipes,
        &mut on_progress,
    )?;
    let mut generated = 0usize;
    let mut still_missing = co.missing.clone();

    if generate_missing && !co.missing.is_empty() {
        let missing_clips: Vec<(ContentId, String)> = clips
            .iter()
            .filter(|(c, _)| co.missing.contains(c))
            .cloned()
            .collect();
        let made = generate_for_archived_clips_with_target(
            session,
            &missing_clips,
            out_dir,
            target,
            recipe_name,
            upload_to_server,
            on_progress,
        )?;
        generated = made.len();
        let made_set: std::collections::BTreeSet<ContentId> =
            made.iter().map(|m| m.content).collect();
        still_missing.retain(|c| !made_set.contains(c));
    }

    Ok(ProjectSyncReport {
        project: project.to_owned(),
        out_dir: out_dir.to_path_buf(),
        total_clips: clips.len(),
        downloaded: co.downloaded,
        generated,
        skipped_existing: co.skipped_existing,
        missing: still_missing,
    })
}

/// Checks out server-built proxies for `contents` into `out_dir` (exact same layout as `tape checkout`).
pub fn checkout_from_server(
    session: &Session,
    contents: &[ContentId],
    out_dir: &Path,
    recipes: &[String],
    on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<CheckoutReport> {
    checkout_from_server_with_target(session, contents, out_dir, None, recipes, on_progress)
}

pub fn checkout_from_server_with_target(
    session: &Session,
    contents: &[ContentId],
    out_dir: &Path,
    target: Option<ProxyTarget>,
    recipes: &[String],
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<CheckoutReport> {
    let co = session.checkout_with_target(contents, target, recipes)?;
    create_dir_all_durable(out_dir)?;
    let mut manifest = load_manifest(out_dir);
    let total = co.items.len();
    let mut downloaded = 0usize;
    let mut skipped_existing = 0usize;

    for (idx, item) in co.items.iter().enumerate() {
        let out_file = out_dir.join(&item.file_name);
        let already = manifest
            .items
            .iter()
            .any(|x| x.content == item.content && x.recipe == item.recipe)
            && out_file.exists();
        if already {
            skipped_existing += 1;
            continue;
        }
        on_progress(ProxyProgress {
            done: idx,
            total,
            current: item.file_name.clone(),
            stage: format!("Downloading {}", item.recipe),
        });
        let part = out_dir.join(format!(".{}.part", item.file_name));
        session.download_derived(item.content, &item.recipe, &part)?;
        std::fs::rename(&part, &out_file)?;
        upsert_manifest_item(&mut manifest, item.clone());
        downloaded += 1;
    }

    save_manifest(out_dir, &manifest)?;
    on_progress(ProxyProgress {
        done: total,
        total,
        current: String::new(),
        stage: "Done".into(),
    });

    Ok(CheckoutReport {
        out_dir: out_dir.to_path_buf(),
        downloaded,
        skipped_existing,
        missing: co.missing,
        items: list_local_proxies(out_dir),
    })
}

/// Switches all checked-out proxies in `out_dir` in-place to `target` + `base_spec` (keeping
/// stable Option A `<stem>__vl-<tag>.<ext>` filenames so Resolve/Premiere need zero relinking),
/// updates `manifest.json`, and rescales any `.otio` / FCP7 `.xml` project files listed in
/// `project_files` (or sitting inside `out_dir`) from the old proxy dimensions to the new ones.
#[allow(clippy::too_many_arguments)]
pub fn switch_proxy_quality(
    session: &Session,
    out_dir: &Path,
    target: ProxyTarget,
    base_spec: ProxySpec,
    project_files: &[PathBuf],
    generate_missing: bool,
    upload_to_server: bool,
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<ProxySwitchReport> {
    let old_manifest = load_manifest(out_dir);
    if old_manifest.items.is_empty() {
        return Ok(ProxySwitchReport {
            out_dir: out_dir.to_path_buf(),
            target,
            switched: 0,
            unchanged: 0,
            missing: Vec::new(),
            projects_updated: 0,
            transforms_rescaled: 0,
        });
    }

    let old_by_cid: BTreeMap<ContentId, CheckoutItem> = old_manifest
        .items
        .iter()
        .map(|i| (i.content, i.clone()))
        .collect();
    let contents: Vec<ContentId> = old_manifest.items.iter().map(|i| i.content).collect();
    let base_recipe = base_spec.recipe_name().to_owned();
    let recipes = vec![base_recipe.clone()];

    let co = checkout_from_server_with_target(
        session,
        &contents,
        out_dir,
        Some(target),
        &recipes,
        &mut on_progress,
    )?;

    let mut switched = co.downloaded;
    let unchanged = co.skipped_existing;
    let mut still_missing = co.missing.clone();

    if generate_missing && !still_missing.is_empty() {
        let missing_clips: Vec<(ContentId, String)> = old_manifest
            .items
            .iter()
            .filter(|i| still_missing.contains(&i.content))
            .map(|i| (i.content, i.original.clone()))
            .collect();
        let made = generate_for_archived_clips_with_target(
            session,
            &missing_clips,
            out_dir,
            Some(target),
            &base_recipe,
            upload_to_server,
            on_progress,
        )?;
        switched += made.len();
        let done_set: std::collections::BTreeSet<ContentId> =
            made.iter().map(|m| m.content).collect();
        still_missing.retain(|c| !done_set.contains(c));
    }

    let new_manifest = load_manifest(out_dir);
    let (projects_updated, transforms_rescaled) =
        retarget_projects_after_switch(out_dir, &old_by_cid, &new_manifest, project_files)?;

    Ok(ProxySwitchReport {
        out_dir: out_dir.to_path_buf(),
        target,
        switched,
        unchanged,
        missing: still_missing,
        projects_updated,
        transforms_rescaled,
    })
}

fn item_proxy_dims(item: &CheckoutItem) -> Option<Dimensions> {
    if let (Some(w), Some(h)) = (item.proxy_width, item.proxy_height)
        && w > 0
        && h > 0
    {
        return Some(Dimensions::new(w, h));
    }
    let w = item.made.get("width")?.as_u64()?;
    let h = item.made.get("height")?.as_u64()?;
    let d = Dimensions::new(u32::try_from(w).ok()?, u32::try_from(h).ok()?);
    d.is_valid().then_some(d)
}

fn item_original_dims(item: &CheckoutItem) -> Option<Dimensions> {
    if let (Some(w), Some(h)) = (item.original_width, item.original_height)
        && w > 0
        && h > 0
    {
        return Some(Dimensions::new(w, h));
    }
    let w = item.made.get("source_width")?.as_u64()?;
    let h = item.made.get("source_height")?.as_u64()?;
    let d = Dimensions::new(u32::try_from(w).ok()?, u32::try_from(h).ok()?);
    d.is_valid().then_some(d)
}

fn retarget_projects_after_switch(
    out_dir: &Path,
    old_by_cid: &BTreeMap<ContentId, CheckoutItem>,
    new_manifest: &Checkout,
    explicit_projects: &[PathBuf],
) -> anyhow::Result<(usize, usize)> {
    let mut files: Vec<PathBuf> = explicit_projects.to_vec();
    if let Ok(rd) = std::fs::read_dir(out_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_file()
                && let Some(ext) = p.extension().and_then(|e| e.to_str())
                && (ext.eq_ignore_ascii_case("otio") || ext.eq_ignore_ascii_case("xml"))
                && !files.contains(&p)
            {
                files.push(p);
            }
        }
    }
    if files.is_empty() {
        return Ok((0, 0));
    }

    let by_tag: BTreeMap<String, &CheckoutItem> = new_manifest
        .items
        .iter()
        .map(|i| (tapelib_edit::asset_tag(&i.content), i))
        .collect();

    let resolver = |url: &str| -> Result<MediaTarget, String> {
        let tag = tapelib_edit::tag_of(url)
            .ok_or_else(|| format!("{url}: not a tapelib proxy (no __vl- tag)"))?;
        let new_item = by_tag
            .get(&tag)
            .ok_or_else(|| format!("{url}: tag {tag} not in local manifest"))?;
        let old_item = old_by_cid.get(&new_item.content);
        let new_path = out_dir.join(&new_item.file_name);
        Ok(MediaTarget {
            id: new_item.content,
            target_url: format!("file://{}", new_path.display()),
            original_dims: item_original_dims(new_item)
                .or_else(|| old_item.and_then(item_original_dims)),
            source_dims: old_item.and_then(item_proxy_dims),
            target_dims: item_proxy_dims(new_item),
        })
    };

    let mut projects_updated = 0usize;
    let mut transforms_rescaled = 0usize;
    for path in files {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if ext == "otio" {
            let mut doc = tapelib_edit::otio::load(&path).map_err(anyhow::Error::msg)?;
            let rep = conform_otio(&mut doc, &resolver)
                .map_err(|errs| anyhow::anyhow!("{}: {}", path.display(), errs.join("; ")))?;
            let bytes = serde_json::to_vec_pretty(&doc)?;
            if let (Some(parent), Some(name)) =
                (path.parent(), path.file_name().and_then(|n| n.to_str()))
            {
                write_durable(parent, name, &bytes)?;
            }
            projects_updated += 1;
            transforms_rescaled += rep.transforms_rescaled;
        } else if ext == "xml" {
            let text = std::fs::read_to_string(&path)?;
            let (updated, rep) = conform_fcp7_xml(&text, &resolver)
                .map_err(|errs| anyhow::anyhow!("{}: {}", path.display(), errs.join("; ")))?;
            if let (Some(parent), Some(name)) =
                (path.parent(), path.file_name().and_then(|n| n.to_str()))
            {
                write_durable(parent, name, updated.as_bytes())?;
            }
            projects_updated += 1;
            transforms_rescaled += rep.transforms_rescaled;
        }
    }
    Ok((projects_updated, transforms_rescaled))
}

/// Lists all proxies present in `dir` (combining `manifest.json` metadata with files on disk).
#[must_use]
pub fn list_local_proxies(dir: &Path) -> Vec<LocalProxyEntry> {
    let manifest = load_manifest(dir);
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for item in manifest.items {
        let p = dir.join(&item.file_name);
        if let Ok(meta) = std::fs::metadata(&p) {
            seen.insert(item.file_name.clone());
            let o_dims = item_original_dims(&item);
            let p_dims = item_proxy_dims(&item);
            out.push(LocalProxyEntry {
                content: Some(item.content),
                original: item.original,
                recipe: item.recipe,
                file_name: item.file_name,
                path: p,
                bytes: meta.len(),
                original_width: o_dims.map(|d| d.width),
                original_height: o_dims.map(|d| d.height),
                proxy_width: p_dims.map(|d| d.width),
                proxy_height: p_dims.map(|d| d.height),
            });
        }
    }

    // Also pick up any manually placed `__vl-` proxy files in the folder.
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "manifest.json" || seen.contains(&name) {
                continue;
            }
            if tapelib_edit::tag_of(&name).is_some()
                && let Ok(meta) = ent.metadata()
                && meta.is_file()
            {
                let p_dims = tapelib_edit::proxy_dims_of(&name);
                out.push(LocalProxyEntry {
                    content: None,
                    original: name.clone(),
                    recipe: "local".into(),
                    file_name: name,
                    path: ent.path(),
                    bytes: meta.len(),
                    original_width: None,
                    original_height: None,
                    proxy_width: p_dims.map(|d| d.width),
                    proxy_height: p_dims.map(|d| d.height),
                });
            }
        }
    }

    out.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    out
}

fn load_manifest(dir: &Path) -> Checkout {
    std::fs::read(dir.join("manifest.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Checkout {
            v: 1,
            items: Vec::new(),
            missing: Vec::new(),
        })
}

fn upsert_manifest_item(manifest: &mut Checkout, item: CheckoutItem) {
    let cid = item.content;
    if let Some(existing) = manifest.items.iter_mut().find(|x| x.content == cid) {
        *existing = item;
    } else {
        manifest.items.push(item);
    }
    manifest.missing.retain(|c| *c != cid);
}

fn save_manifest(dir: &Path, manifest: &Checkout) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(manifest).map_err(std::io::Error::other)?;
    write_durable(dir, "manifest.json", &bytes)
}
