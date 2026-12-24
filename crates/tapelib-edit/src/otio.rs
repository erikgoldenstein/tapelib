//! OpenTimelineIO (JSON) as an editor exports it: the clips of each track with their source
//! ranges, speed and media references. Read-only parsing; tapelib never trusts a reference it
//! cannot resolve to an asset (see [`crate::resolve`]).

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::transform::{ClipTransform, Dimensions};

pub type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub track: usize,
    pub kind: String,
    pub schema: String,
    pub name: Option<String>,
    /// Position on the track in frames of the track's rate.
    pub record_start: f64,
    pub duration: f64,
    pub rate: f64,
    pub source_start: Option<f64>,
    pub available_start: Option<f64>,
    pub available_duration: Option<f64>,
    pub target_url: Option<String>,
    /// Effect schemas, with `time_scalar` where present.
    pub effects: Vec<Value>,
    pub metadata_keys: Vec<String>,
    /// Media dimensions declared on the clip/reference (if available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_dims: Option<Dimensions>,
    /// Canonical resolution-independent spatial transform extracted from clip metadata or filters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<ClipTransform>,
    /// Optional Tapelib 3D LUT ID (`metadata.tapelib.lut_id`) to apply during rendering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lut_id: Option<String>,
}

fn rt(v: &Value) -> Option<(f64, f64)> {
    Some((v.get("value")?.as_f64()?, v.get("rate")?.as_f64()?))
}

fn range(v: Option<&Value>) -> Option<((f64, f64), (f64, f64))> {
    let v = v?;
    Some((rt(v.get("start_time")?)?, rt(v.get("duration")?)?))
}

/// The active media reference of a clip (OTIO `Clip.1` or `Clip.2`).
fn media_ref(clip: &Value) -> Option<&Value> {
    if let Some(m) = clip.get("media_references").and_then(Value::as_object) {
        let key = clip
            .get("active_media_reference_key")
            .and_then(Value::as_str)
            .unwrap_or("DEFAULT_MEDIA");
        return m.get(key).or_else(|| m.values().next());
    }
    clip.get("media_reference")
}

pub fn load(path: &Path) -> Result<Value> {
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&b)
}

pub fn parse(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(bytes).map_err(|e| format!("not OTIO JSON: {e}"))
}

pub fn items(timeline: &Value) -> Result<Vec<Item>> {
    let tracks = timeline
        .pointer("/tracks/children")
        .and_then(Value::as_array)
        .ok_or("timeline has no tracks.children")?;
    let mut out = Vec::new();
    for (ti, track) in tracks.iter().enumerate() {
        let kind = track
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned();
        let mut pos = 0.0;
        for child in track
            .get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let schema = child
                .get("OTIO_SCHEMA")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_owned();
            let sr = range(child.get("source_range"));
            let mr = media_ref(child);
            let ar = range(mr.and_then(|m| m.get("available_range")));
            let (dur, rate) = sr.map_or_else(
                || {
                    child
                        .get("in_offset")
                        .and_then(rt)
                        .map_or((0.0, 0.0), |(_, r)| (0.0, r))
                },
                |(_, d)| d,
            );
            let is_transition = schema.starts_with("Transition");
            let target_url = mr
                .and_then(|m| m.get("target_url"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let proxy_dims = child
                .pointer("/metadata/tapelib/active_dims")
                .or_else(|| child.pointer("/metadata/tapelib/proxy_dims"))
                .and_then(|v| serde_json::from_value::<Dimensions>(v.clone()).ok())
                .or_else(|| {
                    let b = mr?.get("available_image_bounds")?;
                    let w = b.pointer("/max/x")?.as_f64()?
                        - b.pointer("/min/x").and_then(Value::as_f64).unwrap_or(0.0);
                    let h = b.pointer("/max/y")?.as_f64()?
                        - b.pointer("/min/y").and_then(Value::as_f64).unwrap_or(0.0);
                    if w > 0.0 && h > 0.0 {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        Some(Dimensions::new(w.round() as u32, h.round() as u32))
                    } else {
                        None
                    }
                })
                .or_else(|| target_url.as_deref().and_then(crate::proxy_dims_of));
            let transform = crate::conform::extract_otio_transform(child, proxy_dims);
            let lut_id = child
                .pointer("/metadata/tapelib/lut_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            out.push(Item {
                track: ti,
                kind: kind.clone(),
                schema: schema.clone(),
                name: child.get("name").and_then(Value::as_str).map(str::to_owned),
                record_start: pos,
                duration: dur,
                rate,
                source_start: sr.map(|(s, _)| s.0),
                available_start: ar.map(|(s, _)| s.0),
                available_duration: ar.map(|(_, d)| d.0),
                target_url,
                effects: child
                    .get("effects")
                    .and_then(Value::as_array)
                    .map(|es| {
                        es.iter()
                            .map(|e| {
                                serde_json::json!({
                                    "schema": e.get("OTIO_SCHEMA"),
                                    "name": e.get("effect_name").or_else(|| e.get("name")),
                                    "time_scalar": e.get("time_scalar"),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                metadata_keys: child
                    .get("metadata")
                    .and_then(Value::as_object)
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default(),
                proxy_dims,
                transform,
                lut_id,
            });
            if !is_transition {
                pos += dur;
            }
        }
    }
    Ok(out)
}

pub fn url_path(url: &str) -> PathBuf {
    let p = url.strip_prefix("file://").unwrap_or(url);
    // Minimal percent-decoding for the characters an editor is likely to escape.
    PathBuf::from(
        p.replace("%20", " ")
            .replace("%23", "#")
            .replace("%25", "%"),
    )
}

/// Calls `f` on every `ExternalReference` of a timeline.
pub fn walk_refs(v: &mut Value, f: &mut dyn FnMut(&mut Value)) {
    match v {
        Value::Object(o) => {
            if o.get("OTIO_SCHEMA")
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("ExternalReference"))
            {
                f(v);
                return;
            }
            for (_, c) in o.iter_mut() {
                walk_refs(c, f);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|c| walk_refs(c, f)),
        _ => {}
    }
}

/// Speed of a clip from its `LinearTimeWarp`.
pub fn time_scalar(it: &Item) -> f64 {
    it.effects
        .iter()
        .find_map(|e| e.get("time_scalar").and_then(Value::as_f64))
        .unwrap_or(1.0)
}

/// Source time (seconds into the file) where a clip starts: OTIO states it in the clip's
/// rate, relative to the media's available range (which carries the start timecode).
pub fn source_seconds(it: &Item) -> f64 {
    let rate = if it.rate > 0.0 { it.rate } else { 25.0 };
    (it.source_start.unwrap_or(0.0) - it.available_start.unwrap_or(0.0)) / rate
}
