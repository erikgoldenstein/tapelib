//! Browsable views of the archive (PLAN archive layout, D4): `views/by-shoot`, `by-date`,
//! `by-device`, `by-type`, built from the organizer's clips. Each entry is a relative symlink
//! into `originals/` (default; Samba follows in-share links) or a block clone (`copy_file_range`,
//! for a separate dataset; plain copies where the filesystem cannot clone). Views are derived:
//! rebuilt whole, swapped into place, never the only path to anything.
//!
//! XMP sidecars with the corrected time go to `derived/xmp/<content>.xmp` for other tools and,
//! with `sidecars`, beside each `by-shoot` entry (an Immich external library reads them there).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;
use tapelib_io::durable::{create_dir_all_durable, write_durable};
use tapelib_organize::{Clip, Settings, Shoot};

use crate::{Archive, Result, io_at};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    Links,
    Clones,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ViewSettings {
    #[serde(default)]
    pub mode: Mode,
    /// XMP sidecars beside every `by-shoot` entry (Immich view).
    #[serde(default)]
    pub sidecars: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(as = ViewsReport))]
#[derive(Debug, Default, Clone, Serialize)]
pub struct Report {
    pub entries: usize,
    pub xmp: usize,
    pub views: Vec<String>,
}

/// File-name-safe: no separators or control characters, no leading dot.
fn safe(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() || c == ':' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let t = t.trim().trim_start_matches('.').to_owned();
    if t.is_empty() { "_".into() } else { t }
}

fn kind_of(probe: Option<&serde_json::Value>) -> &'static str {
    let f = probe.map(|p| &p["fields"]);
    let has = |k: &str| f.is_some_and(|f| f[k].is_number());
    match (has("width"), has("duration_s")) {
        (true, true) => "video",
        (false, true) => "audio",
        (true, false) => "photo",
        _ => "other",
    }
}

