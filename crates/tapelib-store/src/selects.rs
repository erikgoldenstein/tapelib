//! Durable Selects reels (subclip collections), timecode-pinned clip markers/notes,
//! and auto-derived scene chapters.
//!
//! Persisted atomically under `<archive_root>/derived/workbench/` (`selects.json` and
//! `markers.json`), outside the immutable custody journal so editors can collect subclips,
//! refine in/out ranges, and pin review notes freely without touching archive custody records.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tapelib_core::analysis::ClipAnalysis;
use tapelib_core::id::ContentId;
use tapelib_io::durable::{create_dir_all_durable, write_durable};

use crate::{Error, Result, io_at};

/// One auto-derived browsable scene chapter / shot slice from `clip-quality` analysis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SceneChapter {
    pub index: u32,
    pub start_s: f64,
    pub end_s: f64,
    pub duration_s: f64,
    pub label: String,
    pub mean_sharpness: f32,
    pub mean_exposure: f32,
    pub mean_motion: f32,
    pub mean_shake: f32,
    pub has_impact: bool,
    pub camera_mode: String,
}

/// Derives browsable scene chapters from a clip's `ClipAnalysis` (`scene_cuts` + segment metrics).
#[must_use]
pub fn derive_chapters(analysis: &ClipAnalysis) -> Vec<SceneChapter> {
    let dur = analysis.duration_s.max(0.0);
    if dur <= 0.05 {
        return Vec::new();
    }

    let mut cuts: Vec<f64> = analysis
        .scene_cuts
        .iter()
        .copied()
        .filter(|&t| t.is_finite() && t > 0.5 && t < dur - 0.5)
        .collect();
    cuts.sort_by(f64::total_cmp);

    let mut boundaries = vec![0.0_f64];
    for t in cuts {
        if t - *boundaries.last().unwrap_or(&0.0) >= 0.75 {
            boundaries.push(t);
        }
    }
    if dur - *boundaries.last().unwrap_or(&0.0) >= 0.25 || boundaries.len() == 1 {
        boundaries.push(dur);
    } else if let Some(last) = boundaries.last_mut() {
        *last = dur;
    }

    let mut chapters = Vec::with_capacity(boundaries.len().saturating_sub(1));
    for (i, win) in boundaries.windows(2).enumerate() {
        let start_s = win[0];
        let end_s = win[1];
        let duration_s = (end_s - start_s).max(0.0);
        let segs: Vec<_> = analysis
            .segments
            .iter()
            .filter(|s| s.end_s > start_s && s.start_s < end_s)
            .collect();
        let n = segs.len().max(1);
        #[allow(clippy::cast_precision_loss)]
        let inv = 1.0 / (n as f32);
        let mean_sharpness = segs.iter().map(|s| s.sharpness).sum::<f32>() * inv;
        let mean_exposure = segs.iter().map(|s| s.exposure).sum::<f32>() * inv;
        let mean_motion = segs.iter().map(|s| s.motion).sum::<f32>() * inv;
        let mean_shake = segs.iter().map(|s| s.shake).sum::<f32>() * inv;
        let has_impact = segs.iter().any(|s| s.impact);

        let camera_mode = if has_impact {
            "impact"
        } else if mean_shake >= 0.42 {
            "shaky"
        } else if mean_motion >= 0.14 {
            "smooth-motion"
        } else {
            "static"
        }
        .to_owned();

        let label = format!("Scene {} · {}", i + 1, camera_mode);
        #[allow(clippy::cast_possible_truncation)]
        chapters.push(SceneChapter {
            index: (i + 1) as u32,
            start_s,
            end_s,
            duration_s,
            label,
            mean_sharpness,
            mean_exposure,
            mean_motion,
            mean_shake,
            has_impact,
            camera_mode,
        });
    }
    chapters
}

/// One trimmed subclip inside a [`SelectReel`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SelectItem {
    pub id: String,
    pub content_id: ContentId,
    pub start_s: f64,
    pub end_s: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A named collection of ordered subclips ready to export to `.otio`/`.xml` or render on a worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SelectReel {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(default)]
    pub items: Vec<SelectItem>,
    pub created_at: String,
    pub updated_at: String,
}

