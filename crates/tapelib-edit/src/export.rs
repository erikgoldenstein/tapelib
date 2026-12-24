//! Timeline export builders for OpenTimelineIO (`.otio`) and Final Cut Pro 7 XML (`xmeml` v5).
//!
//! Every exported clip embeds Tapelib's `__vl-<16-hex>` asset tag in its media reference URL so
//! timelines edited in DaVinci Resolve, Premiere Pro, or Kdenlive conform back to full-resolution
//! originals through [`crate::plan`] without guessing.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapelib_core::id::ContentId;

use crate::proxy_file_name;

/// One timecode-pinned marker on a clip or timeline (interoperable across OTIO & FCP7 XML).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineMarker {
    /// Start offset in seconds (source-relative for clip markers, timeline-relative for sequence markers).
    pub start_s: f64,
    /// Duration in seconds (`0.0` for point markers).
    #[serde(default)]
    pub duration_s: f64,
    pub name: String,
    #[serde(default)]
    pub comment: String,
    /// Standard NLE color name (`RED`, `ORANGE`, `YELLOW`, `GREEN`, `CYAN`, `BLUE`, `PURPLE`, `MAGENTA`).
    #[serde(default = "default_marker_color")]
    pub color: String,
}

fn default_marker_color() -> String {
    "BLUE".to_owned()
}

/// One clip/subclip placed sequentially onto the exported timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineClipSpec {
    pub content: ContentId,
    /// Original archive path (used to build the `__vl-<tag>` checkout proxy stem).
    pub original_path: String,
    #[serde(default)]
    pub label: Option<String>,
    /// Trim in-point in source seconds.
    pub start_s: f64,
    /// Trim out-point in source seconds (`> start_s`).
    pub end_s: f64,
    /// Clip native frame rate (falls back to timeline fps when `<= 0`).
    pub fps: f64,
    /// Full source clip duration in seconds (for `available_range` / `<duration>`).
    pub duration_s: f64,
    /// Proxy container extension (defaults to `"mov"`).
    #[serde(default)]
    pub proxy_ext: Option<String>,
    /// Clip-relative markers falling within or attached to this clip.
    #[serde(default)]
    pub markers: Vec<TimelineMarker>,
    /// Optional Tapelib 3D `.cube` LUT ID to apply during full-resolution renders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lut_id: Option<String>,
}

/// Complete specification of a timeline to export to `.otio` or FCP7 `.xml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineSpec {
    pub name: String,
    pub fps: f64,
    pub clips: Vec<TimelineClipSpec>,
    #[serde(default)]
    pub markers: Vec<TimelineMarker>,
}

fn clean_fps(fps: f64) -> f64 {
    if fps.is_finite() && fps > 1.0 && fps <= 240.0 {
        fps
    } else {
        25.0
    }
}

fn normalize_otio_color(c: &str) -> &'static str {
    match c.trim().to_ascii_uppercase().as_str() {
        "RED" => "RED",
        "ORANGE" => "ORANGE",
        "YELLOW" => "YELLOW",
        "GREEN" => "GREEN",
        "CYAN" => "CYAN",
        "PURPLE" => "PURPLE",
        "MAGENTA" | "PINK" => "MAGENTA",
        _ => "BLUE",
    }
}

fn marker_rgb(c: &str) -> (u8, u8, u8) {
    match normalize_otio_color(c) {
        "RED" => (220, 58, 58),
        "ORANGE" => (235, 138, 45),
        "YELLOW" => (235, 200, 52),
        "GREEN" => (64, 184, 96),
        "CYAN" => (56, 188, 212),
        "PURPLE" => (154, 92, 224),
        "MAGENTA" => (218, 86, 168),
        _ => (76, 146, 224),
    }
}

fn otio_marker(m: &TimelineMarker, rate: f64) -> Value {
    let start_f = (m.start_s.max(0.0) * rate).round();
    let dur_f = (m.duration_s.max(0.0) * rate).round();
    json!({
        "OTIO_SCHEMA": "Marker.2",
        "name": m.name,
        "color": normalize_otio_color(&m.color),
        "marked_range": {
            "OTIO_SCHEMA": "TimeRange.1",
            "start_time": { "OTIO_SCHEMA": "RationalTime.1", "value": start_f, "rate": rate },
            "duration": { "OTIO_SCHEMA": "RationalTime.1", "value": dur_f, "rate": rate }
        },
        "metadata": {
            "tapelib": {
                "comment": m.comment
            }
        }
    })
}

