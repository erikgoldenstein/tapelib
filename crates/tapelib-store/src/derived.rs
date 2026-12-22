//! Derivatives (proxies, thumbnails) under `derived/`: never originals, always reproducible,
//! journaled with the recipe that made them. Uploads land in `derived/.incoming/` (no lock),
//! then are hashed from disk and moved into place durably.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use tapelib_core::event::{self, kind};
use tapelib_core::id::ContentId;
use tapelib_io::durable::{create_dir_all_durable, fsync_dir};
use tapelib_io::hash_uncached;

use crate::{Archive, Error, Result, io_at};

/// Where incoming derivative uploads are written (no archive lock needed).
#[derive(Debug, Clone)]
pub struct Incoming {
    dir: PathBuf,
}

fn safe(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && !s.starts_with('.')
}

impl Incoming {
    /// The upload file of one derivative of one original.
    pub fn path(&self, c: ContentId, recipe: &str) -> Result<PathBuf> {
        if !safe(recipe) {
            return Err(Error::BadPath(format!("recipe name {recipe:?}")));
        }
        Ok(self.dir.join(format!("{c}.{recipe}")))
    }

    /// Writes an upload (replacing an earlier partial one) and syncs it.
    pub fn receive(&self, c: ContentId, recipe: &str, mut body: impl Read) -> Result<u64> {
        create_dir_all_durable(&self.dir).map_err(io_at(&self.dir))?;
        let p = self.path(c, recipe)?;
        let mut f = fs::File::create(&p).map_err(io_at(&p))?;
        let n = io::copy(&mut body, &mut f).map_err(io_at(&p))?;
        f.flush().and_then(|()| f.sync_all()).map_err(io_at(&p))?;
        Ok(n)
    }
}

impl Archive {
    #[must_use]
    pub fn derived_dir(&self) -> PathBuf {
        self.config().root.join("derived")
    }

    #[must_use]
    pub fn incoming(&self) -> Incoming {
        Incoming {
            dir: self.derived_dir().join(".incoming"),
        }
    }

    /// Accepts an uploaded derivative: hashed from disk, moved to
    /// `derived/<kind>/<original>/<recipe>.<ext>` durably, journaled.
    pub fn add_derivative(
        &mut self,
        c: ContentId,
        kind_: &str,
        recipe: &str,
        recipes_version: u32,
        ext: &str,
        made: serde_json::Value,
        tool: &str,
    ) -> Result<event::Derived> {
        if !safe(kind_) || !safe(ext) {
            return Err(Error::BadPath(format!("{kind_:?}/{ext:?}")));
        }
        if self.content_path(c)?.is_none() {
            return Err(Error::BadPath(format!(
                "{c} is not an original of this archive"
            )));
        }
        let incoming = self.incoming().path(c, recipe)?;
        let u = hash_uncached(&incoming).map_err(io_at(&incoming))?;
        let rel = format!("derived/{kind_}/{c}/{recipe}.{ext}");
        let target = self.config().root.join(&rel);
        let dir = target.parent().unwrap_or(&target).to_owned();
        create_dir_all_durable(&dir).map_err(io_at(&dir))?;
        fs::rename(&incoming, &target).map_err(io_at(&target))?;
        fsync_dir(&dir).map_err(io_at(&dir))?;
        let d = event::Derived {
            content: c,
            kind: kind_.to_owned(),
            recipe: recipe.to_owned(),
            recipes_version,
            derived: u.digests.id,
            path: rel,
            made,
            tool: tool.to_owned(),
        };
        self.record(kind::DERIVED, &d)?;
        Ok(d)
    }

    pub fn record_health(&mut self, h: &event::Health) -> Result<()> {
        self.record(kind::HEALTH, h).map(|_| ())
    }

    /// Originals that need a proxy by `recipe` at `version`: video clips (primaries with a
    /// picture size and a duration) without a current one, excluding quarantined ones (decode
    /// health failed with this `tool`; a newer tool tries again).
    pub fn proxy_jobs(&self, recipe: &str, version: u32, tool: &str) -> Result<Vec<ContentId>> {
        self.derivative_jobs("proxy", recipe, version, tool)
    }

