//! Camera and recorder inference from embedded metadata, container tags, and card/filename
//! conventions. Every inference carries its confidence level and evidence string.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tapelib_media::{MediaInspection, Probe};

/// How the camera/device identity was inferred, ordered from strongest to weakest.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CameraConfidence {
    /// Embedded make/model or recorder tag directly in file metadata (EXIF/QuickTime/BWF/XMP).
    Metadata,
    /// Container or stream encoder/device tags from deep media inspection.
    ContainerTag,
    /// Camera-specific SD card folder layout or filename pattern (e.g. `hdz_*.ts`, `100GOPRO`).
    CardSignature,
    /// Propagated from another file on the same card/ingest.
    CardContext,
    /// Fallback carrier volume label.
    CarrierLabel,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraInference {
    pub name: String,
    pub make: Option<String>,
    pub model: Option<String>,
    pub confidence: CameraConfidence,
    pub evidence: String,
}

fn clean(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_owned())
    }
}

/// Combines `make` and `model` without duplicating a make prefix already present in `model`
/// (e.g. `make="Canon"`, `model="Canon EOS R5"` → `"Canon EOS R5"`).
#[must_use]
pub fn combine_make_model(make: Option<&str>, model: Option<&str>) -> Option<String> {
    let make = make.and_then(clean);
    let model = model.and_then(clean);
    match (make, model) {
        (Some(mk), Some(md)) => {
            if md
                .to_ascii_lowercase()
                .starts_with(&mk.to_ascii_lowercase())
            {
                Some(md)
            } else {
                Some(format!("{mk} {md}"))
            }
        }
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

const BUILTIN: &str = include_str!("../devices.toml");

/// The device signatures (`devices.toml`): data, so a new device never needs code.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signatures {
    #[serde(default)]
    tag: Vec<TagRule>,
    #[serde(default)]
    signature: Vec<PathRule>,
    #[serde(default)]
    layout: Vec<LayoutRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TagRule {
    needle: String,
    make: String,
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PathRule {
    name: String,
    make: String,
    model: Option<String>,
    evidence: String,
    #[serde(rename = "match")]
    any: Vec<Match>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutRule {
    label: String,
    #[serde(default)]
    generic: bool,
    #[serde(rename = "match")]
    any: Vec<Match>,
}

/// One set of conditions on a path; all given ones must hold.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Match {
    stem_prefix: Option<String>,
    #[serde(default)]
    min_digits: usize,
    stem_starts_with: Option<String>,
    #[serde(default)]
    ext: Vec<String>,
    dir_contains: Option<String>,
    dir_starts_with: Option<String>,
    dir_ends_with: Option<String>,
    dir_ext: Option<String>,
    dir_prefix: Option<String>,
    #[serde(default)]
    dir_min_digits: usize,
    #[serde(default)]
    dirs_all: Vec<String>,
    path_contains: Option<String>,
}

/// A path split the way the rules look at it (lowercase, `/`-separated).
struct PathParts<'a> {
    low: &'a str,
    dirs: Vec<&'a str>,
    stem: &'a str,
    ext: &'a str,
}

impl<'a> PathParts<'a> {
    fn new(low: &'a str) -> Self {
        let dirs = low.rsplit_once('/').map_or(Vec::new(), |(d, _)| {
            d.split('/').filter(|s| !s.is_empty()).collect()
        });
        let file = low.rsplit('/').next().unwrap_or(low);
        let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
        Self {
            low,
            dirs,
            stem,
            ext,
        }
    }
}

impl Match {
    fn hits(&self, p: &PathParts<'_>) -> bool {
        let any_dir = |f: &dyn Fn(&str) -> bool| p.dirs.iter().any(|d| f(d));
        self.stem_prefix
            .as_deref()
            .is_none_or(|pre| has_digits_after(p.stem, pre, self.min_digits))
            && self
                .stem_starts_with
                .as_deref()
                .is_none_or(|s| p.stem.starts_with(s))
            && (self.ext.is_empty() || self.ext.iter().any(|e| e == p.ext))
            && self
                .dir_contains
                .as_deref()
                .is_none_or(|s| any_dir(&|d| d.contains(s)))
            && self
                .dir_starts_with
                .as_deref()
                .is_none_or(|s| any_dir(&|d| d.starts_with(s)))
            && self
                .dir_ends_with
                .as_deref()
                .is_none_or(|s| any_dir(&|d| d.ends_with(s)))
            && self
                .dir_ext
                .as_deref()
                .is_none_or(|x| any_dir(&|d| d.rsplit_once('.').is_some_and(|(_, e)| e == x)))
            && self
                .dir_prefix
                .as_deref()
                .is_none_or(|pre| any_dir(&|d| has_digits_after(d, pre, self.dir_min_digits)))
            && self
                .dirs_all
                .iter()
                .all(|want| p.dirs.contains(&want.as_str()))
            && self
                .path_contains
                .as_deref()
                .is_none_or(|s| p.low.contains(s))
    }
}

impl Signatures {
    /// Parses signatures in the `devices.toml` format.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    /// The signatures shipped with tapelib (`crates/tapelib-organize/devices.toml`; a unit
    /// test proves it parses, so the empty fallback never applies in a release).
    pub fn builtin() -> &'static Self {
        static S: std::sync::OnceLock<Signatures> = std::sync::OnceLock::new();
        S.get_or_init(|| {
            Self::from_toml(BUILTIN).unwrap_or(Self {
                tag: Vec::new(),
                signature: Vec::new(),
                layout: Vec::new(),
            })
        })
    }

    fn tag(&self, tag_key: &str, tag_val: &str) -> Option<CameraInference> {
        let low = tag_val.to_ascii_lowercase();
        self.tag
            .iter()
            .find(|r| low.contains(&r.needle))
            .map(|r| CameraInference {
                name: combine_make_model(Some(&r.make), r.model.as_deref())
                    .unwrap_or_else(|| r.make.clone()),
                make: Some(r.make.clone()),
                model: r.model.clone(),
                confidence: CameraConfidence::ContainerTag,
                evidence: format!("tag {tag_key}={tag_val}"),
            })
    }

    fn path(&self, path: &str) -> Option<CameraInference> {
        let low = path.replace('\\', "/").to_ascii_lowercase();
        let parts = PathParts::new(&low);
        self.signature
            .iter()
            .find(|r| r.any.iter().any(|m| m.hits(&parts)))
            .map(|r| CameraInference {
                name: r.name.clone(),
                make: Some(r.make.clone()),
                model: r.model.clone(),
                confidence: CameraConfidence::CardSignature,
                evidence: r.evidence.clone(),
            })
    }

    fn layout(&self, path: &str) -> Option<&LayoutRule> {
        let low = path.replace('\\', "/").to_ascii_lowercase();
        let parts = PathParts::new(&low);
        self.layout
            .iter()
            .find(|r| r.any.iter().any(|m| m.hits(&parts)))
    }
}

fn infer_vendor_from_tag(tag_key: &str, tag_val: &str) -> Option<CameraInference> {
    Signatures::builtin().tag(tag_key, tag_val)
}

/// Infers the camera or recorder from a catalog [`Probe`] (`make`, `model`, `bwf_originator`,
/// `software`, `encoder`).
#[must_use]
pub fn infer_from_probe(probe: &Probe) -> Option<CameraInference> {
    let make = probe.text("make").and_then(clean);
    let model = probe.text("model").and_then(clean);
    if let Some(name) = combine_make_model(make.as_deref(), model.as_deref()) {
        let mut parts = Vec::new();
        if let Some(mk) = &make {
            parts.push(format!("make={mk}"));
        }
        if let Some(md) = &model {
            parts.push(format!("model={md}"));
        }
        return Some(CameraInference {
            name,
            make,
            model,
            confidence: CameraConfidence::Metadata,
            evidence: parts.join(", "),
        });
    }
    if let Some(orig) = probe.text("bwf_originator").and_then(clean) {
        return Some(CameraInference {
            name: orig.clone(),
            make: None,
            model: Some(orig.clone()),
            confidence: CameraConfidence::Metadata,
            evidence: format!("bwf_originator={orig}"),
        });
    }
    for key in ["software", "encoder", "handler_name", "compressor"] {
        if let Some(val) = probe.text(key).and_then(clean)
            && let Some(inf) = infer_vendor_from_tag(key, &val)
        {
            return Some(inf);
        }
    }
    None
}

/// Infers the camera or recorder from deep [`MediaInspection`] container/stream tags.
#[must_use]
pub fn infer_from_media(media: &MediaInspection) -> Option<CameraInference> {
    let mut all_tags: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, v) in &media.tags {
        all_tags.entry(k.as_str()).or_insert(v.as_str());
    }
    for v in &media.video {
        for (k, val) in &v.tags {
            all_tags.entry(k.as_str()).or_insert(val.as_str());
        }
    }

    let make = all_tags
        .get("device-manufacturer")
        .or_else(|| all_tags.get("com.apple.quicktime.make"))
        .or_else(|| all_tags.get("make"))
        .copied()
        .and_then(clean);
    let model = all_tags
        .get("device-model")
        .or_else(|| all_tags.get("com.apple.quicktime.model"))
        .or_else(|| all_tags.get("model"))
        .copied()
        .and_then(clean);
    if let Some(name) = combine_make_model(make.as_deref(), model.as_deref()) {
        return Some(CameraInference {
            name,
            make,
            model,
            confidence: CameraConfidence::Metadata,
            evidence: "container device tags".into(),
        });
    }

    for key in [
        "application-name",
        "encoder",
        "comment",
        "title",
        "artist",
        "organization",
        "video-codec",
    ] {
        if let Some(&val) = all_tags.get(key)
            && let Some(inf) = infer_vendor_from_tag(key, val)
        {
            return Some(inf);
        }
    }
    None
}