/// An XMP packet with the clip's corrected time (UTC) and its identity.
#[must_use]
pub fn xmp(c: &Clip) -> Option<String> {
    let t = c.time?;
    let ts = t.strftime("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string();
    Some(format!(
        "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n  \
<rdf:Description rdf:about=\"\"\n    xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"\n    xmlns:exif=\"http://ns.adobe.com/exif/1.0/\"\n    \
xmlns:photoshop=\"http://ns.adobe.com/photoshop/1.0/\"\n    xmlns:tapelib=\"urn:tapelib:ns:1.0/\"\n    \
xmp:CreateDate=\"{ts}\"\n    exif:DateTimeOriginal=\"{ts}\"\n    photoshop:DateCreated=\"{ts}\"\n    \
tapelib:ContentId=\"{}\"\n    tapelib:TimeConfidence=\"{:?}\"/>\n </rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"w\"?>\n",
        c.id, c.confidence
    ))
}

fn relative(from_dir: &Path, to: &Path) -> PathBuf {
    let a: Vec<_> = from_dir.components().collect();
    let b: Vec<_> = to.components().collect();
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut p = PathBuf::new();
    for _ in common..a.len() {
        p.push("..");
    }
    for c in &b[common..] {
        p.push(c);
    }
    p
}

impl Archive {
    /// Rebuilds every view and the XMP sidecars from the organizer.
    #[allow(clippy::many_single_char_names)]
    pub fn build_views(&self, s: &Settings, v: &ViewSettings) -> Result<Report> {
        let root = self.config().root.clone();
        let (clips, shoots) = self.organize(s)?;
        let probes = self.catalog().probes()?;
        let mut r = Report::default();

        // XMP for other tools.
        let xdir = root.join("derived/xmp");
        create_dir_all_durable(&xdir).map_err(io_at(&xdir))?;
        for c in &clips {
            if let Some(x) = xmp(c) {
                write_durable(&xdir, &format!("{}.xmp", c.id), x.as_bytes())
                    .map_err(io_at(&xdir))?;
                r.xmp += 1;
            }
        }

        let by_id: BTreeMap<ContentId, &Clip> = clips.iter().map(|c| (c.id, c)).collect();
        let shoot_of: BTreeMap<ContentId, &Shoot> = shoots
            .iter()
            .flat_map(|sh| sh.clips.iter().map(move |c| (*c, sh)))
            .collect();
        let date = |c: &Clip| {
            c.time.map_or_else(
                || "undated".to_owned(),
                |t| t.strftime("%Y-%m-%d").to_string(),
            )
        };
        let shoot_dir = |sh: &Shoot| {
            let d = sh.start.strftime("%Y-%m-%d").to_string();
            match sh.name.as_ref().or(sh.suggested_name.as_ref()) {
                Some(n) if !n.contains(&d) => safe(&format!("{d} {n}")),
                Some(n) => safe(n),
                None => d,
            }
        };
        let views: [(&str, Box<dyn Fn(&Clip) -> PathBuf>); 4] = [
            (
                "by-shoot",
                Box::new(|c: &Clip| {
                    shoot_of.get(&c.id).map_or_else(
                        || PathBuf::from("unsorted"),
                        |sh| PathBuf::from(shoot_dir(sh)),
                    )
                }),
            ),
            (
                "by-date",
                Box::new(|c: &Clip| {
                    let d = date(c);
                    PathBuf::from(d.get(..4).unwrap_or("undated")).join(&d)
                }),
            ),
            (
                "by-device",
                Box::new(|c: &Clip| {
                    PathBuf::from(safe(c.device.as_deref().unwrap_or("unknown"))).join(date(c))
                }),
            ),
            (
                "by-type",
                Box::new(|c: &Clip| {
                    PathBuf::from(kind_of(probes.get(&c.id).map(|(_, p)| p))).join(date(c))
                }),
            ),
        ];
        let views_root = root.join("views");
        let build = views_root.join(".build");
        let _ = fs::remove_dir_all(&build);
        for (name, place) in &views {
            let base = build.join(name);
            let mut used: BTreeMap<PathBuf, usize> = BTreeMap::new();
            let mut ordered: Vec<&Clip> = by_id.values().copied().collect();
            ordered.sort_by_key(|c| (c.time, c.id));
            for c in ordered {
                let Some(h) = self.catalog().holder(c.id)? else {
                    continue;
                };
                let src = root
                    .join("originals")
                    .join(&h.dir)
                    .join("files")
                    .join(String::from_utf8_lossy(&h.path).as_ref());
                let dir = base.join(place(c));
                let file = c.primary.rsplit('/').next().unwrap_or(&c.primary);
                let n = used.entry(dir.join(safe(file))).or_insert(0);
                *n += 1;
                let entry_name = if *n == 1 {
                    safe(file)
                } else {
                    let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
                    safe(&format!("{stem}__{}.{ext}", tapelib_edit::asset_tag(&c.id)))
                };
                fs::create_dir_all(&dir).map_err(io_at(&dir))?;
                let target = dir.join(&entry_name);
                // Links are made relative to where they will live after the swap.
                let final_dir = views_root.join(name).join(place(c));
                match v.mode {
                    Mode::Links => std::os::unix::fs::symlink(relative(&final_dir, &src), &target)
                        .map_err(io_at(&target))?,
                    Mode::Clones => {
                        fs::copy(&src, &target).map_err(io_at(&target))?;
                    }
                }
                if v.sidecars
                    && *name == "by-shoot"
                    && let Some(x) = xmp(c)
                {
                    fs::write(dir.join(format!("{entry_name}.xmp")), x).map_err(io_at(&dir))?;
                }
                r.entries += 1;
            }
            // Swap: the old view stays whole until the new one is complete.
            let live = views_root.join(name);
            let old = views_root.join(format!(".old-{name}"));
            let _ = fs::remove_dir_all(&old);
            if live.exists() {
                fs::rename(&live, &old).map_err(io_at(&live))?;
            }
            if base.exists() {
                fs::rename(&base, &live).map_err(io_at(&live))?;
            } else {
                fs::create_dir_all(&live).map_err(io_at(&live))?;
            }
            let _ = fs::remove_dir_all(&old);
            r.views.push((*name).to_owned());
        }
        let _ = fs::remove_dir_all(&build);
        Ok(r)
    }
}
