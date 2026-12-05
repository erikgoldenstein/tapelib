//! `OpenTimelineIO` (JSON) as exported by an editor: what each clip carries, conform of proxy
//! references to originals by embedded asset ID, and the frame sequence a render must show.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::fixtures::{Asset, Manifest};
use crate::strip::Stamp;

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
    serde_json::from_slice(&std::fs::read(path)?)
        .with_context(|| format!("parsing {}", path.display()))
}

pub fn items(timeline: &Value) -> Result<Vec<Item>> {
    let tracks = timeline
        .pointer("/tracks/children")
        .and_then(Value::as_array)
        .context("timeline has no tracks.children")?;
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
                target_url: mr
                    .and_then(|m| m.get("target_url"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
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
            });
            if !is_transition {
                pos += dur;
            }
        }
    }
    Ok(out)
}

fn url_path(url: &str) -> PathBuf {
    let p = url.strip_prefix("file://").unwrap_or(url);
    // Minimal percent-decoding for the characters an editor is likely to escape.
    PathBuf::from(
        p.replace("%20", " ")
            .replace("%23", "#")
            .replace("%25", "%"),
    )
}

/// The asset a media reference points to: by the `__vl-<id>` suffix, else by exact path.
pub fn resolve<'a>(m: &'a Manifest, url: &str) -> Result<&'a Asset> {
    let path = url_path(url);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let by_id: Vec<&Asset> = m
        .assets
        .iter()
        .filter(|a| name.contains(&format!("__vl-{}", a.id)))
        .collect();
    let hits = if by_id.is_empty() {
        m.assets
            .iter()
            .filter(|a| a.proxy == path || a.original == path)
            .collect()
    } else {
        by_id
    };
    match hits.as_slice() {
        [a] => Ok(a),
        [] => bail!("unresolved reference {url}"),
        _ => bail!("ambiguous reference {url}"),
    }
}

/// Point every clip at its original. Any unresolved or ambiguous reference aborts
/// (PLAN.md: rejected loudly, never guessed).
pub fn conform(timeline: &mut Value, m: &Manifest) -> Result<usize> {
    let mut n = 0;
    let mut errors = Vec::new();
    walk_refs(timeline, &mut |r| {
        if let Some(url) = r
            .get("target_url")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            match resolve(m, &url) {
                Ok(a) => {
                    r["target_url"] = Value::String(format!("file://{}", a.original.display()));
                    n += 1;
                }
                Err(e) => errors.push(e.to_string()),
            }
        }
    });
    if !errors.is_empty() {
        bail!("conform refused: {}", errors.join("; "));
    }
    Ok(n)
}

fn walk_refs(v: &mut Value, f: &mut dyn FnMut(&mut Value)) {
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

#[derive(Debug, Serialize)]
pub struct Expected {
    pub frames: Vec<Option<Stamp>>,
    /// How clip source starts were interpreted, per clip.
    pub notes: Vec<String>,
}

/// Presentation times (seconds from the first frame, ascending) of every frame of a file.
pub fn frame_times(path: &Path) -> Result<Vec<f64>> {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time",
        ])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()?;
    if !out.status.success() {
        bail!(
            "ffprobe {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let mut t: Vec<f64> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .collect();
    t.sort_by(f64::total_cmp);
    let first = *t.first().context("no video packets")?;
    Ok(t.into_iter().map(|x| x - first).collect())
}

/// Speed of a clip from its `LinearTimeWarp`.
fn time_scalar(it: &Item) -> f64 {
    it.effects
        .iter()
        .find_map(|e| e.get("time_scalar").and_then(Value::as_f64))
        .unwrap_or(1.0)
}

/// Source time (seconds into the file) where a clip starts: OTIO states it in the clip's
/// rate, relative to the media's available range (which carries the start timecode).
fn source_seconds(it: &Item) -> f64 {
    let rate = if it.rate > 0.0 { it.rate } else { 25.0 };
    (it.source_start.unwrap_or(0.0) - it.available_start.unwrap_or(0.0)) / rate
}

/// The stamps a render of the first video track must show, frame by frame, according to the
/// OTIO itself. Time-based, as OTIO is: output frame `i` of a clip shows the last source frame
/// whose real timestamp is at or before `start + i · speed / rate` — exact for constant-rate
/// media and the only correct reading for variable-rate sources. Gaps are `None`.
pub fn expected(
    items: &[Item],
    m: &Manifest,
    times: &dyn Fn(&Asset) -> Result<Vec<f64>>,
) -> Result<Expected> {
    let track = items
        .iter()
        .find(|i| i.kind == "Video" && i.schema.starts_with("Clip"))
        .map(|i| i.track)
        .context("no video clip")?;
    let mut frames = Vec::new();
    let mut notes = Vec::new();
    for it in items.iter().filter(|i| i.track == track) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = it.duration.round() as usize;
        if it.schema.starts_with("Gap") {
            frames.extend(std::iter::repeat_n(None, n));
            continue;
        }
        if !it.schema.starts_with("Clip") {
            continue;
        }
        let url = it
            .target_url
            .as_deref()
            .context("clip without media reference")?;
        let asset = resolve(m, url)?;
        let pts = times(asset)?;
        let (t0, scalar) = (source_seconds(it), time_scalar(it));
        let rate = if it.rate > 0.0 { it.rate } else { 25.0 };
        notes.push(format!(
            "{}: source start {:?} − available start {:?} at {rate} fps = {t0:.4} s, speed {scalar}",
            it.name.as_deref().unwrap_or("?"),
            it.source_start,
            it.available_start,
        ));
        for i in 0..n {
            #[allow(clippy::cast_precision_loss)]
            let t = t0 + i as f64 * scalar / rate + 1e-6;
            let k = pts.partition_point(|p| *p <= t).saturating_sub(1);
            frames.push(Some(Stamp {
                clip: asset.clip,
                frame: u32::try_from(k)?,
            }));
        }
    }
    Ok(Expected { frames, notes })
}

