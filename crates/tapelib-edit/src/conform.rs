//! Resolution-independent conform & proxy-switching engine for OTIO and FCP7 XML.
//!
//! Handles both:
//! - **Proxy → Original conformance** (before full-quality rendering on `g0`)
//! - **Proxy → Proxy quality switching** (e.g. `h264-intra-quarter` ↔ `h264-intra-half`)
//!
//! Preserves cuts, gaps, timecodes, speed changes, grading metadata, AND spatial transforms
//! (zoom/scale, position, rotation, anchor points, crops, and keyframes) across different
//! proxy resolutions — including FilmCraft's source-pixel `metadata.filmcraft` Motion anchor
//! coordinates (PLAN.md §Phase 0.11).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tapelib_core::id::ContentId;

use crate::transform::{
    ClipTransform, Crop, Dimensions, TransformKeyframe, pixel_to_normalized, rescale_point,
};

/// Geometry and destination media target for one resolved clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTarget {
    pub id: ContentId,
    /// Destination URL (`file:///...` or relative path).
    pub target_url: String,
    /// Dimensions of the camera original (preserved even when originals are offline).
    pub original_dims: Option<Dimensions>,
    /// Dimensions of the media representation the edit was cut on (proxy or prior original).
    pub source_dims: Option<Dimensions>,
    /// Dimensions of the target media representation (`original_dims` on conform, or new proxy dims on switch).
    pub target_dims: Option<Dimensions>,
}

/// Summary of what a conform or proxy-switch pass modified.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConformReport {
    pub clips_updated: usize,
    pub transforms_rescaled: usize,
    pub warnings: Vec<String>,
}

/// Rewrites every clip reference in an OTIO timeline to its target (original or new proxy
/// quality) and rescales editor-specific source-pixel spatial metadata (`metadata.filmcraft`,
/// `available_image_bounds`) while recording canonical normalized geometry in `metadata.tapelib`.
///
/// Refuses loudly if any media reference cannot be resolved, or if pixel-space motion transforms
/// exist without known source/target dimensions.
pub fn conform_otio(
    timeline: &mut Value,
    resolver: &dyn Fn(&str) -> Result<MediaTarget, String>,
) -> Result<ConformReport, Vec<String>> {
    let mut report = ConformReport::default();
    let mut errors = Vec::new();
    walk_otio_clips(timeline, resolver, &mut report, &mut errors);
    if errors.is_empty() {
        Ok(report)
    } else {
        Err(errors)
    }
}

fn walk_otio_clips(
    v: &mut Value,
    resolver: &dyn Fn(&str) -> Result<MediaTarget, String>,
    report: &mut ConformReport,
    errors: &mut Vec<String>,
) {
    match v {
        Value::Object(obj) => {
            if obj
                .get("OTIO_SCHEMA")
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("Clip"))
            {
                conform_otio_clip(obj, resolver, report, errors);
                return;
            }
            for (_, child) in obj.iter_mut() {
                walk_otio_clips(child, resolver, report, errors);
            }
        }
        Value::Array(arr) => {
            for child in arr.iter_mut() {
                walk_otio_clips(child, resolver, report, errors);
            }
        }
        _ => {}
    }
}

