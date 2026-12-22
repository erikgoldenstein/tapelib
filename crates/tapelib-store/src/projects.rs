//! Projects sent back from editors and their renders (J5). A project is stored by hash under
//! `projects/`, only once every reference resolved; renders go to `derived/render/<project>/`.

use std::fs;

use tapelib_core::event::{self, kind};
use tapelib_core::id::ContentId;
use tapelib_edit::{Asset, Dimensions, Plan, RefError};
use tapelib_io::durable::{create_dir_all_durable, fsync_dir, write_durable};
use tapelib_io::hash_uncached;

use crate::{Archive, Error, Result, io_at};

/// Why a project was not accepted.
#[derive(Debug, thiserror::Error)]
pub enum Refused {
    #[error("{}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    References(Vec<RefError>),
    #[error("unsupported project format {0:?} (otio, fcp7, edl or edl:<fps>)")]
    Format(String),
    #[error(transparent)]
    Store(#[from] Error),
}

impl Archive {
    /// What every original's proxies declare (timebase, VFR), for resolution.
    fn edit_assets(&self) -> Result<Vec<Asset>> {
        let derived = self.catalog().derivatives()?;
        let probes = self.catalog().probes()?;
        Ok(self
            .catalog()
            .sealed_contents()?
            .into_iter()
            .map(|(c, _)| {
                let d = derived
                    .iter()
                    .find(|((dc, _), d)| *dc == c && d.kind == "proxy")
                    .map(|(_, d)| d);
                let fps = d.and_then(|d| {
                    let f = d.made.get("fps")?.as_array()?;
                    #[allow(clippy::cast_precision_loss)]
                    Some(f.first()?.as_f64()? / f.get(1)?.as_f64()?)
                });
                let vfr = d
                    .and_then(|d| d.made.get("conformed_vfr")?.as_bool())
                    .unwrap_or(false);
                let start_tc = probes
                    .get(&c)
                    .and_then(|(_, p)| p["fields"]["timecode"].as_str().map(str::to_owned));
                let original_dims = probes.get(&c).and_then(|(_, p)| probe_dims(p));
                let proxy_dims = d.and_then(|d| made_dims(&d.made));
                Asset {
                    id: c,
                    timebase: fps,
                    vfr,
                    start_tc,
                    original_dims,
                    proxy_dims,
                }
            })
            .collect())
    }

    /// Resolves and plans a project; nothing is stored when anything is unresolved.
    pub fn plan_project(&self, format: &str, bytes: &[u8]) -> std::result::Result<Plan, Refused> {
        let items = tapelib_edit::items(format, bytes).map_err(|e| {
            if e.starts_with("unsupported") {
                Refused::Format(format.to_owned())
            } else {
                Refused::References(vec![RefError::Unresolved { url: e }])
            }
        })?;
        tapelib_edit::plan_items(&items, &self.edit_assets()?).map_err(Refused::References)
    }

    /// Accepts a project (J5 send): resolved, stored by hash, journaled.
    pub fn add_project(
        &mut self,
        format: &str,
        name: &str,
        bytes: &[u8],
        by: &str,
    ) -> std::result::Result<event::ProjectSent, Refused> {
        let plan = self.plan_project(format, bytes)?;
        let id = ContentId::of(bytes);
        let dir = self.config().root.join("projects");
        create_dir_all_durable(&dir).map_err(io_at(&dir))?;
        let ext = match format.split(':').next().unwrap_or(format) {
            "fcp7" | "xml" => "xml",
            e => e,
        };
        let file = format!("{id}.{ext}");
        write_durable(&dir, &file, bytes).map_err(io_at(&dir))?;
        let p = event::ProjectSent {
            project: id,
            format: format.to_owned(),
            name: name.to_owned(),
            path: format!("projects/{file}"),
            assets: plan.assets,
            by: by.to_owned(),
        };
        self.record(kind::PROJECT, &p)?;
        Ok(p)
    }

    /// The plan of a stored project.
    pub fn project_plan(&self, id: ContentId) -> std::result::Result<Plan, Refused> {
        let p = self
            .catalog()
            .projects()
            .map_err(Error::from)?
            .remove(&id)
            .ok_or_else(|| Error::BadPath(format!("no project {id}")))?;
        let path = self.config().root.join(&p.path);
        let bytes = fs::read(&path).map_err(io_at(&path))?;
        self.plan_project(&p.format, &bytes)
    }

