//! Local proxy generation (`tapelib-media-gstreamer`) and server proxy checkout.
//!
//! Proxies always carry the `<stem>__vl-<16-hex-blake3>.<ext>` tag (`tapelib_edit::proxy_file_name`)
//! and are indexed in `<out_dir>/manifest.json` so any NLE (Premiere, DaVinci Resolve, Filmcraft,
//! Kdenlive) can cut offline and send `.otio`/`.xml`/`.edl` back for frame-accurate rendering on `g0`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;
use tapelib_io::durable::{create_dir_all_durable, write_durable};
use tapelib_media_gstreamer::proxy;
pub use tapelib_media_gstreamer::proxy::{
    ProxyCodec, ProxyColor, ProxyGop, ProxyScale, ProxySpec, RECIPES_VERSION, Recipe,
};

use crate::session::{Checkout, CheckoutItem, Session};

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
}

/// Generates local proxies for local video file(s) into `out_dir`, updating `manifest.json`.
/// When `upload_to_server` is true and `session` is provided, uploads each proxy to `s0`.
pub fn generate_for_local_files(
    session: Option<&Session>,
    sources: &[PathBuf],
    out_dir: &Path,
    recipe_name: &str,
    upload_to_server: bool,
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<Vec<GeneratedProxy>> {
    ensure_gstreamer()?;
    let recipe = Recipe::find(recipe_name)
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
            stage: "Hashing source".into(),
        });

        let digests = tapelib_io::hash_reader(std::fs::File::open(src)?)?;
        let cid = digests.id;
        let (_, ext) = recipe.container();
        let file_name = tapelib_edit::proxy_file_name(&name, &cid, ext);
        let target = out_dir.join(&file_name);
        let part = out_dir.join(format!(".{file_name}.part"));

        on_progress(ProxyProgress {
            done: idx,
            total,
            current: name.clone(),
            stage: format!("Encoding {}", recipe.name),
        });

        let made = proxy::make(src, &recipe, &cid.to_string(), &part)?;
        std::fs::rename(&part, &target)?;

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
                &target,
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

        let item = CheckoutItem {
            content: cid,
            original: name.clone(),
            recipe: recipe.name.to_owned(),
            file_name: file_name.clone(),
            made: serde_json::to_value(&made)?,
        };
        upsert_manifest_item(&mut manifest, item);

        results.push(GeneratedProxy {
            content: cid,
            original: name,
            recipe: recipe.name.to_owned(),
            file_name,
            proxy_path: target,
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
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<GeneratedProxy> {
    ensure_gstreamer()?;
    let recipe = Recipe::find(recipe_name)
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

    let (_, ext) = recipe.container();
    let file_name = tapelib_edit::proxy_file_name(original_name, &content, ext);
    let target = out_dir.join(&file_name);
    let part = out_dir.join(format!(".{file_name}.part"));

    on_progress(ProxyProgress {
        done: 0,
        total: 1,
        current: display_name.to_owned(),
        stage: format!("Encoding {}", recipe.name),
    });

    let made = proxy::make(&src_tmp, &recipe, &content.to_string(), &part)?;
    std::fs::rename(&part, &target)?;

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
            &target,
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
    upsert_manifest_item(
        &mut manifest,
        CheckoutItem {
            content,
            original: original_name.to_owned(),
            recipe: recipe.name.to_owned(),
            file_name: file_name.clone(),
            made: serde_json::to_value(&made)?,
        },
    );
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
        proxy_path: target,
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
            x.content == *cid && x.recipe == recipe.name && out_dir.join(&x.file_name).is_file()
        });
        if already.is_some() {
            continue;
        }
        let made = generate_for_archived_clip(
            session,
            *cid,
            orig,
            out_dir,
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
pub fn sync_project_proxies(
    session: &Session,
    project: &str,
    clips: &[(ContentId, String)],
    out_dir: &Path,
    recipe_name: &str,
    generate_missing: bool,
    upload_to_server: bool,
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<ProjectSyncReport> {
    let contents: Vec<ContentId> = clips.iter().map(|(c, _)| *c).collect();
    let recipes = vec![recipe_name.to_owned()];
    let co = checkout_from_server(session, &contents, out_dir, &recipes, &mut on_progress)?;
    let mut generated = 0usize;
    let mut still_missing = co.missing.clone();

    if generate_missing && !co.missing.is_empty() {
        let missing_clips: Vec<(ContentId, String)> = clips
            .iter()
            .filter(|(c, _)| co.missing.contains(c))
            .cloned()
            .collect();
        let made = generate_for_archived_clips(
            session,
            &missing_clips,
            out_dir,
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

/// Checks out server-built proxies for `contents` into `out_dir` (exact same layout as `tapelib checkout`).
pub fn checkout_from_server(
    session: &Session,
    contents: &[ContentId],
    out_dir: &Path,
    recipes: &[String],
    mut on_progress: impl FnMut(ProxyProgress),
) -> anyhow::Result<CheckoutReport> {
    let co = session.checkout(contents, recipes)?;
    create_dir_all_durable(out_dir)?;
    let mut manifest = load_manifest(out_dir);
    let total = co.items.len();
    let mut downloaded = 0usize;
    let mut skipped_existing = 0usize;

    for (idx, item) in co.items.iter().enumerate() {
        let target = out_dir.join(&item.file_name);
        let already = manifest
            .items
            .iter()
            .any(|x| x.content == item.content && x.recipe == item.recipe)
            && target.exists();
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
        std::fs::rename(&part, &target)?;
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
            out.push(LocalProxyEntry {
                content: Some(item.content),
                original: item.original,
                recipe: item.recipe,
                file_name: item.file_name,
                path: p,
                bytes: meta.len(),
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
                out.push(LocalProxyEntry {
                    content: None,
                    original: name.clone(),
                    recipe: "local".into(),
                    file_name: name,
                    path: ent.path(),
                    bytes: meta.len(),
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