fn active_ref_url(clip: &Map<String, Value>) -> Option<String> {
    if let Some(m) = clip.get("media_references").and_then(Value::as_object) {
        let key = clip
            .get("active_media_reference_key")
            .and_then(Value::as_str)
            .unwrap_or("DEFAULT_MEDIA");
        let mr = m.get(key).or_else(|| m.values().next())?;
        return mr
            .get("target_url")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    clip.get("media_reference")
        .and_then(|m| m.get("target_url"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn active_ref_bounds(clip: &Map<String, Value>) -> Option<Dimensions> {
    let mr = if let Some(m) = clip.get("media_references").and_then(Value::as_object) {
        let key = clip
            .get("active_media_reference_key")
            .and_then(Value::as_str)
            .unwrap_or("DEFAULT_MEDIA");
        m.get(key).or_else(|| m.values().next())?
    } else {
        clip.get("media_reference")?
    };
    parse_box2d_dims(mr.get("available_image_bounds")?)
}

fn parse_box2d_dims(v: &Value) -> Option<Dimensions> {
    let min_x = v.pointer("/min/x").and_then(Value::as_f64).unwrap_or(0.0);
    let min_y = v.pointer("/min/y").and_then(Value::as_f64).unwrap_or(0.0);
    let max_x = v.pointer("/max/x").and_then(Value::as_f64)?;
    let max_y = v.pointer("/max/y").and_then(Value::as_f64)?;
    let w = (max_x - min_x).round();
    let h = (max_y - min_y).round();
    if w > 0.0 && h > 0.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(Dimensions::new(w as u32, h as u32))
    } else {
        None
    }
}

fn tapelib_meta_dims(clip: &Map<String, Value>, key: &str) -> Option<Dimensions> {
    let v = clip
        .get("metadata")
        .and_then(|m| m.get("tapelib"))
        .and_then(|t| t.get(key))?;
    serde_json::from_value(v.clone()).ok()
}

fn conform_otio_clip(
    clip: &mut Map<String, Value>,
    resolver: &dyn Fn(&str) -> Result<MediaTarget, String>,
    report: &mut ConformReport,
    errors: &mut Vec<String>,
) {
    let Some(url) = active_ref_url(clip) else {
        return;
    };
    let target = match resolver(&url) {
        Ok(t) => t,
        Err(e) => {
            errors.push(e);
            return;
        }
    };

    // Source geometry precedence:
    // 1. Tapelib metadata recorded during checkout / previous proxy switch
    // 2. OTIO `available_image_bounds` on the active ExternalReference
    // 3. Optional `__p<W>x<H>` hint embedded in filename
    // 4. Resolver's `source_dims` (manifest.json / catalog proxy record)
    let src_dims = tapelib_meta_dims(clip, "active_dims")
        .or_else(|| tapelib_meta_dims(clip, "proxy_dims"))
        .or_else(|| active_ref_bounds(clip))
        .or_else(|| crate::proxy_dims_of(&url))
        .or(target.source_dims);

    let dst_dims = target.target_dims.or(target.original_dims);

    // Extract normalized transform BEFORE rescaling filmcraft pixels (so normalized values are
    // computed cleanly against `src_dims`).
    let normalized_tf = extract_otio_transform_map(clip, src_dims);

    // Rewrite every ExternalReference on this clip.
    if let Some(m) = clip
        .get_mut("media_references")
        .and_then(Value::as_object_mut)
    {
        for mr in m.values_mut() {
            rewrite_external_ref(mr, &target, dst_dims);
        }
    }
    if let Some(mr) = clip.get_mut("media_reference") {
        rewrite_external_ref(mr, &target, dst_dims);
    }
    report.clips_updated += 1;

    // Rescale FilmCraft private pixel-space metadata if present.
    if let Some(fc) = clip
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .and_then(|m| m.get_mut("filmcraft"))
        && filmcraft_has_pixel_coords(fc)
    {
        match (src_dims, dst_dims) {
            (Some(src), Some(dst)) if src.is_valid() && dst.is_valid() => {
                if src != dst {
                    let count = rescale_filmcraft_value(fc, src, dst);
                    if count > 0 {
                        report.transforms_rescaled += 1;
                    }
                }
            }
            _ => {
                errors.push(format!(
                    "{url}: clip has pixel-space filmcraft motion coordinates, but source ({src_dims:?}) or target ({dst_dims:?}) dimensions are unknown"
                ));
                return;
            }
        }
    }

    // Persist canonical resolution-independent Tapelib metadata on the clip (even offline).
    let meta = clip
        .entry("metadata")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(meta_obj) = meta.as_object_mut() {
        let mut tl = meta_obj
            .get("tapelib")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        tl.insert("content".into(), Value::String(target.id.to_string()));
        if let Some(orig) = target.original_dims.or_else(|| {
            tl.get("original_dims")
                .and_then(|v| serde_json::from_value::<Dimensions>(v.clone()).ok())
        }) {
            tl.insert("original_dims".into(), json!(orig));
        }
        if let Some(dst) = dst_dims {
            tl.insert("active_dims".into(), json!(dst));
        }
        if let Some(tf) = normalized_tf
            && !tf.is_identity()
        {
            tl.insert("transform".into(), json!(tf));
        }
        meta_obj.insert("tapelib".into(), Value::Object(tl));
    }
}

fn rewrite_external_ref(mr: &mut Value, target: &MediaTarget, dst_dims: Option<Dimensions>) {
    let Some(o) = mr.as_object_mut() else {
        return;
    };
    if !o
        .get("OTIO_SCHEMA")
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("ExternalReference"))
    {
        return;
    }
    o.insert(
        "target_url".into(),
        Value::String(target.target_url.clone()),
    );
    if let Some(dst) = dst_dims
        && o.contains_key("available_image_bounds")
    {
        o.insert(
            "available_image_bounds".into(),
            json!({
                "OTIO_SCHEMA": "Box2d.1",
                "min": { "OTIO_SCHEMA": "V2d.1", "x": 0.0, "y": 0.0 },
                "max": { "OTIO_SCHEMA": "V2d.1", "x": f64::from(dst.width), "y": f64::from(dst.height) }
            }),
        );
    }
}

/// Returns true if a `metadata.filmcraft` object carries pixel-space motion/crop coordinates
/// (`anchor`, `anchor_point`, `anchorPoint`, `position_px`, `crop_px`, etc.).
fn filmcraft_has_pixel_coords(v: &Value) -> bool {
    match v {
        Value::Object(o) => {
            for (k, val) in o {
                if is_pixel_point_key(k) || is_pixel_crop_key(k) {
                    return true;
                }
                if filmcraft_has_pixel_coords(val) {
                    return true;
                }
            }
            false
        }
        Value::Array(arr) => arr.iter().any(filmcraft_has_pixel_coords),
        _ => false,
    }
}

fn is_pixel_point_key(k: &str) -> bool {
    matches!(
        k,
        "anchor"
            | "anchor_point"
            | "anchorPoint"
            | "anchor_px"
            | "position_px"
            | "center_px"
            | "pivot"
            | "pivot_px"
    )
}

fn is_pixel_crop_key(k: &str) -> bool {
    matches!(k, "crop_px" | "cropPixels")
}

/// Rescales pixel-space points, pixel crops, and any keyframe curves nested under them inside
/// `metadata.filmcraft`. Returns the number of numeric coordinate entries rescaled.
fn rescale_filmcraft_value(v: &mut Value, src: Dimensions, dst: Dimensions) -> usize {
    let mut n = 0;
    match v {
        Value::Object(o) => {
            for (k, val) in o.iter_mut() {
                if is_pixel_point_key(k) {
                    n += rescale_point_or_curve(val, src, dst);
                } else if is_pixel_crop_key(k) {
                    n += rescale_crop_px(val, src, dst);
                } else if k == "motion" || k == "transform" {
                    // Inside a `motion` / `transform` block, also rescale `position` if it is
                    // explicitly marked pixel-space (`units == "pixels"`) OR if values exceed
                    // normalized `[-2.0, 2.0]` bounds (classic source-pixel position).
                    n += rescale_motion_block(val, src, dst);
                } else {
                    n += rescale_filmcraft_value(val, src, dst);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                n += rescale_filmcraft_value(item, src, dst);
            }
        }
        _ => {}
    }
    n
}

fn rescale_motion_block(v: &mut Value, src: Dimensions, dst: Dimensions) -> usize {
    let Some(o) = v.as_object_mut() else {
        return 0;
    };
    let explicit_px = o
        .get("units")
        .and_then(Value::as_str)
        .is_some_and(|u| u.eq_ignore_ascii_case("pixels") || u.eq_ignore_ascii_case("px"));
    let mut n = 0;
    for (k, val) in o.iter_mut() {
        if is_pixel_point_key(k) {
            n += rescale_point_or_curve(val, src, dst);
        } else if is_pixel_crop_key(k) {
            n += rescale_crop_px(val, src, dst);
        } else if k == "position" && (explicit_px || looks_like_pixel_point(val)) {
            n += rescale_point_or_curve(val, src, dst);
        } else if k == "keyframes" {
            if let Some(arr) = val.as_array_mut() {
                for kf in arr.iter_mut() {
                    n += rescale_motion_block(kf, src, dst);
                }
            }
        } else {
            n += rescale_filmcraft_value(val, src, dst);
        }
    }
    n
}

fn looks_like_pixel_point(v: &Value) -> bool {
    if let Some((x, y)) = read_point(v) {
        return x.abs() > 2.0 || y.abs() > 2.0;
    }
    if let Some(o) = v.as_object() {
        if let Some(val) = o.get("value")
            && looks_like_pixel_point(val)
        {
            return true;
        }
        if let Some(kfs) = o.get("keyframes").and_then(Value::as_array) {
            return kfs.iter().any(|k| {
                k.get("value").is_some_and(looks_like_pixel_point) || looks_like_pixel_point(k)
            });
        }
    }
    false
}

fn rescale_point_or_curve(v: &mut Value, src: Dimensions, dst: Dimensions) -> usize {
    if let Some(pt) = read_point(v) {
        let next = rescale_point(pt, src, dst);
        write_point(v, next);
        return 1;
    }
    let mut n = 0;
    if let Some(o) = v.as_object_mut() {
        if let Some(val) = o.get_mut("value") {
            n += rescale_point_or_curve(val, src, dst);
        }
        if let Some(kfs) = o.get_mut("keyframes").and_then(Value::as_array_mut) {
            for kf in kfs.iter_mut() {
                if let Some(val) = kf.get_mut("value") {
                    n += rescale_point_or_curve(val, src, dst);
                } else {
                    n += rescale_point_or_curve(kf, src, dst);
                }
            }
        }
    } else if let Some(arr) = v.as_array_mut() {
        // Array of keyframes `[{time, value: [x, y]}]`
        for item in arr.iter_mut() {
            if let Some(val) = item.get_mut("value") {
                n += rescale_point_or_curve(val, src, dst);
            }
        }
    }
    n
}

fn rescale_crop_px(v: &mut Value, src: Dimensions, dst: Dimensions) -> usize {
    let (sx, sy) = src.scale_to(dst);
    if let Some(o) = v.as_object_mut() {
        let mut n = 0;
        for (k, scale) in [("left", sx), ("right", sx), ("top", sy), ("bottom", sy)] {
            if let Some(x) = o.get(k).and_then(Value::as_f64) {
                o.insert(k.into(), json!(x * scale));
                n += 1;
            }
        }
        if let Some(kfs) = o.get_mut("keyframes").and_then(Value::as_array_mut) {
            for kf in kfs.iter_mut() {
                if let Some(val) = kf.get_mut("value") {
                    n += rescale_crop_px(val, src, dst);
                } else {
                    n += rescale_crop_px(kf, src, dst);
                }
            }
        }
        return n;
    }
    if let Some(arr) = v.as_array_mut()
        && arr.len() == 4
        && arr.iter().all(Value::is_number)
    {
        let scales = [sx, sx, sy, sy];
        for (slot, s) in arr.iter_mut().zip(scales) {
            if let Some(x) = slot.as_f64() {
                *slot = json!(x * s);
            }
        }
        return 4;
    }
    0
}

fn read_point(v: &Value) -> Option<(f64, f64)> {
    if let Some(arr) = v.as_array()
        && arr.len() == 2
    {
        return Some((arr[0].as_f64()?, arr[1].as_f64()?));
    }
    if let Some(o) = v.as_object() {
        return Some((o.get("x")?.as_f64()?, o.get("y")?.as_f64()?));
    }
    None
}

fn write_point(v: &mut Value, pt: (f64, f64)) {
    if let Some(arr) = v.as_array_mut()
        && arr.len() == 2
    {
        arr[0] = json!(pt.0);
        arr[1] = json!(pt.1);
    } else if let Some(o) = v.as_object_mut() {
        o.insert("x".into(), json!(pt.0));
        o.insert("y".into(), json!(pt.1));
    }
}

/// Extracts a canonical normalized [`ClipTransform`] from an OTIO `Clip` JSON object, if any
/// spatial transform metadata is present (`metadata.tapelib.transform` or `metadata.filmcraft`).
#[must_use]
pub fn extract_otio_transform(clip: &Value, src_dims: Option<Dimensions>) -> Option<ClipTransform> {
    extract_otio_transform_map(clip.as_object()?, src_dims)
}

fn extract_otio_transform_map(
    clip: &Map<String, Value>,
    src_dims: Option<Dimensions>,
) -> Option<ClipTransform> {
    let meta = clip.get("metadata")?.as_object()?;

    // 1. Canonical Tapelib normalized transform takes precedence.
    if let Some(tf_val) = meta.get("tapelib").and_then(|t| t.get("transform"))
        && let Ok(tf) = serde_json::from_value::<ClipTransform>(tf_val.clone())
        && !tf.is_identity()
    {
        return Some(tf);
    }

    // 2. FilmCraft motion metadata (`metadata.filmcraft.motion` or top-level keys).
    let fc = meta.get("filmcraft")?.as_object()?;
    let motion = fc
        .get("motion")
        .or_else(|| fc.get("transform"))
        .and_then(Value::as_object)
        .unwrap_or(fc);

    let mut tf = ClipTransform::default();
    let mut found = false;

    if let Some(anchor_v) = motion
        .get("anchor")
        .or_else(|| motion.get("anchor_point"))
        .or_else(|| motion.get("anchorPoint"))
        && let Some(pt) =
            read_point(anchor_v).or_else(|| anchor_v.get("value").and_then(read_point))
    {
        tf.anchor = src_dims.map_or(pt, |d| pixel_to_normalized(pt, d));
        found = true;
    }

    if let Some(pos_v) = motion.get("position")
        && let Some(pt) = read_point(pos_v).or_else(|| pos_v.get("value").and_then(read_point))
    {
        tf.position = if looks_like_pixel_point(pos_v) {
            if let Some(d) = src_dims {
                let n = pixel_to_normalized(pt, d);
                (n.0 - 0.5, n.1 - 0.5)
            } else {
                pt
            }
        } else {
            pt
        };
        found = true;
    }

    if let Some(scale_v) = motion.get("scale") {
        if let Some(s) = scale_v.as_f64() {
            // FilmCraft / Premiere often expresses scale as percentage (e.g. 150.0) or factor (1.5).
            let f = if s > 10.0 { s / 100.0 } else { s };
            tf.scale = (f, f);
            found = true;
        } else if let Some((sx, sy)) = read_point(scale_v) {
            let fx = if sx > 10.0 { sx / 100.0 } else { sx };
            let fy = if sy > 10.0 { sy / 100.0 } else { sy };
            tf.scale = (fx, fy);
            found = true;
        }
    }

    if let Some(rot) = motion
        .get("rotation")
        .or_else(|| motion.get("rotation_deg"))
        .and_then(Value::as_f64)
    {
        tf.rotation_deg = rot;
        found = true;
    }

    if let Some(crop_v) = motion.get("crop").and_then(Value::as_object) {
        let norm_val = |v: f64| if v > 1.0 { v / 100.0 } else { v };
        tf.crop = Crop {
            left: crop_v
                .get("left")
                .and_then(Value::as_f64)
                .map_or(0.0, norm_val),
            right: crop_v
                .get("right")
                .and_then(Value::as_f64)
                .map_or(0.0, norm_val),
            top: crop_v
                .get("top")
                .and_then(Value::as_f64)
                .map_or(0.0, norm_val),
            bottom: crop_v
                .get("bottom")
                .and_then(Value::as_f64)
                .map_or(0.0, norm_val),
        };
        if !tf.crop.is_zero() {
            found = true;
        }
    } else if let Some(crop_px) = motion.get("crop_px").and_then(Value::as_object)
        && let Some(d) = src_dims
        && d.is_valid()
    {
        tf.crop = Crop {
            left: crop_px.get("left").and_then(Value::as_f64).unwrap_or(0.0) / f64::from(d.width),
            right: crop_px.get("right").and_then(Value::as_f64).unwrap_or(0.0) / f64::from(d.width),
            top: crop_px.get("top").and_then(Value::as_f64).unwrap_or(0.0) / f64::from(d.height),
            bottom: crop_px.get("bottom").and_then(Value::as_f64).unwrap_or(0.0)
                / f64::from(d.height),
        };
        if !tf.crop.is_zero() {
            found = true;
        }
    }

    if let Some(kfs) = motion.get("keyframes").and_then(Value::as_array) {
        for kf in kfs {
            let Some(t) = kf
                .get("time_s")
                .or_else(|| kf.get("time"))
                .and_then(Value::as_f64)
            else {
                continue;
            };
            let anchor = kf
                .get("anchor")
                .or_else(|| kf.get("anchor_point"))
                .and_then(read_point)
                .map(|pt| src_dims.map_or(pt, |d| pixel_to_normalized(pt, d)));
            let position = kf.get("position").and_then(|pv| {
                let pt = read_point(pv)?;
                if looks_like_pixel_point(pv)
                    && let Some(d) = src_dims
                {
                    let n = pixel_to_normalized(pt, d);
                    Some((n.0 - 0.5, n.1 - 0.5))
                } else {
                    Some(pt)
                }
            });
            let scale = kf.get("scale").and_then(|sv| {
                if let Some(s) = sv.as_f64() {
                    let f = if s > 10.0 { s / 100.0 } else { s };
                    Some((f, f))
                } else {
                    let (sx, sy) = read_point(sv)?;
                    Some((
                        if sx > 10.0 { sx / 100.0 } else { sx },
                        if sy > 10.0 { sy / 100.0 } else { sy },
                    ))
                }
            });
            let rotation_deg = kf
                .get("rotation")
                .or_else(|| kf.get("rotation_deg"))
                .and_then(Value::as_f64);
            if anchor.is_some() || position.is_some() || scale.is_some() || rotation_deg.is_some() {
                tf.keyframes.push(TransformKeyframe {
                    time_s: t,
                    position,
                    anchor,
                    scale,
                    rotation_deg,
                    crop: None,
                });
                found = true;
            }
        }
    }

    (found && !tf.is_identity()).then_some(tf)
}

/// Conforms or retargets an FCP7 XML (`xmeml`) document by rewriting each `<file>`'s `<pathurl>`
/// and updating its `<samplecharacteristics>` `<width>`/`<height>` to `target_dims`, while
/// preserving all Basic Motion, Crop, Rotation, and `<keyframe>` filters verbatim (in FCP7 XML,
/// Basic Motion `center` and `anchorpoint` are already normalized relative to frame dimensions,
/// and `scale` is normalized to frame fit once `<samplecharacteristics>` reflects target geometry).
pub fn conform_fcp7_xml(
    xml: &str,
    resolver: &dyn Fn(&str) -> Result<MediaTarget, String>,
) -> Result<(String, ConformReport), Vec<String>> {
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .map_err(|e| vec![format!("not FCP7 XML: {e}")])?;

    let mut report = ConformReport::default();
    let mut errors = Vec::new();
    // Collect byte-range replacements (start, end, replacement) so formatting and unknown tags
    // (Lumetri, Premiere effects, keyframes) are preserved untouched.
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();

    for file in doc.descendants().filter(|n| n.has_tag_name("file")) {
        let Some(pathurl) = file.children().find(|c| c.has_tag_name("pathurl")) else {
            continue;
        };
        let url = pathurl.text().unwrap_or("").trim();
        if url.is_empty() {
            continue;
        }
        let target = match resolver(url) {
            Ok(t) => t,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        let r = pathurl.range();
        replacements.push((
            r.start,
            r.end,
            format!("<pathurl>{}</pathurl>", xml_escape(&target.target_url)),
        ));
        report.clips_updated += 1;

        if let Some(dst) = target.target_dims.or(target.original_dims)
            && let Some(video) = file.descendants().find(|n| n.has_tag_name("video"))
            && let Some(sc) = video
                .children()
                .find(|c| c.has_tag_name("samplecharacteristics"))
        {
            let mut changed = false;
            if let Some(w_node) = sc.children().find(|c| c.has_tag_name("width")) {
                let wr = w_node.range();
                replacements.push((wr.start, wr.end, format!("<width>{}</width>", dst.width)));
                changed = true;
            }
            if let Some(h_node) = sc.children().find(|c| c.has_tag_name("height")) {
                let hr = h_node.range();
                replacements.push((hr.start, hr.end, format!("<height>{}</height>", dst.height)));
                changed = true;
            }
            if changed {
                report.transforms_rescaled += 1;
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    // Apply edits from end to start so byte offsets remain valid.
    replacements.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = xml.to_owned();
    for (start, end, rep) in replacements {
        out.replace_range(start..end, &rep);
    }
    Ok((out, report))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn filmcraft_clip(url: &str, anchor: (f64, f64), kf_anchor: (f64, f64)) -> Value {
        json!({
            "OTIO_SCHEMA": "Clip.2",
            "name": "c",
            "source_range": {
                "OTIO_SCHEMA": "TimeRange.1",
                "start_time": {"OTIO_SCHEMA": "RationalTime.1", "value": 0.0, "rate": 25.0},
                "duration": {"OTIO_SCHEMA": "RationalTime.1", "value": 50.0, "rate": 25.0}
            },
            "media_references": {
                "DEFAULT_MEDIA": {
                    "OTIO_SCHEMA": "ExternalReference.1",
                    "target_url": url,
                    "available_range": {
                        "OTIO_SCHEMA": "TimeRange.1",
                        "start_time": {"OTIO_SCHEMA": "RationalTime.1", "value": 0.0, "rate": 25.0},
                        "duration": {"OTIO_SCHEMA": "RationalTime.1", "value": 100.0, "rate": 25.0}
                    }
                }
            },
            "active_media_reference_key": "DEFAULT_MEDIA",
            "effects": [],
            "metadata": {
                "filmcraft": {
                    "motion": {
                        "anchor": [anchor.0, anchor.1],
                        "scale": 150.0,
                        "rotation": 12.5,
                        "crop_px": {"left": 48.0, "right": 48.0, "top": 27.0, "bottom": 27.0},
                        "keyframes": [
                            {"time_s": 0.0, "anchor": [anchor.0, anchor.1], "scale": 100.0},
                            {"time_s": 1.0, "anchor": [kf_anchor.0, kf_anchor.1], "scale": 150.0}
                        ]
                    },
                    "grade": {"exposure": 0.35}
                }
            }
        })
    }

    #[test]
    fn mixed_proxy_resolutions_switch_and_conform_preserving_filmcraft_coordinates_and_grade() {
        let c4k = ContentId::of(b"4k-clip");
        let c1080 = ContentId::of(b"1080p-clip");
        let u4k = format!(
            "file:///p/{}",
            crate::proxy_file_name("A001.MOV", &c4k, "mov")
        );
        let u1080 = format!(
            "file:///p/{}",
            crate::proxy_file_name("B002.MOV", &c1080, "mov")
        );

        // Clip 1: 4K edited at quarter proxy (960x540), centered anchor (480, 270) -> (400, 200)
        // Clip 2: 1080p edited at half proxy (960x540), centered anchor (480, 270) -> (520, 300)
        let mut tl = json!({
            "OTIO_SCHEMA": "Timeline.1",
            "tracks": {
                "OTIO_SCHEMA": "Stack.1",
                "children": [{
                    "OTIO_SCHEMA": "Track.1",
                    "kind": "Video",
                    "children": [
                        filmcraft_clip(&u4k, (480.0, 270.0), (400.0, 200.0)),
                        filmcraft_clip(&u1080, (480.0, 270.0), (520.0, 300.0)),
                    ]
                }]
            }
        });

        // Step 1: Switch proxy quality mid-edit from Auto 540p -> Auto 1080p
        // (4K switches 960x540 -> 1920x1080; 1080p switches 960x540 -> 1920x1080).
        let rep1 = conform_otio(&mut tl, &|url| {
            let tag = crate::tag_of(url).ok_or("no tag")?;
            if tag == crate::asset_tag(&c4k) {
                Ok(MediaTarget {
                    id: c4k,
                    target_url: url.to_owned(),
                    original_dims: Some(Dimensions::new(3840, 2160)),
                    source_dims: Some(Dimensions::new(960, 540)),
                    target_dims: Some(Dimensions::new(1920, 1080)),
                })
            } else {
                Ok(MediaTarget {
                    id: c1080,
                    target_url: url.to_owned(),
                    original_dims: Some(Dimensions::new(1920, 1080)),
                    source_dims: Some(Dimensions::new(960, 540)),
                    target_dims: Some(Dimensions::new(1920, 1080)),
                })
            }
        })
        .unwrap();
        assert_eq!(rep1.clips_updated, 2);
        assert_eq!(rep1.transforms_rescaled, 2);

        let c0 = &tl["tracks"]["children"][0]["children"][0];
        assert_eq!(
            c0["metadata"]["filmcraft"]["motion"]["anchor"],
            json!([960.0, 540.0])
        );
        assert_eq!(
            c0["metadata"]["filmcraft"]["motion"]["keyframes"][1]["anchor"],
            json!([800.0, 400.0])
        );
        assert_eq!(
            c0["metadata"]["filmcraft"]["grade"]["exposure"],
            json!(0.35)
        );

        // Step 2: Final conform to camera originals (4K -> 3840x2160, 1080p stays 1920x1080).
        // Notice `source_dims` can even be omitted because `metadata.tapelib.active_dims` kept it!
        let rep2 = conform_otio(&mut tl, &|url| {
            let tag = crate::tag_of(url).ok_or("no tag")?;
            if tag == crate::asset_tag(&c4k) {
                Ok(MediaTarget {
                    id: c4k,
                    target_url: "file:///orig/A001.MOV".into(),
                    original_dims: Some(Dimensions::new(3840, 2160)),
                    source_dims: None,
                    target_dims: Some(Dimensions::new(3840, 2160)),
                })
            } else {
                Ok(MediaTarget {
                    id: c1080,
                    target_url: "file:///orig/B002.MOV".into(),
                    original_dims: Some(Dimensions::new(1920, 1080)),
                    source_dims: None,
                    target_dims: Some(Dimensions::new(1920, 1080)),
                })
            }
        })
        .unwrap();
        assert_eq!(rep2.clips_updated, 2);
        // Only the 4K clip changed dimensions (1920x1080 -> 3840x2160); 1080p was already 1920x1080.
        assert_eq!(rep2.transforms_rescaled, 1);

        let c0 = &tl["tracks"]["children"][0]["children"][0];
        let c1 = &tl["tracks"]["children"][0]["children"][1];
        assert_eq!(
            c0["metadata"]["filmcraft"]["motion"]["anchor"],
            json!([1920.0, 1080.0])
        );
        assert_eq!(
            c0["metadata"]["filmcraft"]["motion"]["keyframes"][1]["anchor"],
            json!([1600.0, 800.0])
        );
        assert_eq!(
            c0["metadata"]["filmcraft"]["motion"]["crop_px"]["left"],
            json!(192.0)
        );
        assert_eq!(
            c1["metadata"]["filmcraft"]["motion"]["anchor"],
            json!([960.0, 540.0])
        );
        assert_eq!(
            c1["metadata"]["filmcraft"]["motion"]["keyframes"][1]["anchor"],
            json!([1040.0, 600.0])
        );

        // Canonical normalized transform stored on clip stays resolution-independent.
        let tf0 = extract_otio_transform(c0, Some(Dimensions::new(3840, 2160))).unwrap();
        assert_eq!(tf0.anchor, (0.5, 0.5));
        assert_eq!(tf0.scale, (1.5, 1.5));
        assert_eq!(tf0.rotation_deg, 12.5);
        assert!((tf0.crop.left - 0.05).abs() < 1e-6);
    }

    #[test]
    fn refuses_loudly_when_filmcraft_pixel_coords_lack_geometry() {
        let c = ContentId::of(b"unknown-dims");
        let u = format!("file:///p/{}", crate::proxy_file_name("A.MOV", &c, "mov"));
        let mut tl = json!({
            "OTIO_SCHEMA": "Timeline.1",
            "tracks": {
                "OTIO_SCHEMA": "Stack.1",
                "children": [{
                    "OTIO_SCHEMA": "Track.1",
                    "kind": "Video",
                    "children": [filmcraft_clip(&u, (480.0, 270.0), (480.0, 270.0))]
                }]
            }
        });
        let err = conform_otio(&mut tl, &|_| {
            Ok(MediaTarget {
                id: c,
                target_url: "file:///orig/A.MOV".into(),
                original_dims: Some(Dimensions::new(3840, 2160)),
                source_dims: None,
                target_dims: Some(Dimensions::new(3840, 2160)),
            })
        })
        .unwrap_err();
        assert!(err[0].contains("dimensions are unknown"));
    }

    #[test]
    fn fcp7_xml_conform_updates_pathurl_and_samplecharacteristics() {
        let c = ContentId::of(b"x");
        let name = crate::proxy_file_name("A001.MOV", &c, "mov");
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><xmeml version="4"><sequence><media><video><track>
<clipitem><file id="f1"><name>{name}</name><pathurl>file:///p/{name}</pathurl>
<media><video><samplecharacteristics><width>960</width><height>540</height></samplecharacteristics></video></media>
</file><filter><effect><name>Basic Motion</name><parameter><parameterid>scale</parameterid><value>150</value></parameter></effect></filter>
</clipitem></track></video></media></sequence></xmeml>"#
        );
        let (out, rep) = conform_fcp7_xml(&xml, &|_| {
            Ok(MediaTarget {
                id: c,
                target_url: "file:///orig/A001.MOV".into(),
                original_dims: Some(Dimensions::new(3840, 2160)),
                source_dims: Some(Dimensions::new(960, 540)),
                target_dims: Some(Dimensions::new(3840, 2160)),
            })
        })
        .unwrap();
        assert_eq!(rep.clips_updated, 1);
        assert_eq!(rep.transforms_rescaled, 1);
        assert!(out.contains("<pathurl>file:///orig/A001.MOV</pathurl>"));
        assert!(out.contains("<width>3840</width><height>2160</height>"));
        assert!(out.contains("<value>150</value>"));
    }
}