#[derive(Debug, Serialize)]
pub struct Verify {
    pub expected: usize,
    pub rendered: usize,
    pub matching: usize,
    /// First mismatches: (output frame, expected, rendered).
    pub first_mismatches: Vec<(usize, Option<Stamp>, Option<Stamp>)>,
}

#[must_use]
pub fn verify(expected: &[Option<Stamp>], rendered: &[Option<Stamp>]) -> Verify {
    let mut v = Verify {
        expected: expected.len(),
        rendered: rendered.len(),
        matching: 0,
        first_mismatches: vec![],
    };
    for i in 0..expected.len().max(rendered.len()) {
        let (e, r) = (
            expected.get(i).copied().flatten(),
            rendered.get(i).copied().flatten(),
        );
        if e == r && i < expected.len() && i < rendered.len() {
            v.matching += 1;
        } else if v.first_mismatches.len() < 20 {
            v.first_mismatches.push((i, e, r));
        }
    }
    v
}

/// One frame at `rate` as an exact ffmpeg timebase (`1/25`, `1001/30000` for NTSC rates).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn timebase(rate: f64) -> String {
    let ntsc = rate * 1.001;
    if (ntsc - ntsc.round()).abs() < 1e-3 && (rate - rate.round()).abs() > 1e-3 {
        format!("1001/{}", (ntsc.round() as u64) * 1000)
    } else {
        format!("1/{}", rate.round() as u64)
    }
}