/// One timecode-pinned marker / review note attached to a clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClipMarker {
    pub id: String,
    pub content_id: ContentId,
    pub start_s: f64,
    #[serde(default)]
    pub duration_s: f64,
    pub label: String,
    #[serde(default)]
    pub note: String,
    #[serde(default = "default_color")]
    pub color: String,
    pub author: String,
    pub created_at: String,
}

fn default_color() -> String {
    "BLUE".to_owned()
}

fn workbench_dir(root: &Path) -> PathBuf {
    root.join("derived/workbench")
}

fn new_id(prefix: &str) -> String {
    let mut rand = [0u8; 8];
    let _ = getrandom::fill(&mut rand);
    let mut hex = String::with_capacity(16);
    for b in rand {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    format!("{prefix}-{hex}")
}

fn load_selects(root: &Path) -> Result<Vec<SelectReel>> {
    let p = workbench_dir(root).join("selects.json");
    if !p.is_file() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(&p).map_err(io_at(&p))?;
    serde_json::from_slice(&bytes).map_err(|e| Error::Io {
        path: p,
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
    })
}

fn save_selects(root: &Path, reels: &[SelectReel]) -> Result<()> {
    let dir = workbench_dir(root);
    create_dir_all_durable(&dir).map_err(io_at(&dir))?;
    let bytes = serde_json::to_vec_pretty(reels).map_err(|e| Error::Io {
        path: dir.join("selects.json"),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
    })?;
    write_durable(&dir, "selects.json", &bytes).map_err(io_at(&dir))?;
    Ok(())
}

fn load_markers(root: &Path) -> Result<BTreeMap<ContentId, Vec<ClipMarker>>> {
    let p = workbench_dir(root).join("markers.json");
    if !p.is_file() {
        return Ok(BTreeMap::new());
    }
    let bytes = fs::read(&p).map_err(io_at(&p))?;
    serde_json::from_slice(&bytes).map_err(|e| Error::Io {
        path: p,
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
    })
}

fn save_markers(root: &Path, map: &BTreeMap<ContentId, Vec<ClipMarker>>) -> Result<()> {
    let dir = workbench_dir(root);
    create_dir_all_durable(&dir).map_err(io_at(&dir))?;
    let bytes = serde_json::to_vec_pretty(map).map_err(|e| Error::Io {
        path: dir.join("markers.json"),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
    })?;
    write_durable(&dir, "markers.json", &bytes).map_err(io_at(&dir))?;
    Ok(())
}

fn sanitize_items(items: Vec<SelectItem>) -> Vec<SelectItem> {
    items
        .into_iter()
        .filter(|it| it.start_s.is_finite() && it.end_s.is_finite() && it.end_s > it.start_s)
        .map(|mut it| {
            if it.id.trim().is_empty() {
                it.id = new_id("sel");
            }
            it.start_s = it.start_s.max(0.0);
            it.end_s = it.end_s.max(it.start_s + 0.04);
            it
        })
        .collect()
}

pub fn list_reels(root: &Path) -> Result<Vec<SelectReel>> {
    let mut reels = load_selects(root)?;
    reels.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(reels)
}

pub fn get_reel(root: &Path, id: &str) -> Result<Option<SelectReel>> {
    Ok(load_selects(root)?.into_iter().find(|r| r.id == id))
}

pub fn create_reel(
    root: &Path,
    name: String,
    fps: Option<f64>,
    items: Vec<SelectItem>,
) -> Result<SelectReel> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(Error::BadPath("select reel name cannot be empty".into()));
    }
    let mut reels = load_selects(root)?;
    let now = Timestamp::now().to_string();
    let reel = SelectReel {
        id: new_id("reel"),
        name: trimmed.to_owned(),
        fps: fps.filter(|f| f.is_finite() && *f > 1.0 && *f <= 240.0),
        items: sanitize_items(items),
        created_at: now.clone(),
        updated_at: now,
    };
    reels.push(reel.clone());
    save_selects(root, &reels)?;
    Ok(reel)
}

