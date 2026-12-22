//! Full container, stream, and tag inspection via `GStreamer`'s `Discoverer`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use gstreamer as gst;
use gstreamer_pbutils as pbutils;
use pbutils::prelude::*;
use tapelib_media::{AudioStreamInfo, MediaInspection, SubtitleStreamInfo, VideoStreamInfo};

use crate::{ct, uri};

fn format_tag_value(v: &gst::glib::SendValue) -> Option<String> {
    if let Ok(s) = v.get::<String>() {
        return Some(s);
    }
    if let Ok(n) = v.get::<u64>() {
        return Some(n.to_string());
    }
    if let Ok(n) = v.get::<i64>() {
        return Some(n.to_string());
    }
    if let Ok(n) = v.get::<u32>() {
        return Some(n.to_string());
    }
    if let Ok(n) = v.get::<i32>() {
        return Some(n.to_string());
    }
    if let Ok(f) = v.get::<f64>() {
        return Some(format!("{f:.4}"));
    }
    if let Ok(f) = v.get::<f32>() {
        return Some(format!("{f:.4}"));
    }
    if let Ok(b) = v.get::<bool>() {
        return Some(b.to_string());
    }
    if let Ok(dt) = v.get::<gst::DateTime>() {
        return dt.to_iso8601_string().ok().map(|s| s.to_string());
    }
    if let Ok(d) = v.get::<gst::glib::Date>() {
        if d.valid() {
            let month = match d.month() {
                gst::glib::DateMonth::January => 1,
                gst::glib::DateMonth::February => 2,
                gst::glib::DateMonth::March => 3,
                gst::glib::DateMonth::April => 4,
                gst::glib::DateMonth::May => 5,
                gst::glib::DateMonth::June => 6,
                gst::glib::DateMonth::July => 7,
                gst::glib::DateMonth::August => 8,
                gst::glib::DateMonth::September => 9,
                gst::glib::DateMonth::October => 10,
                gst::glib::DateMonth::November => 11,
                gst::glib::DateMonth::December => 12,
                _ => 0,
            };
            return Some(format!("{:04}-{month:02}-{:02}", d.year(), d.day()));
        }
        return None;
    }
    if let Ok(frac) = v.get::<gst::Fraction>() {
        return Some(format!("{}/{}", frac.numer(), frac.denom()));
    }
    if let Ok(sample) = v.get::<gst::Sample>() {
        let len = sample.buffer().map_or(0, gst::BufferRef::size);
        let mime = sample
            .caps()
            .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
            .unwrap_or_else(|| "binary".into());
        return Some(format!("<{mime}, {len} bytes>"));
    }
    if let Ok(buf) = v.get::<gst::Buffer>() {
        return Some(format!("<binary, {} bytes>", buf.size()));
    }
    // Fallback to GValue's string serialization when safe and short.
    v.serialize().ok().map(|s| {
        let s = s.to_string();
        if s.len() > 256 {
            format!("{}… ({} bytes)", &s[..256], s.len())
        } else {
            s
        }
    })
}

fn collect_tags(tags: Option<&gst::TagListRef>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(tags) = tags else {
        return out;
    };
    for (name, vals) in tags.iter_generic() {
        let parts: Vec<String> = vals.filter_map(format_tag_value).collect();
        if !parts.is_empty() {
            out.insert(name.to_string(), parts.join(", "));
        }
    }
    out
}

fn caps_info(caps: Option<gst::Caps>) -> (String, String) {
    let Some(caps) = caps else {
        return (String::new(), String::new());
    };
    let codec = caps
        .structure(0)
        .map(|s| s.name().to_string())
        .unwrap_or_default();
    (codec, caps.to_string())
}

fn nonzero(v: u32) -> Option<u32> {
    (v > 0).then_some(v)
}