    /// Projects without a render.
    pub fn render_jobs(&self) -> Result<Vec<ContentId>> {
        let done = self.catalog().renders()?;
        Ok(self
            .catalog()
            .projects()?
            .into_keys()
            .filter(|p| !done.contains_key(p))
            .collect())
    }

    /// Accepts an uploaded render (from `derived/.incoming/<project>.render`): hashed from disk,
    /// moved into place, journaled with its lineage.
    pub fn add_render(
        &mut self,
        project: ContentId,
        ext: &str,
        made: serde_json::Value,
        tool: &str,
    ) -> Result<event::RenderCreated> {
        if !self.catalog().projects()?.contains_key(&project) {
            return Err(Error::BadPath(format!("no project {project}")));
        }
        let incoming = self.incoming().path(project, "render")?;
        let u = hash_uncached(&incoming).map_err(io_at(&incoming))?;
        if !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::BadPath(format!("extension {ext:?}")));
        }
        let rel = format!("derived/render/{project}/render.{ext}");
        let target = self.config().root.join(&rel);
        let dir = target.parent().unwrap_or(&target).to_owned();
        create_dir_all_durable(&dir).map_err(io_at(&dir))?;
        fs::rename(&incoming, &target).map_err(io_at(&target))?;
        fsync_dir(&dir).map_err(io_at(&dir))?;
        let r = event::RenderCreated {
            project,
            derived: u.digests.id,
            path: rel,
            made,
            tool: tool.to_owned(),
        };
        self.record(kind::RENDER, &r)?;
        Ok(r)
    }
}

/// One file of a checkout (J4): which proxy to fetch and the name it gets in the working folder.
/// Carries both original and proxy geometry so offline editing, mid-edit proxy quality switching,
/// and resolution-independent conforming never need original footage on the editing machine.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CheckoutItem {
    pub content: ContentId,
    /// The original's path on its carrier.
    pub original: String,
    pub recipe: String,
    /// `<stem>__vl-<tag>.<ext>`: the asset tag survives relinks in any editor.
    pub file_name: String,
    pub made: serde_json::Value,
    /// Camera original pixel dimensions (preserved offline for resolution-independent conform).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_fps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_duration_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_start_tc: Option<String>,
    /// Actual pixel dimensions of the checked-out proxy file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_height: Option<u32>,
}

/// A checkout: every item, and the selected contents without a proxy yet (not silently dropped).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Checkout {
    pub v: u32,
    pub items: Vec<CheckoutItem>,
    pub missing: Vec<ContentId>,
}