    /// Originals that need the derivative `recipe` of `kind` at `version`, by media class:
    /// `proxy`, `sprite`, `hls` for video clips; `waveform` for anything with a duration
    /// (video and audio); `thumb` for stills (by extension, or a picture size without a
    /// duration). Quarantined originals are left out as for proxies.
    pub fn derivative_jobs(
        &self,
        kind_: &str,
        recipe: &str,
        version: u32,
        tool: &str,
    ) -> Result<Vec<ContentId>> {
        const STILLS: &[&str] = &[
            "jpg", "jpeg", "png", "tif", "tiff", "heic", "heif", "webp", "dng", "cr2", "cr3",
            "nef", "arw", "raf", "orf", "rw2", "pef", "srw",
        ];
        // Video containers GStreamer can decode even when the pure-Rust probe has no parser
        // for them yet (e.g. MPEG-TS `.ts` from HDZero / broadcast recorders).
        const VIDEO_FALLBACK: &[&str] = &[
            "ts", "m2t", "mts", "m2ts", "mkv", "avi", "webm", "mpg", "mpeg",
        ];
        let class = |c: &tapelib_organize::Clip, p: Option<&serde_json::Value>| {
            let f = p.map(|p| &p["fields"]);
            let has = |k: &str| f.is_some_and(|f| f[k].is_number());
            let ext = std::path::Path::new(&c.primary)
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            let still = ext.as_deref().is_some_and(|e| STILLS.contains(&e))
                || (has("width") && !has("duration_s"));
            let video_fallback = ext.as_deref().is_some_and(|e| VIDEO_FALLBACK.contains(&e));
            match kind_ {
                "proxy" | "sprite" | "hls" | "analysis" => {
                    !still && ((has("width") && has("duration_s")) || video_fallback)
                }
                "waveform" => !still && (has("duration_s") || video_fallback),
                "thumb" => still,
                _ => false,
            }
        };
        if !matches!(
            kind_,
            "proxy" | "sprite" | "hls" | "waveform" | "thumb" | "analysis"
        ) {
            return Err(Error::BadPath(format!("unknown derivative kind {kind_:?}")));
        }
        let (clips, _) = self.organize(&tapelib_organize::Settings::default())?;
        let probes = self.catalog().probes()?;
        let have = self.catalog().derivatives()?;
        let health = self.catalog().health()?;
        Ok(clips
            .into_iter()
            .filter(|c| class(c, probes.get(&c.id).map(|(_, p)| p)))
            .map(|c| c.id)
            .filter(|c| {
                have.get(&(*c, recipe.to_owned())).is_none_or(|d| {
                    d.recipes_version < version || !self.config().root.join(&d.path).is_file()
                })
            })
            .filter(|c| health.get(c).is_none_or(|h| h.ok || h.tool != tool))
            .collect())
    }

    /// Inv. 6 (`tapelib rebuild-derived`): re-hashes every derivative and render; missing or
    /// altered files are removed, so the workers make them again from the originals. With
    /// `all`, every derivative is removed (a full rebuild, e.g. after a recipe bump).
    pub fn rebuild_derived(&self, all: bool) -> Result<(usize, usize)> {
        let mut checked = 0;
        let mut removed = 0;
        let root = self.config().root.clone();
        for d in self.catalog().derivatives()?.into_values() {
            checked += 1;
            let p = root.join(&d.path);
            let good =
                !all && tapelib_io::hash_uncached(&p).is_ok_and(|h| h.digests.id == d.derived);
            if !good {
                if p.exists() {
                    fs::remove_file(&p).map_err(io_at(&p))?;
                }
                removed += 1;
            }
        }
        Ok((checked, removed))
    }

    /// The file of a derivative, if present.
    pub fn derivative_path(&self, c: ContentId, recipe: &str) -> Result<Option<PathBuf>> {
        Ok(self
            .catalog()
            .derivatives()?
            .remove(&(c, recipe.to_owned()))
            .map(|d| self.config().root.join(d.path))
            .filter(|p: &PathBuf| Path::exists(p)))
    }
}