/// Builds an OpenTimelineIO (`Timeline.1`) JSON document containing video + audio tracks,
/// Tapelib `__vl-<tag>` media references, and embedded `Marker.2` annotations.
#[must_use]
pub fn build_otio(spec: &TimelineSpec) -> Value {
    let tl_fps = clean_fps(spec.fps);
    let mut video_children = Vec::with_capacity(spec.clips.len());
    let mut audio_children = Vec::with_capacity(spec.clips.len());

    for (idx, clip) in spec.clips.iter().enumerate() {
        let rate = clean_fps(if clip.fps > 1.0 { clip.fps } else { tl_fps });
        let start_s = clip.start_s.max(0.0);
        let end_s = clip.end_s.max(start_s + 1.0 / rate);
        let avail_s = clip.duration_s.max(end_s);

        let start_f = (start_s * rate).round();
        let dur_f = ((end_s - start_s) * rate).round().max(1.0);
        let avail_f = (avail_s * rate).round().max(start_f + dur_f);

        let ext = clip.proxy_ext.as_deref().unwrap_or("mov");
        let file_name = proxy_file_name(&clip.original_path, &clip.content, ext);
        let display_name = clip.label.clone().unwrap_or_else(|| {
            let base = clip
                .original_path
                .rsplit('/')
                .next()
                .unwrap_or(&clip.original_path);
            format!("{base} #{}", idx + 1)
        });

        let clip_markers: Vec<Value> = clip
            .markers
            .iter()
            .filter(|m| m.start_s >= start_s - 0.05 && m.start_s <= end_s + 0.05)
            .map(|m| otio_marker(m, rate))
            .collect();

        let media_ref = json!({
            "OTIO_SCHEMA": "ExternalReference.1",
            "name": file_name,
            "target_url": file_name,
            "available_range": {
                "OTIO_SCHEMA": "TimeRange.1",
                "start_time": { "OTIO_SCHEMA": "RationalTime.1", "value": 0.0, "rate": rate },
                "duration": { "OTIO_SCHEMA": "RationalTime.1", "value": avail_f, "rate": rate }
            },
            "metadata": {
                "tapelib": {
                    "content_id": clip.content.to_string()
                }
            }
        });

        let source_range = json!({
            "OTIO_SCHEMA": "TimeRange.1",
            "start_time": { "OTIO_SCHEMA": "RationalTime.1", "value": start_f, "rate": rate },
            "duration": { "OTIO_SCHEMA": "RationalTime.1", "value": dur_f, "rate": rate }
        });

        let mut tapelib_meta = serde_json::Map::new();
        tapelib_meta.insert("content_id".into(), json!(clip.content.to_string()));
        tapelib_meta.insert("source_start_s".into(), json!(start_s));
        tapelib_meta.insert("source_end_s".into(), json!(end_s));
        if let Some(lut_id) = clip.lut_id.as_deref()
            && !lut_id.is_empty()
        {
            tapelib_meta.insert("lut_id".into(), json!(lut_id));
        }

        video_children.push(json!({
            "OTIO_SCHEMA": "Clip.2",
            "name": display_name,
            "source_range": source_range,
            "media_references": {
                "DEFAULT_MEDIA": media_ref
            },
            "active_media_reference_key": "DEFAULT_MEDIA",
            "effects": [],
            "markers": clip_markers,
            "metadata": {
                "tapelib": Value::Object(tapelib_meta)
            }
        }));

        audio_children.push(json!({
            "OTIO_SCHEMA": "Clip.2",
            "name": display_name,
            "source_range": source_range,
            "media_references": {
                "DEFAULT_MEDIA": media_ref
            },
            "active_media_reference_key": "DEFAULT_MEDIA",
            "effects": [],
            "markers": [],
            "metadata": {
                "tapelib": {
                    "content_id": clip.content.to_string()
                }
            }
        }));
    }

    let tl_markers: Vec<Value> = spec
        .markers
        .iter()
        .map(|m| otio_marker(m, tl_fps))
        .collect();

    json!({
        "OTIO_SCHEMA": "Timeline.1",
        "name": spec.name,
        "global_start_time": {
            "OTIO_SCHEMA": "RationalTime.1",
            "value": 0.0,
            "rate": tl_fps
        },
        "tracks": {
            "OTIO_SCHEMA": "Stack.1",
            "name": "tracks",
            "children": [
                {
                    "OTIO_SCHEMA": "Track.1",
                    "name": "V1",
                    "kind": "Video",
                    "children": video_children,
                    "effects": [],
                    "markers": tl_markers,
                    "metadata": {}
                },
                {
                    "OTIO_SCHEMA": "Track.1",
                    "name": "A1",
                    "kind": "Audio",
                    "children": audio_children,
                    "effects": [],
                    "markers": [],
                    "metadata": {}
                }
            ],
            "effects": [],
            "markers": [],
            "metadata": {}
        },
        "metadata": {
            "tapelib": {
                "generator": "tapelib-edit",
                "schema": 1
            }
        }
    })
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn fcp7_rate_xml(fps: f64) -> (u32, bool) {
    let f = clean_fps(fps);
    let rounded = f.round();
    let ntsc = (f - rounded * 1000.0 / 1001.0).abs() < 0.02;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let tb = (rounded as u32).max(1);
    (tb, ntsc)
}

fn append_fcp7_marker(out: &mut String, indent: &str, m: &TimelineMarker, rate: f64) {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let in_f = (m.start_s.max(0.0) * rate).round() as u64;
    let out_f = if m.duration_s > 0.01 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let dur_f = (m.duration_s * rate).round().max(1.0) as u64;
        (in_f + dur_f).to_string()
    } else {
        "-1".to_owned()
    };
    let (r, g, b) = marker_rgb(&m.color);
    let _ = write!(
        out,
        "{indent}<marker>\n\
         {indent}  <name>{}</name>\n\
         {indent}  <comment>{}</comment>\n\
         {indent}  <in>{in_f}</in>\n\
         {indent}  <out>{out_f}</out>\n\
         {indent}  <color><alpha>255</alpha><red>{r}</red><green>{g}</green><blue>{b}</blue></color>\n\
         {indent}</marker>\n",
        xml_escape(&m.name),
        xml_escape(&m.comment),
    );
}