fn probe_num(p: &serde_json::Value, key: &str) -> Option<f64> {
    p["fields"][key].as_f64()
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn probe_dims(p: &serde_json::Value) -> Option<Dimensions> {
    let w = probe_num(p, "width")?.round();
    let h = probe_num(p, "height")?.round();
    if w > 0.0 && h > 0.0 {
        Some(Dimensions::new(w as u32, h as u32))
    } else {
        None
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn made_dims(m: &serde_json::Value) -> Option<Dimensions> {
    let w = m.get("width")?.as_u64()? as u32;
    let h = m.get("height")?.as_u64()? as u32;
    (w > 0 && h > 0).then_some(Dimensions::new(w, h))
}

/// Deterministically chooses the power-of-two scale slug (`full`, `half`, `quarter`, `eighth`)
/// for a target short-edge resolution (`auto-540p`, `auto-720p`, `auto-1080p`, or `fixed-*`).
fn target_scale_slug(target: &str, orig_w: u32, orig_h: u32) -> Option<&'static str> {
    let short_target: u32 = match target.trim().to_ascii_lowercase().as_str() {
        "auto-540p" | "540p" | "laptop" => 540,
        "auto-720p" | "720p" | "balanced" => 720,
        "auto-1080p" | "1080p" | "detail" => 1080,
        "fixed-full" | "full" => return Some("full"),
        "fixed-half" | "half" => return Some("half"),
        "fixed-quarter" | "quarter" => return Some("quarter"),
        "fixed-eighth" | "eighth" => return Some("eighth"),
        _ => return None,
    };
    let short = orig_w.min(orig_h);
    if short == 0 || short <= short_target {
        return Some("full");
    }
    let target_f = f64::from(short_target);
    let short_f = f64::from(short);
    let mut best = ("full", (short_f / target_f).ln().abs());
    for (slug, div) in [("half", 2u32), ("quarter", 4u32), ("eighth", 8u32)] {
        let dist = ((short_f / f64::from(div)) / target_f).ln().abs();
        if dist <= best.1 + 1e-9 {
            best = (slug, dist);
        }
    }
    Some(best.0)
}

/// Replaces the scale suffix of a recipe name (`h264-intra-half` + `"quarter"` -> `"h264-intra-quarter"`).
fn with_scale_slug(recipe: &str, scale_slug: &str) -> String {
    if let Some((prefix, _)) = recipe.rsplit_once('-') {
        format!("{prefix}-{scale_slug}")
    } else {
        recipe.to_owned()
    }
}

impl Archive {
    /// Proxies for a selection, best recipe first (`recipes` in preference order: the standard
    /// proxy before the travel one, so a later checkout switches to it without the editor
    /// noticing — the file name, not the recipe, carries the identity).
    pub fn checkout(&self, contents: &[ContentId], recipes: &[String]) -> Result<Checkout> {
        self.checkout_with_target(contents, None, recipes)
    }

    /// Target-aware proxy checkout: when `target` is `Some("auto-540p" | "auto-720p" | "auto-1080p")`,
    /// resolves the optimal scale divisor **per clip** from that clip's probed original dimensions
    /// (so 4K clips pick `quarter` and 1080p clips pick `half` in the same checkout), falling back
    /// through `recipes` when a specific scale has not been built yet.
    pub fn checkout_with_target(
        &self,
        contents: &[ContentId],
        target: Option<&str>,
        recipes: &[String],
    ) -> Result<Checkout> {
        let derived = self.catalog().derivatives()?;
        let probes = self.catalog().probes()?;
        let (clips, _) = self.organize(&tapelib_organize::Settings::default())?;
        let mut items = Vec::new();
        let mut missing = Vec::new();
        for c in contents {
            let probe = probes.get(c).map(|(_, p)| p);
            let orig_dims = probe.and_then(probe_dims);
            let mut order: Vec<String> = Vec::new();
            if let (Some(t), Some(dims)) = (target, orig_dims)
                && let Some(scale_slug) = target_scale_slug(t, dims.width, dims.height)
            {
                // Try each requested codec family at the clip's exact target scale first.
                for r in recipes {
                    let exact = with_scale_slug(r, scale_slug);
                    if !order.contains(&exact) {
                        order.push(exact);
                    }
                }
                for default_family in ["h264-intra", "h264-gop12", "prores-proxy"] {
                    let cand = format!("{default_family}-{scale_slug}");
                    if !order.contains(&cand) {
                        order.push(cand);
                    }
                }
            }
            for r in recipes {
                if !order.contains(r) {
                    order.push(r.clone());
                }
            }

            let Some(d) = order.iter().find_map(|r| derived.get(&(*c, r.clone()))) else {
                missing.push(*c);
                continue;
            };
            let original = clips
                .iter()
                .find(|k| k.id == *c)
                .map_or_else(|| c.to_string(), |k| k.primary.clone());
            let ext = d.path.rsplit_once('.').map_or("mov", |(_, e)| e);
            let p_dims = made_dims(&d.made);
            let made_orig_w = d
                .made
                .get("source_width")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            let made_orig_h = d
                .made
                .get("source_height")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0);
            items.push(CheckoutItem {
                content: *c,
                file_name: tapelib_edit::proxy_file_name(&original, c, ext),
                original,
                recipe: d.recipe.clone(),
                made: d.made.clone(),
                original_width: orig_dims.map(|x| x.width).or(made_orig_w),
                original_height: orig_dims.map(|x| x.height).or(made_orig_h),
                original_fps: probe.and_then(|p| probe_num(p, "fps")),
                original_duration_s: probe.and_then(|p| probe_num(p, "duration_s")),
                original_start_tc: probe
                    .and_then(|p| p["fields"]["timecode"].as_str().map(str::to_owned)),
                proxy_width: p_dims.map(|x| x.width),
                proxy_height: p_dims.map(|x| x.height),
            });
        }
        Ok(Checkout {
            v: 1,
            items,
            missing,
        })
    }
}
