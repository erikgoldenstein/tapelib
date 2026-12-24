//! Final Cut Pro 7 XML (`xmeml`), as Premiere, Resolve and others export it: the clip items of
//! the first video track of the first sequence, as [`Item`]s. `in`/`out` count frames from the
//! media's first frame (not timecode); gaps are implied by `start`.

use crate::otio::Item;
use crate::transform::{ClipTransform, Crop, Dimensions, TransformKeyframe};

fn child<'a>(n: roxmltree::Node<'a, 'a>, name: &str) -> Option<roxmltree::Node<'a, 'a>> {
    n.children().find(|c| c.has_tag_name(name))
}

fn num(n: roxmltree::Node<'_, '_>, name: &str) -> Option<f64> {
    child(n, name)?.text()?.trim().parse().ok()
}

fn rate_of(n: roxmltree::Node<'_, '_>) -> Option<f64> {
    let r = child(n, "rate")?;
    let tb = num(r, "timebase")?;
    let ntsc = child(r, "ntsc")
        .and_then(|x| x.text())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("true"));
    Some(if ntsc { tb * 1000.0 / 1001.0 } else { tb })
}

/// Items of the first video track; `file` elements referenced by `id` only are resolved.
pub fn items(xml: &str) -> Result<Vec<Item>, String> {
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .map_err(|e| format!("not FCP7 XML: {e}"))?;
    let seq = doc
        .descendants()
        .find(|n| n.has_tag_name("sequence"))
        .ok_or("no <sequence>")?;
    let seq_rate = rate_of(seq).unwrap_or(25.0);
    let track = seq
        .descendants()
        .find(|n| n.has_tag_name("video"))
        .and_then(|v| child(v, "track"))
        .ok_or("no video track")?;
    let files: std::collections::BTreeMap<&str, roxmltree::Node<'_, '_>> = doc
        .descendants()
        .filter(|n| {
            n.has_tag_name("file") && n.attribute("id").is_some() && child(*n, "pathurl").is_some()
        })
        .filter_map(|n| Some((n.attribute("id")?, n)))
        .collect();
    let mut out = Vec::new();
    let mut pos = 0.0;
    for ci in track.children().filter(|c| c.has_tag_name("clipitem")) {
        let rate = rate_of(ci).unwrap_or(seq_rate);
        let (start, end) = (
            num(ci, "start").ok_or("clipitem without start")?,
            num(ci, "end").ok_or("clipitem without end")?,
        );
        let (inp, outp) = (num(ci, "in").unwrap_or(0.0), num(ci, "out").unwrap_or(0.0));
        // Transitions leave start/end at -1; such clips are not supported (refused below).
        if start < 0.0 || end < 0.0 {
            return Err(
                "clipitem with a transition (start/end -1): flatten transitions before sending"
                    .into(),
            );
        }
        if start > pos {
            out.push(gap(pos, start - pos, rate));
        }
        let file = child(ci, "file").map(|f| {
            f.attribute("id")
                .and_then(|id| files.get(id).copied())
                .unwrap_or(f)
        });
        let url = file
            .and_then(|f| child(f, "pathurl"))
            .and_then(|p| p.text())
            .map(str::to_owned);
        let proxy_dims = file
            .and_then(file_dimensions)
            .or_else(|| url.as_deref().and_then(crate::proxy_dims_of));
        let transform = parse_filters(ci, rate, inp);
        let dur = end - start;
        // Speed from a Time Remap / speed effect, else from the source span.
        let speed = if dur > 0.0 && outp > inp {
            ((outp - inp) / dur * 1e6).round() / 1e6
        } else {
            1.0
        };
        out.push(Item {
            track: 0,
            kind: "Video".into(),
            schema: "Clip.2".into(),
            name: child(ci, "name").and_then(|n| n.text()).map(str::to_owned),
            record_start: start,
            duration: dur,
            rate,
            source_start: Some(inp),
            available_start: Some(0.0),
            available_duration: None,
            target_url: url,
            effects: if (speed - 1.0).abs() > 1e-6 {
                vec![serde_json::json!({"schema": "LinearTimeWarp.1", "time_scalar": speed})]
            } else {
                vec![]
            },
            metadata_keys: vec![],
            proxy_dims,
            transform,
            lut_id: None,
        });
        pos = end;
    }
    Ok(out)
}

fn file_dimensions(file: roxmltree::Node<'_, '_>) -> Option<Dimensions> {
    let sc = file
        .descendants()
        .find(|n| n.has_tag_name("video"))?
        .children()
        .find(|c| c.has_tag_name("samplecharacteristics"))?;
    let w = num(sc, "width")?.round();
    let h = num(sc, "height")?.round();
    if w > 0.0 && h > 0.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(Dimensions::new(w as u32, h as u32))
    } else {
        None
    }
}

fn parse_pair_node(n: roxmltree::Node<'_, '_>) -> Option<(f64, f64)> {
    Some((num(n, "horiz")?, num(n, "vert")?))
}