fn has_digits_after(s: &str, prefix: &str, min_digits: usize) -> bool {
    let Some(rest) = s.strip_prefix(prefix) else {
        return false;
    };
    let n = rest.bytes().take_while(u8::is_ascii_digit).count();
    n >= min_digits
}

/// Infers camera/recorder from SD card directory structure and filename conventions
/// ([`Signatures`]).
#[must_use]
pub fn infer_from_path(path: &str) -> Option<CameraInference> {
    Signatures::builtin().path(path)
}

/// Detects a recognizable SD card folder/file structure label across a set of file paths.
#[must_use]
pub fn detect_card_structure<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut counts: BTreeMap<(&str, bool), usize> = BTreeMap::new();
    for p in paths {
        if let Some(r) = Signatures::builtin().layout(p) {
            *counts.entry((r.label.as_str(), r.generic)).or_default() += 1;
        }
    }
    counts
        .into_iter()
        // Prefer specific camera structures over generic ones, then the most files.
        .max_by(|a, b| b.0.1.cmp(&a.0.1).then_with(|| a.1.cmp(&b.1)))
        .map(|((k, _), _)| k.to_owned())
}

/// Best camera inference for a single file, combining probe metadata, deep inspection, path
/// signatures, and optional carrier label fallback.
#[must_use]
pub fn infer_file(
    path: &str,
    probe: Option<&Probe>,
    media: Option<&MediaInspection>,
    carrier_label: Option<&str>,
) -> Option<CameraInference> {
    if let Some(inf) = probe.and_then(infer_from_probe) {
        return Some(inf);
    }
    if let Some(inf) = media.and_then(infer_from_media) {
        return Some(inf);
    }
    if let Some(inf) = infer_from_path(path) {
        return Some(inf);
    }
    carrier_label.and_then(clean).map(|label| CameraInference {
        name: format!("carrier:{label}"),
        make: None,
        model: None,
        confidence: CameraConfidence::CarrierLabel,
        evidence: format!("carrier label={label}"),
    })
}

