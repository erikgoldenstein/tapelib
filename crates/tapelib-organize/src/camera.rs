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

fn infer_vendor_from_tag(tag_key: &str, tag_val: &str) -> Option<CameraInference> {
    let low = tag_val.to_ascii_lowercase();
    let known: &[(&str, &str, Option<&str>)] = &[
        ("gopro", "GoPro", None),
        ("dji", "DJI", None),
        ("insta360", "Insta360", None),
        ("hdzero", "HDZero", Some("DVR")),
        ("walksnail", "Walksnail", Some("Avatar")),
        ("blackmagic", "Blackmagic", None),
        ("sony", "Sony", None),
        ("xavc", "Sony", Some("XAVC")),
        ("canon", "Canon", None),
        ("nikon", "Nikon", None),
        ("fujifilm", "Fujifilm", None),
        ("panasonic", "Panasonic", None),
        ("lumix", "Panasonic", Some("Lumix")),
        ("iphone", "Apple", Some("iPhone")),
        ("apple", "Apple", None),
        ("pixel", "Google", Some("Pixel")),
        ("sound devices", "Sound Devices", None),
        ("mixpre", "Sound Devices", Some("MixPre")),
        ("zoom", "Zoom", None),
        ("tascam", "Tascam", None),
        ("red digital", "RED", None),
        ("arri", "ARRI", None),
    ];
    for &(needle, make, model) in known {
        if low.contains(needle) {
            let name = combine_make_model(Some(make), model).unwrap_or_else(|| make.to_owned());
            return Some(CameraInference {
                name,
                make: Some(make.to_owned()),
                model: model.map(str::to_owned),
                confidence: CameraConfidence::ContainerTag,
                evidence: format!("tag {tag_key}={tag_val}"),
            });
        }
    }
    None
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

/// Infers camera/recorder from SD card directory structure and filename conventions.
#[must_use]
pub fn infer_from_path(path: &str) -> Option<CameraInference> {
    let norm = path.replace('\\', "/");
    let low = norm.to_ascii_lowercase();
    let dirs: Vec<&str> = low.rsplit_once('/').map_or(Vec::new(), |(d, _)| {
        d.split('/').filter(|s| !s.is_empty()).collect()
    });
    let file = low.rsplit('/').next().unwrap_or(&low);
    let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));

    let make_sig = |name: &str, make: &str, model: Option<&str>, ev: &str| CameraInference {
        name: name.to_owned(),
        make: Some(make.to_owned()),
        model: model.map(str::to_owned),
        confidence: CameraConfidence::CardSignature,
        evidence: ev.to_owned(),
    };

    // HDZero FPV DVR (`hdz_0179.ts` / `hdz_0179.mp4`)
    if (has_digits_after(stem, "hdz_", 3) && matches!(ext, "ts" | "mp4" | "mov"))
        || dirs.iter().any(|d| d.contains("hdzero"))
    {
        return Some(make_sig(
            "HDZero DVR",
            "HDZero",
            Some("DVR"),
            "filename pattern hdz_*.ts",
        ));
    }

    // Walksnail Avatar FPV (`AvatarG0001.mp4`, `AvatarS0001.mp4`)
    if (has_digits_after(stem, "avatarg", 3) || has_digits_after(stem, "avatars", 3))
        && matches!(ext, "mp4" | "ts")
    {
        return Some(make_sig(
            "Walksnail Avatar",
            "Walksnail",
            Some("Avatar"),
            "filename pattern Avatar*.mp4",
        ));
    }

    // DJI Goggles / FPV / Drones / Action
    if has_digits_after(stem, "djig", 3) {
        return Some(make_sig(
            "DJI Goggles",
            "DJI",
            Some("Goggles"),
            "filename pattern DJIG*",
        ));
    }
    if has_digits_after(stem, "dji_", 4)
        || dirs.iter().any(|d| d.starts_with("dji_"))
        || (dirs.contains(&"100media") && stem.starts_with("dji"))
    {
        return Some(make_sig(
            "DJI",
            "DJI",
            None,
            "filename/folder pattern DJI_*",
        ));
    }

    // GoPro
    if dirs.iter().any(|d| d.ends_with("gopro"))
        || ((has_digits_after(stem, "gx", 6)
            || has_digits_after(stem, "gh", 6)
            || has_digits_after(stem, "gp", 6)
            || has_digits_after(stem, "gopr", 4)
            || has_digits_after(stem, "gl", 6))
            && matches!(ext, "mp4" | "lrv" | "thm" | "jpg"))
    {
        return Some(make_sig(
            "GoPro",
            "GoPro",
            None,
            "GoPro DCIM/filename pattern",
        ));
    }

    // Insta360
    if ext == "insv"
        || ext == "insp"
        || (stem.starts_with("vid_") && dirs.contains(&"camera01") && ext == "lrv")
    {
        return Some(make_sig(
            "Insta360",
            "Insta360",
            None,
            "Insta360 .insv/.insp container",
        ));
    }

    // Sony Alpha / FX / XAVC
    if (dirs.contains(&"m4root") && dirs.contains(&"clip"))
        || dirs.contains(&"xdroot")
        || dirs.iter().any(|d| d.ends_with("msdcf"))
        || ext == "arw"
    {
        return Some(make_sig(
            "Sony",
            "Sony",
            None,
            "Sony M4ROOT/MSDCF/ARW card layout",
        ));
    }

    // Canon
    if dirs.iter().any(|d| d.ends_with("canon"))
        || dirs.contains(&"eosmisc")
        || matches!(ext, "cr2" | "cr3")
        || (has_digits_after(stem, "mvi_", 4) && matches!(ext, "mp4" | "mov"))
    {
        return Some(make_sig(
            "Canon",
            "Canon",
            None,
            "Canon DCIM/CR2/CR3/MVI layout",
        ));
    }

    // Nikon
    if dirs
        .iter()
        .any(|d| d.ends_with("nikon") || d.contains("ncz_"))
        || ext == "nef"
    {
        return Some(make_sig("Nikon", "Nikon", None, "Nikon DCIM/NEF layout"));
    }

    // Fujifilm
    if dirs.iter().any(|d| d.ends_with("_fuji"))
        || ext == "raf"
        || (has_digits_after(stem, "dscf", 4) && matches!(ext, "mov" | "mp4" | "jpg" | "raf"))
    {
        return Some(make_sig(
            "Fujifilm",
            "Fujifilm",
            None,
            "Fujifilm DCIM/DSCF/RAF layout",
        ));
    }

    // Panasonic / Lumix
    if dirs.iter().any(|d| d.ends_with("_pana"))
        || ext == "rw2"
        || (has_digits_after(stem, "pana", 4) && matches!(ext, "mov" | "mp4"))
    {
        return Some(make_sig(
            "Panasonic",
            "Panasonic",
            None,
            "Panasonic DCIM/RW2 layout",
        ));
    }

    // Blackmagic Design
    if ext == "braw" {
        return Some(make_sig(
            "Blackmagic",
            "Blackmagic Design",
            None,
            "Blackmagic RAW (.braw)",
        ));
    }

    // RED
    if ext == "r3d"
        || dirs.iter().any(|d| {
            std::path::Path::new(d)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("rdc"))
        })
    {
        return Some(make_sig("RED", "RED", None, "RED R3D/RDC card layout"));
    }

    // Apple iPhone/iPad
    if dirs.iter().any(|d| d.ends_with("apple")) {
        return Some(make_sig("Apple", "Apple", None, "Apple DCIM layout"));
    }

    // Google Pixel
    if has_digits_after(stem, "pxl_", 8) {
        return Some(make_sig(
            "Google Pixel",
            "Google",
            Some("Pixel"),
            "filename pattern PXL_*",
        ));
    }

    // Zoom audio recorder
    if has_digits_after(stem, "zoom", 4) || dirs.iter().any(|d| has_digits_after(d, "zoom", 4)) {
        return Some(make_sig(
            "Zoom",
            "Zoom",
            None,
            "Zoom recorder folder/filename layout",
        ));
    }

    None
}

