//! The edit → render loop (PLAN Phase 4): a project from any editor comes back as OTIO; every
//! media reference must resolve to exactly one asset by the ID embedded in the proxy's file
//! name, VFR sources must be used at their declared timebase, and the result is a render plan
//! over originals. Nothing is guessed: any doubt rejects the project with the reason.

pub mod conform;
pub mod edl;
pub mod export;
pub mod fcp7;
pub mod otio;
pub mod tc;
pub mod transform;

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;
pub use transform::{ClipTransform, Crop, Dimensions, SampledTransform, TransformKeyframe};

/// Hex digits of the BLAKE3 embedded in proxy file names (`C0001__vl-0123456789abcdef.mov`).
pub const TAG_LEN: usize = 16;

/// The asset tag of a content.
#[must_use]
pub fn asset_tag(c: &ContentId) -> String {
    blake3::Hash::from_bytes(c.blake3).to_hex()[..TAG_LEN].to_owned()
}

/// The checkout file name of a proxy: the original's stem, the asset tag, the proxy extension.
/// Editors keep file names through relinks, so the tag survives the round trip.
#[must_use]
pub fn proxy_file_name(original_path: &str, c: &ContentId, ext: &str) -> String {
    let name = original_path.rsplit('/').next().unwrap_or(original_path);
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    format!("{stem}__vl-{}.{ext}", asset_tag(c))
}

/// The asset tag in a media reference (URL or path), if any.
#[must_use]
pub fn tag_of(url: &str) -> Option<String> {
    let name = otio::url_path(url);
    let name = name.file_name()?.to_str()?;
    let i = name.rfind("__vl-")?;
    let t: String = name[i + 5..]
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    (t.len() >= TAG_LEN).then(|| t[..TAG_LEN].to_ascii_lowercase())
}

/// Optional proxy dimensions encoded in a filename (`__p960x540`), if present.
#[must_use]
pub fn proxy_dims_of(url: &str) -> Option<Dimensions> {
    let name = otio::url_path(url);
    let name = name.file_name()?.to_str()?;
    let i = name.rfind("__p")?;
    let rest = &name[i + 3..];
    let dims_str: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == 'x' || *c == 'X')
        .collect();
    let (w, h) = dims_str.split_once(['x', 'X'])?;
    let d = Dimensions::new(w.parse().ok()?, h.parse().ok()?);
    d.is_valid().then_some(d)
}

/// What the archive knows about an asset an edit may reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    pub id: ContentId,
    /// Declared constant timebase of its proxies (fps), and whether the original is VFR.
    pub timebase: Option<f64>,
    pub vfr: bool,
    /// Start timecode of the original (`HH:MM:SS:FF`), for EDL and OTIO source times.
    #[serde(default)]
    pub start_tc: Option<String>,
    /// Original camera dimensions, preserved even when originals are offline.
    #[serde(default)]
    pub original_dims: Option<Dimensions>,
    /// Known proxy dimensions if edited on a proxy that omits image bounds.
    #[serde(default)]
    pub proxy_dims: Option<Dimensions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "problem", rename_all = "kebab-case")]
pub enum RefError {
    /// No `__vl-` tag, or a tag no asset has: not a tapelib proxy.
    Unresolved { url: String },
    /// The tag matches several assets (a tag collision): never guessed.
    Ambiguous { url: String, candidates: usize },
    /// A VFR source used at another rate than its declared timebase.
    VfrWithoutRule {
        url: String,
        clip_rate: String,
        timebase: String,
    },
}

impl std::fmt::Display for RefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unresolved { url } => write!(
                f,
                "{url}: not a tapelib proxy (no known asset ID in the name)"
            ),
            Self::Ambiguous { url, candidates } => write!(f, "{url}: matches {candidates} assets"),
            Self::VfrWithoutRule {
                url,
                clip_rate,
                timebase,
            } => write!(
                f,
                "{url}: variable-frame-rate source used at {clip_rate} fps; its declared timebase is {timebase} fps"
            ),
        }
    }
}

/// One render step of the first video track, in output frames.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Segment {
    Gap {
        frames: u64,
    },
    Clip {
        content: ContentId,
        start_s: f64,
        frames: u64,
        speed: f64,
        /// Optional resolution-independent normalized spatial transform (zoom, pan, anchor, rotation, crop, keyframes).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transform: Option<ClipTransform>,
        /// Optional Tapelib 3D `.cube` LUT ID to apply during full-resolution renders.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lut_id: Option<String>,
    },
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// Output rate (the track's).
    pub rate: f64,
    pub segments: Vec<Segment>,
    /// Every asset the edit uses (lineage).
    pub assets: Vec<ContentId>,
}

impl Plan {
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| match s {
                Segment::Gap { frames } | Segment::Clip { frames, .. } => *frames,
            })
            .sum()
    }
}