/// Reference render of the first video track with ffmpeg, from whatever the OTIO references
/// (after `conform`: the originals). Independent of any editor: trims by file frame, applies
/// `LinearTimeWarp` by retiming, fills gaps with black, at the track's rate and 1920×1080.
pub fn reference_render(items: &[Item], out: &Path) -> Result<()> {
    let track = items
        .iter()
        .find(|i| i.kind == "Video" && i.schema.starts_with("Clip"))
        .map(|i| i.track)
        .context("no video clip")?;
    let rate = items
        .iter()
        .find(|i| i.track == track && i.rate > 0.0)
        .map_or(25.0, |i| i.rate);
    // Exact frame rate for ffmpeg (`30000/1001`, not 29.97).
    let fr = timebase(rate)
        .split_once('/')
        .map(|(a, b)| format!("{b}/{a}"))
        .unwrap_or_default();
    let mut inputs: Vec<String> = Vec::new();
    let mut graph = String::new();
    let mut labels = String::new();
    for (k, it) in items.iter().filter(|i| i.track == track).enumerate() {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = it.duration.round() as u64;
        if it.schema.starts_with("Gap") {
            #[allow(clippy::cast_precision_loss)]
            let d = n as f64 / rate;
            write!(
                graph,
                "color=black:s=1920x1080:r={fr}:d={d},format=yuv420p,setsar=1[v{k}];"
            )?;
        } else if it.schema.starts_with("Clip") {
            let url = it
                .target_url
                .as_deref()
                .context("clip without media reference")?;
            inputs.push(url_path(url).to_string_lossy().into_owned());
            let i = inputs.len() - 1;
            let (t0, scalar) = (source_seconds(it), time_scalar(it));
            // Real timestamps from 0; keep frames from the one shown at t0 (half a frame of
            // slack against float rounding), shift so t0 is 0, retime by the speed, then let
            // `fps` sample at the track rate: `round=up` gives each slot the last frame at or
            // before its start, the same rule as `expected`.
            let cut = (t0 - 0.5 / rate).max(0.0);
            write!(
                graph,
                "[{i}:v]settb=AVTB,setpts=PTS-STARTPTS,trim=start={cut},\
                 setpts=(PTS-({t0}/TB))/{scalar},\
                 fps={fr}:round=up,trim=start_frame=0:end_frame={n},setpts=PTS-STARTPTS,\
                 scale=1920:1080,format=yuv420p,setsar=1[v{k}];"
            )?;
        } else {
            continue;
        }
        write!(labels, "[v{k}]")?;
    }
    let segments = labels.matches('[').count();
    write!(graph, "{labels}concat=n={segments}:v=1:a=0[out]")?;
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-loglevel", "error", "-y"]);
    for i in &inputs {
        cmd.args(["-i", i]);
    }
    cmd.args([
        "-filter_complex",
        &graph,
        "-map",
        "[out]",
        "-c:v",
        "libx264",
        "-crf",
        "12",
    ])
    .args(["-r", &fr])
    .arg(out);
    let o = cmd.output()?;
    if !o.status.success() {
        bail!(
            "reference render failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn manifest() -> Manifest {
        let asset = |id: &str, clip, stem: &str| Asset {
            id: id.into(),
            clip,
            original: PathBuf::from(format!("/o/{stem}.mov")),
            proxy: PathBuf::from(format!("/p/{stem}__vl-{id}.mov")),
            fps: 25.0,
            timecode: None,
            vfr: false,
            frames: 200,
        };
        Manifest {
            v: 1,
            assets: vec![asset("b3-aaaa", 1, "A001"), asset("b3-bbbb", 2, "B002")],
        }
    }

    fn rt(v: f64) -> Value {
        json!({"OTIO_SCHEMA": "RationalTime.1", "rate": 25.0, "value": v})
    }

    fn clip(url: &str, start: f64, dur: f64, avail: f64, speed: Option<f64>) -> Value {
        let effects = speed.map_or(
            json!([]),
            |s| json!([{"OTIO_SCHEMA": "LinearTimeWarp.1", "effect_name": "", "time_scalar": s}]),
        );
        json!({
            "OTIO_SCHEMA": "Clip.2", "name": url,
            "source_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(start), "duration": rt(dur)},
            "media_references": {"DEFAULT_MEDIA": {"OTIO_SCHEMA": "ExternalReference.1", "target_url": url,
                "available_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(avail), "duration": rt(200.0)}}},
            "active_media_reference_key": "DEFAULT_MEDIA",
            "effects": effects
        })
    }

    fn timeline(children: &[Value]) -> Value {
        json!({"OTIO_SCHEMA": "Timeline.1", "tracks": {"OTIO_SCHEMA": "Stack.1", "children": [
            {"OTIO_SCHEMA": "Track.1", "kind": "Video", "children": children}]}})
    }

    #[test]
    fn expected_frames_with_timecode_speed_and_gap() {
        let t = timeline(&[
            // Source start in timecode frames (01:00:02:00 at 25 fps) → file frame 50.
            clip(
                "file:///p/A001__vl-b3-aaaa.mov",
                90_050.0,
                3.0,
                90_000.0,
                None,
            ),
            json!({"OTIO_SCHEMA": "Gap.1", "source_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(0.0), "duration": rt(2.0)}}),
            clip("file:///p/B002__vl-b3-bbbb.mov", 10.0, 4.0, 0.0, Some(0.5)),
        ]);
        #[allow(clippy::cast_precision_loss)]
        let cfr = |_: &Asset| Ok((0..200).map(|k| f64::from(k) / 25.0).collect());
        let e = expected(&items(&t).unwrap(), &manifest(), &cfr).unwrap();
        let s = |clip, frame| Some(Stamp { clip, frame });
        assert_eq!(
            e.frames,
            vec![
                s(1, 50),
                s(1, 51),
                s(1, 52),
                None,
                None,
                s(2, 10),
                s(2, 10),
                s(2, 11),
                s(2, 11)
            ]
        );
    }

    #[test]
    fn conform_maps_by_id_and_refuses_unknown() {
        let mut t = timeline(&[clip(
            "file:///elsewhere/A001__vl-b3-aaaa.mov",
            0.0,
            1.0,
            0.0,
            None,
        )]);
        assert_eq!(conform(&mut t, &manifest()).unwrap(), 1);
        assert_eq!(
            items(&t).unwrap()[0].target_url.as_deref(),
            Some("file:///o/A001.mov")
        );
        let mut bad = timeline(&[clip("file:///x/A001.mov", 0.0, 1.0, 0.0, None)]);
        assert!(
            conform(&mut bad, &manifest())
                .unwrap_err()
                .to_string()
                .contains("unresolved")
        );
    }

    #[test]
    fn verify_counts() {
        let s = |f| Some(Stamp { clip: 1, frame: f });
        let v = verify(&[s(0), s(1), s(2)], &[s(0), s(2)]);
        assert_eq!((v.matching, v.expected, v.rendered), (1, 3, 2));
    }
}