pub fn update_reel(
    root: &Path,
    id: &str,
    name: Option<String>,
    fps: Option<Option<f64>>,
    items: Option<Vec<SelectItem>>,
) -> Result<Option<SelectReel>> {
    let mut reels = load_selects(root)?;
    let Some(reel) = reels.iter_mut().find(|r| r.id == id) else {
        return Ok(None);
    };
    if let Some(n) = name {
        let trimmed = n.trim();
        if !trimmed.is_empty() {
            trimmed.clone_into(&mut reel.name);
        }
    }
    if let Some(f) = fps {
        reel.fps = f.filter(|v| v.is_finite() && *v > 1.0 && *v <= 240.0);
    }
    if let Some(it) = items {
        reel.items = sanitize_items(it);
    }
    reel.updated_at = Timestamp::now().to_string();
    let updated = reel.clone();
    save_selects(root, &reels)?;
    Ok(Some(updated))
}

pub fn delete_reel(root: &Path, id: &str) -> Result<bool> {
    let mut reels = load_selects(root)?;
    let before = reels.len();
    reels.retain(|r| r.id != id);
    if reels.len() == before {
        return Ok(false);
    }
    save_selects(root, &reels)?;
    Ok(true)
}

pub fn list_markers(root: &Path, cid: ContentId) -> Result<Vec<ClipMarker>> {
    let mut list = load_markers(root)?.remove(&cid).unwrap_or_default();
    list.sort_by(|a, b| {
        a.start_s
            .total_cmp(&b.start_s)
            .then_with(|| a.created_at.cmp(&b.created_at))
    });
    Ok(list)
}

pub fn all_markers(root: &Path) -> Result<BTreeMap<ContentId, Vec<ClipMarker>>> {
    load_markers(root)
}

pub fn add_marker(
    root: &Path,
    cid: ContentId,
    start_s: f64,
    duration_s: f64,
    label: String,
    note: String,
    color: String,
    author: String,
) -> Result<ClipMarker> {
    if !start_s.is_finite() || start_s < 0.0 {
        return Err(Error::BadPath("marker start_s must be non-negative".into()));
    }
    let clean_label = label.trim();
    if clean_label.is_empty() {
        return Err(Error::BadPath("marker label cannot be empty".into()));
    }
    let mut map = load_markers(root)?;
    let marker = ClipMarker {
        id: new_id("mrk"),
        content_id: cid,
        start_s,
        duration_s: if duration_s.is_finite() && duration_s > 0.0 {
            duration_s
        } else {
            0.0
        },
        label: clean_label.to_owned(),
        note: note.trim().to_owned(),
        color: if color.trim().is_empty() {
            "BLUE".into()
        } else {
            color.trim().to_ascii_uppercase()
        },
        author,
        created_at: Timestamp::now().to_string(),
    };
    let entry = map.entry(cid).or_default();
    entry.push(marker.clone());
    entry.sort_by(|a, b| a.start_s.total_cmp(&b.start_s));
    save_markers(root, &map)?;
    Ok(marker)
}

pub fn delete_marker(root: &Path, cid: ContentId, marker_id: &str) -> Result<bool> {
    let mut map = load_markers(root)?;
    let Some(list) = map.get_mut(&cid) else {
        return Ok(false);
    };
    let before = list.len();
    list.retain(|m| m.id != marker_id);
    if list.len() == before {
        return Ok(false);
    }
    if list.is_empty() {
        map.remove(&cid);
    }
    save_markers(root, &map)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_and_markers_persist_atomically_across_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let c1 = ContentId::of(b"clip-a");
        let reel = create_reel(
            dir.path(),
            "Best Drone Shots".into(),
            Some(25.0),
            vec![SelectItem {
                id: String::new(),
                content_id: c1,
                start_s: 1.5,
                end_s: 5.5,
                label: Some("Takeoff".into()),
                note: None,
            }],
        )
        .unwrap();
        assert_eq!(reel.items.len(), 1);
        assert_ne!(reel.items[0].id, "");

        let loaded = list_reels(dir.path()).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Best Drone Shots");

        let mk = add_marker(
            dir.path(),
            c1,
            2.25,
            0.0,
            "Golden hour".into(),
            "Use for intro".into(),
            "green".into(),
            "admin:me".into(),
        )
        .unwrap();
        assert_eq!(mk.color, "GREEN");
        assert_eq!(list_markers(dir.path(), c1).unwrap().len(), 1);
        assert!(delete_marker(dir.path(), c1, &mk.id).unwrap());
        assert_eq!(list_markers(dir.path(), c1).unwrap().len(), 0);
        assert!(delete_reel(dir.path(), &reel.id).unwrap());
        assert_eq!(list_reels(dir.path()).unwrap().len(), 0);
    }
}