/// Detects a recognizable SD card folder/file structure label across a set of file paths.
#[must_use]
pub fn detect_card_structure<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for p in paths {
        let low = p.replace('\\', "/").to_ascii_lowercase();
        let file = low.rsplit('/').next().unwrap_or(&low);
        let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
        let label = if low.contains("private/m4root/clip") {
            Some("Sony XAVC (PRIVATE/M4ROOT)")
        } else if low.contains("xdroot/") {
            Some("Sony XDCAM (XDROOT)")
        } else if low.contains("gopro/") {
            Some("GoPro (DCIM/GOPRO)")
        } else if low.contains("canon/") || low.contains("eosmisc/") {
            Some("Canon (DCIM/CANON)")
        } else if low.contains("nikon/") || low.contains("ncz_/") {
            Some("Nikon (DCIM/NIKON)")
        } else if low.contains("_fuji/") {
            Some("Fujifilm (DCIM/FUJI)")
        } else if low.contains("_pana/") {
            Some("Panasonic (DCIM/PANA)")
        } else if low.contains("apple/") {
            Some("Apple (DCIM/APPLE)")
        } else if has_digits_after(stem, "hdz_", 3) && matches!(ext, "ts" | "mp4") {
            Some("HDZero DVR (hdz_*.ts)")
        } else if has_digits_after(stem, "avatarg", 3) || has_digits_after(stem, "avatars", 3) {
            Some("Walksnail Avatar DVR")
        } else if has_digits_after(stem, "djig", 3) {
            Some("DJI Goggles DVR")
        } else if has_digits_after(stem, "dji_", 4) {
            Some("DJI (DJI_*)")
        } else if ext == "braw" {
            Some("Blackmagic RAW")
        } else if ext == "r3d" || low.contains(".rdc/") {
            Some("RED (RDC/R3D)")
        } else if ext == "insv" {
            Some("Insta360")
        } else if low.contains("dcim/") {
            Some("DCIM camera card")
        } else {
            None
        };
        if let Some(l) = label {
            *counts.entry(l).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by(|a, b| {
            // Prefer specific camera structures over generic "DCIM camera card".
            let a_gen = a.0 == "DCIM camera card";
            let b_gen = b.0 == "DCIM camera card";
            b_gen.cmp(&a_gen).then_with(|| a.1.cmp(&b.1))
        })
        .map(|(k, _)| k.to_owned())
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
