//! Projects sent back from editors and their renders (J5). A project is stored by hash under
//! `projects/`, only once every reference resolved; renders go to `derived/render/<project>/`.

use std::fs;

use tapelib_core::event::{self, kind};
use tapelib_core::id::ContentId;
use tapelib_edit::{Asset, Plan, RefError};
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
                Asset {
                    id: c,
                    timebase: fps,
                    vfr,
                    start_tc,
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
}

/// A checkout: every item, and the selected contents without a proxy yet (not silently dropped).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Checkout {
    pub v: u32,
    pub items: Vec<CheckoutItem>,
    pub missing: Vec<ContentId>,
}

impl Archive {
    /// Proxies for a selection, best recipe first (`recipes` in preference order: the standard
    /// proxy before the travel one, so a later checkout switches to it without the editor
    /// noticing — the file name, not the recipe, carries the identity).
    pub fn checkout(&self, contents: &[ContentId], recipes: &[String]) -> Result<Checkout> {
        let derived = self.catalog().derivatives()?;
        let (clips, _) = self.organize(&tapelib_organize::Settings::default())?;
        let mut items = Vec::new();
        let mut missing = Vec::new();
        for c in contents {
            let Some(d) = recipes.iter().find_map(|r| derived.get(&(*c, r.clone()))) else {
                missing.push(*c);
                continue;
            };
            let original = clips
                .iter()
                .find(|k| k.id == *c)
                .map_or_else(|| c.to_string(), |k| k.primary.clone());
            let ext = d.path.rsplit_once('.').map_or("mov", |(_, e)| e);
            items.push(CheckoutItem {
                content: *c,
                file_name: tapelib_edit::proxy_file_name(&original, c, ext),
                original,
                recipe: d.recipe.clone(),
                made: d.made.clone(),
            });
        }
        Ok(Checkout {
            v: 1,
            items,
            missing,
        })
    }
}