/// Builds a Final Cut Pro 7 `xmeml` v5 XML document importable by DaVinci Resolve and Premiere Pro,
/// preserving Tapelib `__vl-<tag>` proxy paths and clip/sequence markers.
#[must_use]
pub fn build_fcp7_xml(spec: &TimelineSpec) -> String {
    let tl_fps = clean_fps(spec.fps);
    let (tl_tb, tl_ntsc) = fcp7_rate_xml(tl_fps);

    let mut clip_xml = String::new();
    let mut cursor: u64 = 0;

    for (idx, clip) in spec.clips.iter().enumerate() {
        let rate = clean_fps(if clip.fps > 1.0 { clip.fps } else { tl_fps });
        let (tb, ntsc) = fcp7_rate_xml(rate);
        let start_s = clip.start_s.max(0.0);
        let end_s = clip.end_s.max(start_s + 1.0 / rate);
        let avail_s = clip.duration_s.max(end_s);

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let in_f = (start_s * rate).round() as u64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let dur_f = ((end_s - start_s) * rate).round().max(1.0) as u64;
        let out_f = in_f + dur_f;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let avail_f = (avail_s * rate).round().max(out_f as f64) as u64;

        let ext = clip.proxy_ext.as_deref().unwrap_or("mov");
        let file_name = proxy_file_name(&clip.original_path, &clip.content, ext);
        let display_name = clip.label.clone().unwrap_or_else(|| {
            clip.original_path
                .rsplit('/')
                .next()
                .unwrap_or(&clip.original_path)
                .to_owned()
        });
        let rec_start = cursor;
        let rec_end = cursor + dur_f;
        cursor = rec_end;

        let file_id = format!("file-{}", idx + 1);
        let clip_id = format!("clipitem-{}", idx + 1);

        let _ = write!(
            clip_xml,
            "          <clipitem id=\"{clip_id}\">\n\
             \x20           <name>{}</name>\n\
             \x20           <duration>{avail_f}</duration>\n\
             \x20           <rate><timebase>{tb}</timebase><ntsc>{ntsc}</ntsc></rate>\n\
             \x20           <start>{rec_start}</start>\n\
             \x20           <end>{rec_end}</end>\n\
             \x20           <in>{in_f}</in>\n\
             \x20           <out>{out_f}</out>\n\
             \x20           <file id=\"{file_id}\">\n\
             \x20             <name>{}</name>\n\
             \x20             <pathurl>file://localhost/{}</pathurl>\n\
             \x20             <rate><timebase>{tb}</timebase><ntsc>{ntsc}</ntsc></rate>\n\
             \x20             <duration>{avail_f}</duration>\n\
             \x20           </file>\n",
            xml_escape(&display_name),
            xml_escape(&file_name),
            xml_escape(&file_name),
        );
        for m in &clip.markers {
            if m.start_s >= start_s - 0.05 && m.start_s <= end_s + 0.05 {
                append_fcp7_marker(&mut clip_xml, "            ", m, rate);
            }
        }
        clip_xml.push_str("          </clipitem>\n");
    }

    let mut seq_markers = String::new();
    for m in &spec.markers {
        append_fcp7_marker(&mut seq_markers, "    ", m, tl_fps);
    }

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE xmeml>\n\
         <xmeml version=\"5\">\n\
         \x20 <sequence id=\"sequence-1\">\n\
         \x20   <name>{}</name>\n\
         \x20   <duration>{cursor}</duration>\n\
         \x20   <rate><timebase>{tl_tb}</timebase><ntsc>{tl_ntsc}</ntsc></rate>\n\
         {seq_markers}\
         \x20   <media>\n\
         \x20     <video>\n\
         \x20       <track>\n\
         {clip_xml}\
         \x20       </track>\n\
         \x20     </video>\n\
         \x20   </media>\n\
         \x20 </sequence>\n\
         </xmeml>\n",
        xml_escape(&spec.name),
    )
}

