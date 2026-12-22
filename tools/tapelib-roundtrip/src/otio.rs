//! `OpenTimelineIO` (JSON) as exported by an editor: what each clip carries, conform of proxy
//! references to originals by embedded asset ID, and the frame sequence a render must show.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::fixtures::{Asset, Manifest};
use crate::strip::Stamp;

pub use tapelib_edit::otio::{Item, source_seconds, time_scalar, url_path, walk_refs};

pub fn load(path: &Path) -> Result<Value> {
    tapelib_edit::otio::load(path).map_err(anyhow::Error::msg)
}

pub fn items(timeline: &Value) -> Result<Vec<Item>> {
    tapelib_edit::otio::items(timeline).map_err(anyhow::Error::msg)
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

/// Point every clip at its original and rescale any source-pixel spatial metadata
/// (e.g. FilmCraft `metadata.filmcraft` Motion anchor/crop/keyframes) by `original ÷ proxy`.
/// Any unresolved or ambiguous reference aborts (PLAN.md: rejected loudly, never guessed).
pub fn conform(timeline: &mut Value, m: &Manifest) -> Result<usize> {
    let report = tapelib_edit::conform::conform_otio(timeline, &|url| {
        let a = resolve(m, url).map_err(|e| e.to_string())?;
        let orig_dims = (a.original_width > 0 && a.original_height > 0)
            .then(|| tapelib_edit::Dimensions::new(a.original_width, a.original_height));
        let proxy_dims = (a.proxy_width > 0 && a.proxy_height > 0)
            .then(|| tapelib_edit::Dimensions::new(a.proxy_width, a.proxy_height));
        Ok(tapelib_edit::conform::MediaTarget {
            id: tapelib_core::id::ContentId::of(a.id.as_bytes()),
            target_url: format!("file://{}", a.original.display()),
            original_dims: orig_dims,
            source_dims: proxy_dims,
            target_dims: orig_dims,
        })
    })
    .map_err(|errs| anyhow::anyhow!("conform refused: {}", errs.join("; ")))?;
    Ok(report.clips_updated)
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
    use std::path::PathBuf;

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
            original_width: 1920,
            original_height: 1080,
            proxy_width: 960,
            proxy_height: 540,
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