/// Picks the best inferred camera across all files on a card (strongest confidence first, then
/// highest file count).
#[must_use]
pub fn infer_card_camera(
    files: &[(&str, Option<&Probe>, Option<&MediaInspection>)],
) -> Option<CameraInference> {
    let mut best: BTreeMap<(CameraConfidence, String), (usize, CameraInference)> = BTreeMap::new();
    for &(path, probe, media) in files {
        if let Some(inf) = infer_file(path, probe, media, None) {
            let key = (inf.confidence, inf.name.clone());
            best.entry(key)
                .and_modify(|(n, _)| *n += 1)
                .or_insert((1, inf));
        }
    }
    // Lower enum discriminant = higher confidence; break ties by highest count.
    best.into_iter()
        .min_by(|((ca, _), (na, _)), ((cb, _), (nb, _))| ca.cmp(cb).then_with(|| nb.cmp(na)))
        .map(|(_, (_, inf))| inf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapelib_media::field::Val;

    #[test]
    fn dedupes_make_in_model() {
        let mut p = Probe::default();
        p.fields.insert("make".into(), Val::Text("Canon".into()));
        p.fields
            .insert("model".into(), Val::Text("Canon EOS R5".into()));
        let c = infer_from_probe(&p).expect("camera");
        assert_eq!(c.name, "Canon EOS R5");
        assert_eq!(c.confidence, CameraConfidence::Metadata);
    }

    #[test]
    fn builtin_signatures_parse() {
        let s = Signatures::from_toml(BUILTIN).expect("devices.toml");
        assert!(!s.tag.is_empty() && !s.signature.is_empty() && !s.layout.is_empty());
    }

    #[test]
    fn signatures_cover_the_former_rules() {
        let name = |p: &str| infer_from_path(p).map(|c| c.name);
        for (p, want) in [
            ("DJI_0001.MP4", "DJI"),
            ("DCIM/100MEDIA/DJI0042.JPG", "DJI"),
            ("DJIG0007.mp4", "DJI Goggles"),
            ("AvatarG0001.mp4", "Walksnail Avatar"),
            ("DCIM/Camera01/VID_20260101.lrv", "Insta360"),
            ("XDROOT/Clip/C0001.MXF", "Sony"),
            ("DCIM/100CANON/MVI_0002.MP4", "Canon"),
            ("A001.RDC/A001_C001.R3D", "RED"),
            ("A001.RDC/clip.mov", "RED"),
            ("ZOOM0001/ZOOM0001_LR.WAV", "Zoom"),
            ("PXL_20261219_120000.mp4", "Google Pixel"),
        ] {
            assert_eq!(name(p).as_deref(), Some(want), "{p}");
        }
        assert_eq!(name("notes/readme.txt"), None);
        assert_eq!(
            detect_card_structure(["DCIM/100GOPRO/GX010042.MP4", "DCIM/x.jpg", "DCIM/y.jpg"])
                .as_deref(),
            Some("GoPro (DCIM/GOPRO)"),
            "specific beats generic"
        );
        assert_eq!(
            detect_card_structure(["DCIM/x.jpg"]).as_deref(),
            Some("DCIM camera card")
        );
    }

    #[test]
    fn infers_hdzero_and_camera_signatures() {
        let c = infer_from_path("hdz_0179.ts").expect("hdzero");
        assert_eq!(c.name, "HDZero DVR");
        assert_eq!(c.confidence, CameraConfidence::CardSignature);

        let g = infer_from_path("DCIM/100GOPRO/GX010042.MP4").expect("gopro");
        assert_eq!(g.name, "GoPro");

        let s = infer_from_path("PRIVATE/M4ROOT/CLIP/C0001.MP4").expect("sony");
        assert_eq!(s.name, "Sony");
    }
}