/// Formats a project may be sent in: `otio`, `fcp7` (xmeml), `edl` or `edl:<fps>`.
pub fn items(format: &str, bytes: &[u8]) -> Result<Vec<otio::Item>, String> {
    let text = || std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"));
    match format.split_once(':').unwrap_or((format, "")) {
        ("otio", _) => otio::items(&otio::parse(bytes)?),
        ("fcp7" | "xml", _) => fcp7::items(text()?),
        ("edl", r) => edl::items(
            text()?,
            if r.is_empty() {
                25.0
            } else {
                r.parse().map_err(|_| format!("bad EDL rate {r}"))?
            },
        ),
        (f, _) => Err(format!(
            "unsupported project format {f:?} (otio, fcp7, edl)"
        )),
    }
}

/// Resolves every clip of an OTIO timeline's first video track (see [`plan_items`]).
pub fn plan(timeline: &serde_json::Value, assets: &[Asset]) -> Result<Plan, Vec<RefError>> {
    let items = otio::items(timeline).map_err(|e| vec![RefError::Unresolved { url: e }])?;
    plan_items(&items, assets)
}

/// Resolves every clip of the first video track and builds the plan, or lists every problem.
pub fn plan_items(items: &[otio::Item], assets: &[Asset]) -> Result<Plan, Vec<RefError>> {
    let Some(track) = items
        .iter()
        .find(|i| i.kind == "Video" && i.schema.starts_with("Clip"))
        .map(|i| i.track)
    else {
        return Err(vec![RefError::Unresolved {
            url: "timeline has no video clip".into(),
        }]);
    };
    let mut errors = Vec::new();
    let mut segments = Vec::new();
    let mut used = Vec::new();
    let mut rate = 0.0;
    for it in items.iter().filter(|i| i.track == track) {
        if it.rate > 0.0 && rate == 0.0 {
            rate = it.rate;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let frames = it.duration.round().max(0.0) as u64;
        if it.schema.starts_with("Gap") {
            segments.push(Segment::Gap { frames });
            continue;
        }
        if !it.schema.starts_with("Clip") {
            continue;
        }
        let url = it.target_url.clone().unwrap_or_default();
        let hits: Vec<&Asset> = tag_of(&url)
            .map(|t| assets.iter().filter(|a| asset_tag(&a.id) == t).collect())
            .unwrap_or_default();
        let a = match hits.as_slice() {
            [a] => *a,
            [] => {
                errors.push(RefError::Unresolved { url });
                continue;
            }
            many => {
                errors.push(RefError::Ambiguous {
                    url,
                    candidates: many.len(),
                });
                continue;
            }
        };
        if a.vfr && a.timebase.is_none_or(|tb| (tb - it.rate).abs() > 0.01) {
            errors.push(RefError::VfrWithoutRule {
                url,
                clip_rate: format!("{}", it.rate),
                timebase: a.timebase.map_or_else(|| "none".into(), |t| format!("{t}")),
            });
            continue;
        }
        if !used.contains(&a.id) {
            used.push(a.id);
        }
        let rate_c = if it.rate > 0.0 { it.rate } else { 25.0 };
        // Source start relative to the media: OTIO and FCP7 state the media start; an EDL
        // speaks timecode, so the original's start timecode is subtracted.
        let avail = it
            .available_start
            .or_else(|| a.start_tc.as_deref().and_then(|t| tc::frames(t, rate_c)))
            .unwrap_or(0.0);
        segments.push(Segment::Clip {
            content: a.id,
            start_s: (it.source_start.unwrap_or(0.0) - avail) / rate_c,
            frames,
            speed: otio::time_scalar(it),
            transform: it.transform.clone().filter(|t| !t.is_identity()),
            lut_id: it.lut_id.clone(),
        });
    }
    if errors.is_empty() {
        Ok(Plan {
            rate: if rate > 0.0 { rate } else { 25.0 },
            segments,
            assets: used,
        })
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    fn rt(v: f64) -> serde_json::Value {
        json!({"OTIO_SCHEMA": "RationalTime.1", "value": v, "rate": 25.0})
    }
    fn clip(url: &str, start: f64, dur: f64) -> serde_json::Value {
        json!({"OTIO_SCHEMA": "Clip.2", "name": "c", "source_range": {"start_time": rt(start), "duration": rt(dur)},
               "media_references": {"DEFAULT_MEDIA": {"OTIO_SCHEMA": "ExternalReference.1", "target_url": url, "available_range": {"start_time": rt(0.0), "duration": rt(250.0)}}},
               "active_media_reference_key": "DEFAULT_MEDIA", "effects": []})
    }
    fn timeline(children: &[serde_json::Value]) -> serde_json::Value {
        json!({"OTIO_SCHEMA": "Timeline.1", "tracks": {"children": [{"OTIO_SCHEMA": "Track.1", "kind": "Video", "children": children}]}})
    }

    #[test]
    fn resolves_by_tag_and_rejects_loudly() {
        let a = Asset {
            id: ContentId::of(b"a"),
            timebase: Some(25.0),
            vfr: false,
            start_tc: None,
            original_dims: None,
            proxy_dims: None,
        };
        let v = Asset {
            id: ContentId::of(b"v"),
            timebase: Some(30.0),
            vfr: true,
            start_tc: None,
            original_dims: None,
            proxy_dims: None,
        };
        let ua = format!(
            "file:///w/{}",
            proxy_file_name("DCIM/C0001.MP4", &a.id, "mov")
        );
        let uv = format!("file:///w/{}", proxy_file_name("V.MP4", &v.id, "mov"));
        let gap = json!({"OTIO_SCHEMA": "Gap.1", "source_range": {"start_time": rt(0.0), "duration": rt(5.0)}});
        let p = plan(
            &timeline(&[clip(&ua, 10.0, 20.0), gap]),
            &[a.clone(), v.clone()],
        )
        .unwrap();
        assert_eq!(p.frames(), 25);
        assert_eq!(
            p.segments[0],
            Segment::Clip {
                content: a.id,
                start_s: 0.4,
                frames: 20,
                speed: 1.0,
                transform: None,
                lut_id: None,
            }
        );
        let e = plan(
            &timeline(&[clip("file:///x/other.mov", 0.0, 5.0), clip(&uv, 0.0, 5.0)]),
            &[a, v],
        )
        .unwrap_err();
        assert!(matches!(e[0], RefError::Unresolved { .. }));
        assert!(
            matches!(e[1], RefError::VfrWithoutRule { .. }),
            "VFR used at 25 fps, declared 30"
        );
    }

    #[test]
    fn tags_survive_url_escaping() {
        let c = ContentId::of(b"x");
        let u = format!(
            "file:///Volumes/My%20Drive/{}",
            proxy_file_name("a b.MOV", &c, "mov")
        );
        assert_eq!(tag_of(&u), Some(asset_tag(&c)));
    }
}

#[cfg(test)]
mod formats {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn assets() -> (Asset, Asset) {
        let a = Asset {
            id: ContentId::of(b"a"),
            timebase: Some(25.0),
            vfr: false,
            start_tc: Some("01:00:00:00".into()),
            original_dims: None,
            proxy_dims: None,
        };
        let b = Asset {
            id: ContentId::of(b"b"),
            timebase: Some(25.0),
            vfr: false,
            start_tc: None,
            original_dims: None,
            proxy_dims: None,
        };
        (a, b)
    }

    /// The same edit in three formats: A from frame 10 for 30 frames, 5 frames gap, B from
    /// frame 50 for 20 frames at 2× speed.
    fn expected(a: &Asset, b: &Asset) -> Vec<Segment> {
        vec![
            Segment::Clip {
                content: a.id,
                start_s: 0.4,
                frames: 30,
                speed: 1.0,
                transform: None,
                lut_id: None,
            },
            Segment::Gap { frames: 5 },
            Segment::Clip {
                content: b.id,
                start_s: 2.0,
                frames: 20,
                speed: 2.0,
                transform: None,
                lut_id: None,
            },
        ]
    }

    #[test]
    fn fcp7_xml() {
        let (a, b) = assets();
        let (na, nb) = (
            proxy_file_name("A001.MOV", &a.id, "mov"),
            proxy_file_name("B002.MOV", &b.id, "mov"),
        );
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE xmeml><xmeml version="4"><sequence id="s"><name>edit</name>
<rate><timebase>25</timebase><ntsc>FALSE</ntsc></rate><media><video><track>
<clipitem id="c1"><name>A001</name><rate><timebase>25</timebase></rate><start>0</start><end>30</end><in>10</in><out>40</out>
<file id="f1"><name>{na}</name><pathurl>file:///Users/me/work/{na}</pathurl></file></clipitem>
<clipitem id="c2"><name>B002</name><rate><timebase>25</timebase></rate><start>35</start><end>55</end><in>50</in><out>90</out>
<file id="f2"><pathurl>file:///Users/me/work/{nb}</pathurl></file></clipitem>
</track></video></media></sequence></xmeml>"#
        );
        let p = plan_items(
            &items("fcp7", xml.as_bytes()).unwrap(),
            &[a.clone(), b.clone()],
        )
        .unwrap();
        assert_eq!(p.segments, expected(&a, &b));
    }

    #[test]
    fn cmx_edl() {
        let (a, b) = assets();
        let (na, nb) = (
            proxy_file_name("A001.MOV", &a.id, "mov"),
            proxy_file_name("B002.MOV", &b.id, "mov"),
        );
        let edl = format!(
            "TITLE: edit\nFCM: NON-DROP FRAME\n\n\
001  A001     V     C        01:00:00:10 01:00:01:15 01:00:00:00 01:00:01:05\n* FROM CLIP NAME: {na}\n\n\
002  B002     V     C        00:00:02:00 00:00:03:15 01:00:01:10 01:00:02:05\nM2   B002       050.0                00:00:02:00\n* FROM CLIP NAME: {nb}\n"
        );
        let p = plan_items(
            &items("edl:25", edl.as_bytes()).unwrap(),
            &[a.clone(), b.clone()],
        )
        .unwrap();
        assert_eq!(p.segments, expected(&a, &b));
        let bad = "001  A001     V     D    025 01:00:00:10 01:00:01:15 01:00:00:00 01:00:01:05\n";
        assert!(
            items("edl", bad.as_bytes())
                .unwrap_err()
                .contains("transition")
        );
        assert!(items("aaf", b"").unwrap_err().contains("unsupported"));
    }
}