/// Extracts all OTIO `Marker.2` entries from a timeline (sequence tracks + clips).
#[must_use]
pub fn extract_otio_markers(timeline: &Value) -> Vec<TimelineMarker> {
    let mut out = Vec::new();
    let parse_one = |m: &Value| -> Option<TimelineMarker> {
        let mr = m.get("marked_range")?;
        let st = mr.get("start_time")?;
        let rate = st.get("rate")?.as_f64().filter(|&r| r > 0.0)?;
        let start_s = st.get("value")?.as_f64()? / rate;
        let dur_s = mr
            .get("duration")
            .and_then(|d| {
                let r = d.get("rate")?.as_f64().filter(|&r| r > 0.0)?;
                Some(d.get("value")?.as_f64()? / r)
            })
            .unwrap_or(0.0);
        let name = m
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let color = m
            .get("color")
            .and_then(Value::as_str)
            .unwrap_or("BLUE")
            .to_owned();
        let comment = m
            .pointer("/metadata/tapelib/comment")
            .or_else(|| m.pointer("/metadata/comment"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Some(TimelineMarker {
            start_s,
            duration_s: dur_s.max(0.0),
            name,
            comment,
            color,
        })
    };

    if let Some(tracks) = timeline
        .pointer("/tracks/children")
        .and_then(Value::as_array)
    {
        for track in tracks {
            if let Some(ms) = track.get("markers").and_then(Value::as_array) {
                for m in ms {
                    if let Some(parsed) = parse_one(m) {
                        out.push(parsed);
                    }
                }
            }
            if let Some(children) = track.get("children").and_then(Value::as_array) {
                for child in children {
                    if let Some(ms) = child.get("markers").and_then(Value::as_array) {
                        for m in ms {
                            if let Some(parsed) = parse_one(m) {
                                out.push(parsed);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// Extracts all `<marker>` entries from an FCP7 `xmeml` document.
pub fn extract_fcp7_markers(xml: &str) -> Result<Vec<TimelineMarker>, String> {
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .map_err(|e| format!("not FCP7 XML: {e}"))?;

    let rate_of = |n: roxmltree::Node<'_, '_>| -> Option<f64> {
        let r = n.children().find(|c| c.has_tag_name("rate"))?;
        let tb: f64 = r
            .children()
            .find(|c| c.has_tag_name("timebase"))?
            .text()?
            .trim()
            .parse()
            .ok()?;
        let ntsc = r
            .children()
            .find(|c| c.has_tag_name("ntsc"))
            .and_then(|x| x.text())
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("true"));
        Some(if ntsc { tb * 1000.0 / 1001.0 } else { tb })
    };

    let seq_rate = doc
        .descendants()
        .find(|n| n.has_tag_name("sequence"))
        .and_then(rate_of)
        .unwrap_or(25.0);

    let mut out = Vec::new();
    for m in doc.descendants().filter(|n| n.has_tag_name("marker")) {
        let rate = m.parent().and_then(rate_of).unwrap_or(seq_rate);
        let child_text = |tag: &str| {
            m.children()
                .find(|c| c.has_tag_name(tag))
                .and_then(|c| c.text())
                .map_or("", str::trim)
                .to_owned()
        };
        let in_f: f64 = child_text("in").parse().unwrap_or(0.0);
        let out_f: f64 = child_text("out").parse().unwrap_or(-1.0);
        let start_s = (in_f / rate).max(0.0);
        let duration_s = if out_f > in_f {
            (out_f - in_f) / rate
        } else {
            0.0
        };
        out.push(TimelineMarker {
            start_s,
            duration_s,
            name: child_text("name"),
            comment: child_text("comment"),
            color: "BLUE".to_owned(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Asset, Segment, items, plan, plan_items};

    #[test]
    fn otio_and_fcp7_exports_roundtrip_clips_frames_and_markers() {
        let c1 = ContentId::of(b"shot-one");
        let c2 = ContentId::of(b"shot-two");
        let spec = TimelineSpec {
            name: "Lake Selects".into(),
            fps: 25.0,
            clips: vec![
                TimelineClipSpec {
                    content: c1,
                    original_path: "DCIM/100/C0001.MP4".into(),
                    label: Some("Wide lake pan".into()),
                    start_s: 2.0,
                    end_s: 6.0,
                    fps: 25.0,
                    duration_s: 20.0,
                    proxy_ext: Some("mov".into()),
                    markers: vec![TimelineMarker {
                        start_s: 3.0,
                        duration_s: 0.0,
                        name: "Best light".into(),
                        comment: "Sun breaks through clouds".into(),
                        color: "GREEN".into(),
                    }],
                    lut_id: Some("lut-slog3-rec709".into()),
                },
                TimelineClipSpec {
                    content: c2,
                    original_path: "DCIM/100/C0002.MP4".into(),
                    label: Some("Drone reveal".into()),
                    start_s: 1.0,
                    end_s: 3.0,
                    fps: 25.0,
                    duration_s: 15.0,
                    proxy_ext: Some("mov".into()),
                    markers: vec![],
                    lut_id: None,
                },
            ],
            markers: vec![TimelineMarker {
                start_s: 4.0,
                duration_s: 0.0,
                name: "Music beat".into(),
                comment: "Cut to drone".into(),
                color: "YELLOW".into(),
            }],
        };

        let assets = vec![
            Asset {
                id: c1,
                timebase: Some(25.0),
                vfr: false,
                start_tc: None,
                original_dims: None,
                proxy_dims: None,
            },
            Asset {
                id: c2,
                timebase: Some(25.0),
                vfr: false,
                start_tc: None,
                original_dims: None,
                proxy_dims: None,
            },
        ];

        // 1. OTIO round-trip -> exact Plan + markers preserved!
        let otio = build_otio(&spec);
        let p_otio = plan(&otio, &assets).expect("exported OTIO must resolve cleanly");
        assert_eq!(p_otio.assets, vec![c1, c2]);
        assert_eq!(p_otio.frames(), 150); // 4s + 2s @ 25fps
        match &p_otio.segments[0] {
            Segment::Clip {
                content,
                start_s,
                frames,
                lut_id,
                ..
            } => {
                assert_eq!(*content, c1);
                assert!((*start_s - 2.0).abs() < 1e-6);
                assert_eq!(*frames, 100);
                assert_eq!(lut_id.as_deref(), Some("lut-slog3-rec709"));
            }
            other @ Segment::Gap { .. } => panic!("expected clip, got {other:?}"),
        }
        let otio_markers = extract_otio_markers(&otio);
        assert_eq!(otio_markers.len(), 2);
        assert!(
            otio_markers
                .iter()
                .any(|m| m.name == "Best light" && m.color == "GREEN")
        );
        assert!(
            otio_markers
                .iter()
                .any(|m| m.name == "Music beat" && m.comment == "Cut to drone")
        );

        // 2. FCP7 XML round-trip -> identical Plan + markers preserved!
        let xml = build_fcp7_xml(&spec);
        let xml_items = items("fcp7", xml.as_bytes()).expect("exported FCP7 XML must parse");
        let p_xml = plan_items(&xml_items, &assets).expect("exported FCP7 XML must resolve");
        assert_eq!(p_xml.assets, vec![c1, c2]);
        assert_eq!(p_xml.frames(), 150);
        let xml_markers = extract_fcp7_markers(&xml).unwrap();
        assert_eq!(xml_markers.len(), 2);
        assert!(xml_markers.iter().any(|m| m.name == "Best light"));
    }
}