/// Parses FCP7 XML `<filter><effect>` Basic Motion & Crop parameters (including `<keyframe>`s)
/// into a canonical normalized [`ClipTransform`].
fn parse_filters(ci: roxmltree::Node<'_, '_>, rate: f64, clip_in: f64) -> Option<ClipTransform> {
    let mut tf = ClipTransform::default();
    let mut found = false;
    let mut kf_map: std::collections::BTreeMap<i64, TransformKeyframe> =
        std::collections::BTreeMap::new();
    let fps = if rate > 0.0 { rate } else { 25.0 };

    for filter in ci.children().filter(|c| c.has_tag_name("filter")) {
        let Some(effect) = child(filter, "effect") else {
            continue;
        };
        let eff_id = child(effect, "effectid")
            .and_then(|n| n.text())
            .unwrap_or("")
            .to_ascii_lowercase();
        let eff_name = child(effect, "name")
            .and_then(|n| n.text())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_motion = eff_id == "basic" || eff_name.contains("motion");
        let is_crop = eff_id == "crop" || eff_name.contains("crop");
        if !is_motion && !is_crop {
            continue;
        }
        for param in effect.children().filter(|c| c.has_tag_name("parameter")) {
            let pid = child(param, "parameterid")
                .and_then(|n| n.text())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if is_motion {
                match pid.as_str() {
                    "scale" => {
                        if let Some(v) = num(param, "value") {
                            let s = v / 100.0;
                            tf.scale = (s, s);
                            found = true;
                        }
                        for kf in param.children().filter(|c| c.has_tag_name("keyframe")) {
                            if let (Some(when), Some(v)) = (num(kf, "when"), num(kf, "value")) {
                                let t = ((when - clip_in) / fps).max(0.0);
                                #[allow(clippy::cast_possible_truncation)]
                                let key = (t * 1_000_000.0).round() as i64;
                                let entry = kf_map.entry(key).or_insert(TransformKeyframe {
                                    time_s: t,
                                    position: None,
                                    anchor: None,
                                    scale: None,
                                    rotation_deg: None,
                                    crop: None,
                                });
                                let s = v / 100.0;
                                entry.scale = Some((s, s));
                                found = true;
                            }
                        }
                    }
                    "rotation" => {
                        if let Some(v) = num(param, "value") {
                            tf.rotation_deg = v;
                            found = true;
                        }
                        for kf in param.children().filter(|c| c.has_tag_name("keyframe")) {
                            if let (Some(when), Some(v)) = (num(kf, "when"), num(kf, "value")) {
                                let t = ((when - clip_in) / fps).max(0.0);
                                #[allow(clippy::cast_possible_truncation)]
                                let key = (t * 1_000_000.0).round() as i64;
                                let entry = kf_map.entry(key).or_insert(TransformKeyframe {
                                    time_s: t,
                                    position: None,
                                    anchor: None,
                                    scale: None,
                                    rotation_deg: None,
                                    crop: None,
                                });
                                entry.rotation_deg = Some(v);
                                found = true;
                            }
                        }
                    }
                    "center" => {
                        if let Some(val_node) = child(param, "value")
                            && let Some(pt) = parse_pair_node(val_node)
                        {
                            tf.position = pt;
                            found = true;
                        }
                        for kf in param.children().filter(|c| c.has_tag_name("keyframe")) {
                            if let (Some(when), Some(val_node)) =
                                (num(kf, "when"), child(kf, "value"))
                                && let Some(pt) = parse_pair_node(val_node)
                            {
                                let t = ((when - clip_in) / fps).max(0.0);
                                #[allow(clippy::cast_possible_truncation)]
                                let key = (t * 1_000_000.0).round() as i64;
                                let entry = kf_map.entry(key).or_insert(TransformKeyframe {
                                    time_s: t,
                                    position: None,
                                    anchor: None,
                                    scale: None,
                                    rotation_deg: None,
                                    crop: None,
                                });
                                entry.position = Some(pt);
                                found = true;
                            }
                        }
                    }
                    "anchorpoint" => {
                        // FCP7 anchorpoint is offset from frame center (-0.5..0.5) -> normalized (0..1)
                        if let Some(val_node) = child(param, "value")
                            && let Some((hx, vy)) = parse_pair_node(val_node)
                        {
                            tf.anchor = (0.5 + hx, 0.5 + vy);
                            found = true;
                        }
                    }
                    _ => {}
                }
            }
            if is_crop {
                let mut crop = tf.crop;
                let mut touched = false;
                if let Some(v) = num(param, "value") {
                    let frac = v / 100.0;
                    match pid.as_str() {
                        "left" => {
                            crop.left = frac;
                            touched = true;
                        }
                        "right" => {
                            crop.right = frac;
                            touched = true;
                        }
                        "top" => {
                            crop.top = frac;
                            touched = true;
                        }
                        "bottom" => {
                            crop.bottom = frac;
                            touched = true;
                        }
                        _ => {}
                    }
                }
                if touched {
                    tf.crop = Crop { ..crop };
                    found = true;
                }
            }
        }
    }

    if !kf_map.is_empty() {
        tf.keyframes = kf_map.into_values().collect();
    }
    (found && !tf.is_identity()).then_some(tf)
}

pub(crate) fn gap(at: f64, frames: f64, rate: f64) -> Item {
    Item {
        track: 0,
        kind: "Video".into(),
        schema: "Gap.1".into(),
        name: None,
        record_start: at,
        duration: frames,
        rate,
        source_start: None,
        available_start: None,
        available_duration: None,
        target_url: None,
        effects: vec![],
        metadata_keys: vec![],
        proxy_dims: None,
        transform: None,
        lut_id: None,
    }
}