/// Inspects a media file's container, streams, and tags without decoding the full stream.
pub fn inspect(path: &Path) -> Result<MediaInspection> {
    let d = pbutils::Discoverer::new(ct(Duration::from_secs(15)))?;
    let info = d.discover_uri(&uri(path)?)?;

    let container = info
        .stream_info()
        .and_then(|s| s.caps())
        .and_then(|c| c.structure(0).map(|st| st.name().to_string()));
    #[allow(clippy::cast_precision_loss)]
    let duration_s = info
        .duration()
        .map(|d| d.nseconds() as f64 / 1e9)
        .filter(|d| *d > 0.0)
        .or_else(|| duration_by_parsing(path));
    let seekable = info.is_seekable();
    let tags = collect_tags(info.tags().as_deref());

    let video = info
        .video_streams()
        .into_iter()
        .map(|v| {
            let (codec, caps) = caps_info(v.caps());
            let fr = v.framerate();
            let par = v.par();
            let fps = if fr.denom() > 0 {
                f64::from(fr.numer()) / f64::from(fr.denom())
            } else {
                0.0
            };
            VideoStreamInfo {
                codec,
                caps,
                width: v.width(),
                height: v.height(),
                fps_num: fr.numer(),
                fps_den: fr.denom(),
                fps,
                par_num: par.numer(),
                par_den: par.denom(),
                bitrate: nonzero(v.bitrate()),
                max_bitrate: nonzero(v.max_bitrate()),
                depth: nonzero(v.depth()),
                interlaced: v.is_interlaced(),
                is_image: v.is_image(),
                tags: collect_tags(v.tags().as_deref()),
            }
        })
        .collect();

    let audio = info
        .audio_streams()
        .into_iter()
        .map(|a| {
            let (codec, caps) = caps_info(a.caps());
            AudioStreamInfo {
                codec,
                caps,
                channels: a.channels(),
                sample_rate: a.sample_rate(),
                bitrate: nonzero(a.bitrate()),
                max_bitrate: nonzero(a.max_bitrate()),
                depth: nonzero(a.depth()),
                language: a.language().map(|s| s.to_string()),
                tags: collect_tags(a.tags().as_deref()),
            }
        })
        .collect();

    let subtitles = info
        .subtitle_streams()
        .into_iter()
        .map(|s| {
            let (codec, _) = caps_info(s.caps());
            SubtitleStreamInfo {
                codec,
                language: s.language().map(|l| l.to_string()),
                tags: collect_tags(s.tags().as_deref()),
            }
        })
        .collect();

    Ok(MediaInspection {
        container,
        duration_s,
        seekable,
        tags,
        video,
        audio,
        subtitles,
    })
}

/// The duration from the stream itself (demux and parse, no decoding), for files whose
/// container does not state it: the discoverer reports 0 for short MPEG-TS clips, and VOD HLS
/// needs a duration. Reads the file once; callers cache the inspection per content.
fn duration_by_parsing(path: &Path) -> Option<f64> {
    use std::sync::{Arc, Mutex};
    let pipeline =
        gst::parse::launch("filesrc name=src ! parsebin ! fakesink name=sink sync=false")
            .ok()?
            .downcast::<gst::Pipeline>()
            .ok()?;
    pipeline.by_name("src")?.set_property("location", path);
    // (first PTS, last PTS + duration), over every buffer reaching the sink.
    let span: Arc<Mutex<(Option<u64>, u64)>> = Arc::new(Mutex::new((None, 0)));
    let s = span.clone();
    pipeline.by_name("sink")?.static_pad("sink")?.add_probe(
        gst::PadProbeType::BUFFER,
        move |_, info| {
            if let Some(b) = info.buffer()
                && let Some(pts) = b.pts()
            {
                let mut g = s.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let p = pts.nseconds();
                g.0 = Some(g.0.map_or(p, |f| f.min(p)));
                g.1 =
                    g.1.max(p + b.duration().map_or(0, gst::ClockTime::nseconds));
            }
            gst::PadProbeReturn::Ok
        },
    );
    crate::run_to_eos(&pipeline, Duration::from_secs(120)).ok()?;
    let (first, end) = *span
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    #[allow(clippy::cast_precision_loss)]
    let d = end.saturating_sub(first?) as f64 / 1e9;
    (d > 0.0).then_some(d)
}
