//! Native GStreamer input preparation for modular content analyzers (`docs/content-analysis.md`).
//!
//! Prepares isolated inputs (e.g. mono 16 kHz WAV for speech/Whisper, or head/tail slices for
//! QR/audio markers) without spawning FFmpeg on the server (`PLAN.md` invariant 14 / ADR 0015).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use serde::{Deserialize, Serialize};
use tapelib_analysis::manifest::{InputSpec, RenditionKind, SelectionSpec};

use crate::{discover, run_to_eos};

/// One prepared file emitted by [`prepare_input`], with explicit original-relative timeline mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedInputFile {
    pub index: usize,
    pub path: PathBuf,
    pub mime: String,
    pub stream: String,
    pub source_start_us: i64,
    pub source_end_us: Option<i64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u8>,
    pub exact_pts: bool,
}

/// Prepares one or more input files in `out_dir` matching `spec` from `src`.
///
/// Never silently falls back to original video when `RenditionKind::AudioOnly` is requested!
pub fn prepare_input(
    src: &Path,
    spec: &InputSpec,
    out_dir: &Path,
) -> Result<Vec<PreparedInputFile>> {
    std::fs::create_dir_all(out_dir).with_context(|| format!("creating {}", out_dir.display()))?;
    let info = discover(src).ok();
    let dur_s = info
        .as_ref()
        .map(|i| i.duration_s)
        .filter(|&d| d > 0.0)
        .unwrap_or(0.0);

    match spec.rendition {
        RenditionKind::AudioOnly => {
            let sr = spec.sample_rate.unwrap_or(16_000).clamp(8_000, 96_000);
            let ch = spec.channels.unwrap_or(1).clamp(1, 2);
            let ranges = selection_ranges(&spec.selection, dur_s);
            let mut files = Vec::new();
            for (idx, (start_s, end_s)) in ranges.into_iter().enumerate() {
                let out = out_dir.join(format!("input-{idx}.wav"));
                extract_audio_wav(src, &out, sr, ch, start_s, end_s)?;
                #[allow(clippy::cast_possible_truncation)]
                let start_us = (start_s * 1_000_000.0).round() as i64;
                #[allow(clippy::cast_possible_truncation)]
                let end_us = end_s.map(|e| (e * 1_000_000.0).round() as i64);
                files.push(PreparedInputFile {
                    index: idx,
                    path: out,
                    mime: "audio/wav".into(),
                    stream: "audio".into(),
                    source_start_us: start_us,
                    source_end_us: end_us,
                    sample_rate: Some(sr),
                    channels: Some(ch),
                    exact_pts: true,
                });
            }
            Ok(files)
        }
        RenditionKind::SampledFrames => {
            use base64::Engine as _;
            use std::io::Write as _;

            let max_frames = match spec.selection {
                SelectionSpec::Sampled { max_frames, .. } => max_frames.clamp(1, 64),
                _ => 24,
            };
            let out = out_dir.join("input-0.frames.jsonl");
            let mut frames: Vec<(i64, u32, u32, Vec<u8>)> = Vec::new();
            let streamed = crate::derive::stream_scrub_frames(src, 320, max_frames, |f| {
                #[allow(clippy::cast_possible_truncation)]
                let t_us = (f.time_s.max(0.0) * 1_000_000.0).round() as i64;
                frames.push((t_us, f.width, f.height, f.jpeg));
            });
            if streamed.is_err() || frames.is_empty() {
                // Fallback for still images or single-frame clips.
                let jpeg = crate::live::poster_jpeg(src, None, 320)?;
                frames.push((0, 320, 0, jpeg));
            }
            frames.sort_by_key(|(t, _, _, _)| *t);
            let mut f = std::fs::File::create(&out)
                .with_context(|| format!("creating {}", out.display()))?;
            for (t_us, width, height, jpeg) in &frames {
                let line = serde_json::json!({
                    "t_us": t_us,
                    "width": width,
                    "height": height,
                    "jpeg_b64": base64::engine::general_purpose::STANDARD.encode(jpeg),
                });
                serde_json::to_writer(&mut f, &line)?;
                f.write_all(b"\n")?;
            }
            f.sync_all()?;
            #[allow(clippy::cast_possible_truncation)]
            let end_us = (dur_s > 0.0).then_some((dur_s * 1_000_000.0).round() as i64);
            Ok(vec![PreparedInputFile {
                index: 0,
                path: out,
                mime: "application/x-ndjson".into(),
                stream: "video".into(),
                source_start_us: 0,
                source_end_us: end_us,
                sample_rate: None,
                channels: None,
                exact_pts: true,
            }])
        }
        RenditionKind::Original | RenditionKind::ProxyPreferred => {
            bail!(
                "rendition {:?} should be served directly or via dedicated sampler",
                spec.rendition
            )
        }
    }
}

/// Computes non-overlapping `[start_s, end_s)` slices for [`SelectionSpec`], merging overlapping
/// head and tail windows on short clips so nothing is processed twice.
#[must_use]
pub fn selection_ranges(spec: &SelectionSpec, duration_s: f64) -> Vec<(f64, Option<f64>)> {
    match spec {
        SelectionSpec::Full | SelectionSpec::Sampled { .. } => {
            let end = (duration_s > 0.0).then_some(duration_s);
            vec![(0.0, end)]
        }
        SelectionSpec::HeadTail { head_s, tail_s } => {
            let head = f64::from(*head_s);
            let tail = f64::from(*tail_s);
            if duration_s <= 0.0 || head + tail >= duration_s {
                let end = (duration_s > 0.0).then_some(duration_s);
                return vec![(0.0, end)];
            }
            let mut out = Vec::new();
            if head > 0.0 {
                out.push((0.0, Some(head.min(duration_s))));
            }
            if tail > 0.0 {
                let tail_start = (duration_s - tail).max(0.0);
                out.push((tail_start, Some(duration_s)));
            }
            if out.is_empty() {
                out.push((0.0, Some(duration_s)));
            }
            out
        }
    }
}

/// Extracts PCM S16LE WAV at `(sample_rate, channels)` using GStreamer.
/// Fails cleanly when the source has no audio track (never falls back to video).
fn extract_audio_wav(
    src: &Path,
    out: &Path,
    sample_rate: u32,
    channels: u8,
    start_s: f64,
    end_s: Option<f64>,
) -> Result<()> {
    let desc = format!(
        "filesrc name=src ! decodebin name=dec \
         audioconvert name=aconv ! audioresample ! \
         audio/x-raw,format=S16LE,rate={sample_rate},channels={channels} ! \
         wavenc ! filesink name=sink"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a GStreamer pipeline"))?;
    pipeline
        .by_name("src")
        .ok_or_else(|| anyhow!("missing src"))?
        .set_property("location", src);
    pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("missing sink"))?
        .set_property("location", out);

    let decodebin = pipeline
        .by_name("dec")
        .ok_or_else(|| anyhow!("missing decodebin"))?;
    let aconv = pipeline
        .by_name("aconv")
        .ok_or_else(|| anyhow!("missing audioconvert"))?;

    let linked_audio = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let linked_flag = std::sync::Arc::clone(&linked_audio);
    decodebin.connect_pad_added(move |_, src_pad| {
        let Some(caps) = src_pad.current_caps() else {
            return;
        };
        let is_audio = caps
            .structure(0)
            .is_some_and(|s| s.name().starts_with("audio/"));
        if !is_audio {
            return;
        }
        if let Some(sink_pad) = aconv.static_pad("sink")
            && !sink_pad.is_linked()
            && src_pad.link(&sink_pad).is_ok()
        {
            linked_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });

    if start_s > 0.0 || end_s.is_some() {
        pipeline.set_state(gst::State::Paused)?;
        let _ = pipeline.state(gst::ClockTime::from_seconds(10));
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let seek_begin_ns = (start_s.max(0.0) * 1e9).round() as u64;
        let stop = end_s.map_or(gst::SeekType::None, |_| gst::SeekType::Set);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let stop_pos = end_s.map_or(gst::ClockTime::NONE, |e| {
            gst::ClockTime::from_nseconds((e.max(start_s) * 1e9).round() as u64).into()
        });
        let _ = pipeline.seek(
            1.0,
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            gst::SeekType::Set,
            gst::ClockTime::from_nseconds(seek_begin_ns),
            stop,
            stop_pos,
        );
    }

    let res = run_to_eos(&pipeline, Duration::from_secs(300));
    let _ = pipeline.set_state(gst::State::Null);
    res?;

    if !linked_audio.load(std::sync::atomic::Ordering::SeqCst) {
        let _ = std::fs::remove_file(out);
        bail!("source has no decodable audio stream");
    }
    let meta = std::fs::metadata(out).with_context(|| format!("stat {}", out.display()))?;
    if meta.len() <= 44 {
        let _ = std::fs::remove_file(out);
        bail!("extracted audio WAV is empty");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_tail_merges_overlapping_windows_on_short_clips() {
        let spec = SelectionSpec::HeadTail {
            head_s: 15,
            tail_s: 15,
        };
        assert_eq!(selection_ranges(&spec, 20.0), vec![(0.0, Some(20.0))]);
        assert_eq!(
            selection_ranges(&spec, 120.0),
            vec![(0.0, Some(15.0)), (105.0, Some(120.0))]
        );
    }
}
