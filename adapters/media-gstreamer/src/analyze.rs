//! Video clip quality & shot/scene-cut analyzer (`docs/content-analysis.md`).
//!
//! Samples low-resolution grayscale frames (`160px` wide) via GStreamer (automatically using
//! NVDEC on `g0` and VA-API decode on `s0` when available), computes per-window focus
//! sharpness, exposure balance, camera stability, and scene cuts, and emits a versioned
//! [`ClipAnalysis`] document plus stage-2 [`Proposal`]s.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tapelib_core::analysis::{
    ApplyPolicy, CLIP_QUALITY_ANALYZER, CLIP_QUALITY_VERSION, ClipAnalysis, Proposal, QualityBand,
    SegmentObservation, TimeWindow,
};

use crate::{ct, discover};

const SAMPLE_WIDTH: u32 = 160;
const MAX_SAMPLES: usize = 180;
const MAX_SEGMENTS: usize = 48;

/// Raw per-sample measurements extracted from one grayscale frame.
#[derive(Debug, Clone, Copy)]
pub struct FrameSample {
    pub time_s: f64,
    pub sharpness: f32,
    pub exposure: f32,
    pub dark_frac: f32,
    pub bright_frac: f32,
    pub mean_luma: f32,
    /// Mean absolute pixel difference vs. the previous frame (`0.0..=255.0`).
    pub motion_mad: f32,
}

/// Runs clip-quality analysis on `src`, writes the full [`ClipAnalysis`] JSON to `out_json`,
/// and returns it.
pub fn analyze_clip(src: &Path, out_json: &Path) -> Result<ClipAnalysis> {
    let info = discover(src)?;
    let dur = info.duration_s.max(0.1);
    let tw = SAMPLE_WIDTH.min(info.width.max(16)) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let th = ((f64::from(tw) * f64::from(info.height) / f64::from(info.width.max(1))).round()
        as u32)
        .max(16)
        & !1;

    let samples = if dur <= 180.0 {
        sample_sequential(src, tw, th, dur)?
    } else {
        sample_keyframe_seeks(src, tw, th, dur)?
    };

    let analysis = build_clip_analysis(dur, &samples);
    let json = serde_json::to_vec(&analysis)?;
    std::fs::write(out_json, json)?;
    Ok(analysis)
}

fn sample_sequential(src: &Path, tw: u32, th: u32, dur: f64) -> Result<Vec<FrameSample>> {
    // 2 fps for clips <= 60s, 1 fps for 60..180s.
    let (fps_n, fps_d) = if dur <= 60.0 { (2, 1) } else { (1, 1) };
    let desc = format!(
        "filesrc name=src ! decodebin ! videoconvert ! videoscale ! videorate ! \
         video/x-raw,format=GRAY8,width={tw},height={th},pixel-aspect-ratio=1/1,framerate={fps_n}/{fps_d} ! \
         appsink name=sink sync=false max-buffers=4"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    pipeline
        .by_name("src")
        .ok_or_else(|| anyhow!("src"))?
        .set_property("location", src);
    let sink = pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("sink"))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("not an appsink"))?;

    pipeline.set_state(gst::State::Playing)?;
    let w = tw as usize;
    let h = th as usize;
    let mut prev: Option<Vec<u8>> = None;
    let mut samples = Vec::new();
    let step_s = f64::from(fps_d) / f64::from(fps_n);

    while samples.len() < MAX_SAMPLES {
        let Some(sample) = sink.try_pull_sample(ct(Duration::from_secs(15))) else {
            break;
        };
        let Some(buf) = sample.buffer() else {
            continue;
        };
        let Ok(map) = buf.map_readable() else {
            continue;
        };
        let gray = tight_gray(&map, w, h);
        #[allow(clippy::cast_precision_loss)]
        let time_s = buf
            .pts()
            .map_or(samples.len() as f64 * step_s, |t| t.nseconds() as f64 / 1e9);
        let measured = measure_gray_frame(&gray, w, h, prev.as_deref(), time_s);
        samples.push(measured);
        prev = Some(gray);
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(samples)
}

fn sample_keyframe_seeks(src: &Path, tw: u32, th: u32, dur: f64) -> Result<Vec<FrameSample>> {
    let desc = format!(
        "filesrc name=src ! decodebin ! videoconvert ! videoscale ! \
         video/x-raw,format=GRAY8,width={tw},height={th},pixel-aspect-ratio=1/1 ! \
         appsink name=sink sync=false max-buffers=1"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    crate::install_keyframe_gate(pipeline.upcast_ref::<gst::Bin>());
    pipeline
        .by_name("src")
        .ok_or_else(|| anyhow!("src"))?
        .set_property("location", src);
    let sink = pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("sink"))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("not an appsink"))?;

    pipeline.set_state(gst::State::Paused)?;
    let (r, _, _) = pipeline.state(ct(Duration::from_secs(60)));
    r.map_err(|e| anyhow!("preroll: {e}"))?;

    let w = tw as usize;
    let h = th as usize;
    let count = MAX_SAMPLES;
    #[allow(clippy::cast_precision_loss)]
    let step_s = dur / (count as f64);
    let mut prev: Option<Vec<u8>> = None;
    let mut samples = Vec::with_capacity(count);

    for i in 0..count {
        #[allow(clippy::cast_precision_loss)]
        let t = (i as f64 * step_s).min((dur - 0.05).max(0.0));
        if i > 0
            && pipeline
                .seek_simple(
                    gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE,
                    ct(Duration::from_secs_f64(t)),
                )
                .is_err()
        {
            break;
        }
        let Some(sample) = sink.try_pull_preroll(ct(Duration::from_secs(20))) else {
            break;
        };
        let Some(buf) = sample.buffer() else {
            continue;
        };
        let Ok(map) = buf.map_readable() else {
            continue;
        };
        let gray = tight_gray(&map, w, h);
        samples.push(measure_gray_frame(&gray, w, h, prev.as_deref(), t));
        prev = Some(gray);
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(samples)
}

fn tight_gray(raw: &[u8], w: usize, h: usize) -> Vec<u8> {
    if h == 0 || w == 0 {
        return Vec::new();
    }
    let stride = (raw.len() / h).max(w);
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        let start = y * stride;
        let end = (start + w).min(raw.len());
        out.extend_from_slice(&raw[start..end]);
        if end - start < w {
            out.resize(out.len() + (w - (end - start)), 0);
        }
    }
    out
}

/// Computes sharpness (Laplacian focus energy), exposure balance, and motion MAD for one
/// grayscale frame.
#[must_use]
pub fn measure_gray_frame(
    gray: &[u8],
    w: usize,
    h: usize,
    prev: Option<&[u8]>,
    time_s: f64,
) -> FrameSample {
    let n = (w * h).max(1);
    let mut sum = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    let mut dark = 0usize;
    let mut bright = 0usize;
    for &p in gray.iter().take(n) {
        let v = f64::from(p);
        sum += v;
        sum_sq += v * v;
        if p < 16 {
            dark += 1;
        } else if p > 242 {
            bright += 1;
        }
    }
    #[allow(clippy::cast_precision_loss)]
    let nf = n as f64;
    let mean = sum / nf;
    let variance = (sum_sq / nf - mean * mean).max(0.0);
    let std_dev = variance.sqrt();
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let dark_frac = (dark as f64 / nf) as f32;
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let bright_frac = (bright as f64 / nf) as f32;

    // 4-neighbor discrete Laplacian energy on interior pixels.
    let mut lap_sq = 0.0_f64;
    let mut lap_n = 0usize;
    if w >= 3 && h >= 3 {
        for y in 1..(h - 1) {
            let row = y * w;
            for x in 1..(w - 1) {
                let c = i32::from(gray[row + x]);
                let lap = 4 * c
                    - i32::from(gray[row + x - 1])
                    - i32::from(gray[row + x + 1])
                    - i32::from(gray[row - w + x])
                    - i32::from(gray[row + w + x]);
                lap_sq += f64::from(lap * lap);
                lap_n += 1;
            }
        }
    }
    #[allow(clippy::cast_precision_loss)]
    let lap_energy = if lap_n > 0 {
        lap_sq / lap_n as f64
    } else {
        0.0
    };
    // Saturating curve: blurry/flat ~0..40 -> <0.25, normal focus ~180..600 -> 0.55..0.82, crisp >1200 -> >0.9.
    #[allow(clippy::cast_possible_truncation)]
    let sharpness = (lap_energy / (lap_energy + 180.0)).clamp(0.0, 1.0) as f32;

    // Exposure balance: ideal mean luma ~60..195, moderate contrast, minimal clipping.
    let luma_score = if mean < 20.0 {
        (mean / 20.0) * 0.25
    } else if mean < 55.0 {
        0.25 + ((mean - 20.0) / 35.0) * 0.65
    } else if mean <= 195.0 {
        1.0
    } else if mean < 235.0 {
        1.0 - ((mean - 195.0) / 40.0) * 0.65
    } else {
        ((255.0 - mean) / 20.0).max(0.0) * 0.35
    };
    let contrast_score = (std_dev / 42.0).clamp(0.15, 1.0);
    let clip_penalty = f64::from((dark_frac - 0.35).max(0.0) * 1.1)
        + f64::from((bright_frac - 0.30).max(0.0) * 1.1);
    #[allow(clippy::cast_possible_truncation)]
    let exposure =
        (luma_score * (0.65 + 0.35 * contrast_score) - clip_penalty).clamp(0.0, 1.0) as f32;

    let motion_mad = if let Some(prev_gray) = prev
        && prev_gray.len() == gray.len()
    {
        let diff: u64 = gray
            .iter()
            .zip(prev_gray.iter())
            .map(|(&a, &b)| u64::from(a.abs_diff(b)))
            .sum();
        #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
        {
            (diff as f64 / nf) as f32
        }
    } else {
        0.0
    };

    #[allow(clippy::cast_possible_truncation)]
    FrameSample {
        time_s,
        sharpness,
        exposure,
        dark_frac,
        bright_frac,
        mean_luma: mean as f32,
        motion_mad,
    }
}

/// Aggregates sampled frames into a [`ClipAnalysis`] with time segments, scene cuts,
/// `best_window`, summary string, and stage-2 proposals.
#[must_use]
pub fn build_clip_analysis(duration_s: f64, samples: &[FrameSample]) -> ClipAnalysis {
    if samples.is_empty() {
        return ClipAnalysis {
            analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
            version: CLIP_QUALITY_VERSION,
            duration_s,
            overall_score: 0.0,
            rating: QualityBand::Poor,
            summary: "No video frames decoded".to_owned(),
            best_window: None,
            flags: vec!["unreadable".to_owned()],
            scene_cuts: Vec::new(),
            mean_sharpness: 0.0,
            mean_exposure: 0.0,
            mean_stability: 0.0,
            segments: Vec::new(),
            proposals: Vec::new(),
        };
    }

    // Estimate baseline motion to distinguish scene cuts from steady movement.
    let mut motions: Vec<f32> = samples.iter().skip(1).map(|s| s.motion_mad).collect();
    motions.sort_by(f32::total_cmp);
    let median_motion = motions.get(motions.len() / 2).copied().unwrap_or(0.0);

    // Group samples into at most MAX_SEGMENTS even timeline windows.
    let seg_count = samples.len().clamp(1, MAX_SEGMENTS);
    let mut segments = Vec::with_capacity(seg_count);
    let mut scene_cuts = Vec::new();

    for i in 0..seg_count {
        let lo = i * samples.len() / seg_count;
        let hi = ((i + 1) * samples.len() / seg_count).max(lo + 1);
        let slice = &samples[lo..hi];
        #[allow(clippy::cast_precision_loss)]
        let len_f = slice.len() as f32;

        #[allow(clippy::cast_precision_loss)]
        let start_s = (i as f64 / seg_count as f64) * duration_s;
        #[allow(clippy::cast_precision_loss)]
        let end_s = ((i + 1) as f64 / seg_count as f64) * duration_s;

        let sharpness = slice.iter().map(|s| s.sharpness).sum::<f32>() / len_f;
        let exposure = slice.iter().map(|s| s.exposure).sum::<f32>() / len_f;
        let mean_dark = slice.iter().map(|s| s.dark_frac).sum::<f32>() / len_f;
        let mean_bright = slice.iter().map(|s| s.bright_frac).sum::<f32>() / len_f;
        let mean_luma = slice.iter().map(|s| s.mean_luma).sum::<f32>() / len_f;

        // Detect strong scene cuts inside this window (excluding frame 0).
        let mut scene_cut = false;
        let mut non_cut_motion_sum = 0.0_f32;
        let mut non_cut_n = 0u32;
        for (offset, s) in slice.iter().enumerate() {
            let global_idx = lo + offset;
            let is_cut = global_idx > 0
                && s.motion_mad > 38.0
                && s.motion_mad > (median_motion * 2.4).max(38.0);
            if is_cut {
                if !scene_cut {
                    scene_cut = true;
                    scene_cuts.push((s.time_s * 10.0).round() / 10.0);
                }
            } else if global_idx > 0 {
                non_cut_motion_sum += s.motion_mad;
                non_cut_n += 1;
            }
        }
        #[allow(clippy::cast_precision_loss)]
        let avg_motion = if non_cut_n > 0 {
            non_cut_motion_sum / non_cut_n as f32
        } else {
            0.0
        };
        // Motion MAD < 6 = very steady (0.9+), 14 = handheld pan (0.65), > 28 = shaky (<0.35).
        let stability = (1.0 - (avg_motion / 38.0)).clamp(0.1, 1.0);

        let quality = (0.45 * sharpness + 0.30 * exposure + 0.25 * stability).clamp(0.0, 1.0);
        let rating = QualityBand::from_score(quality);

        let mut flags = Vec::new();
        if sharpness >= 0.65 {
            flags.push("sharp".to_owned());
        } else if sharpness < 0.35 {
            flags.push("blurry".to_owned());
        }
        if mean_luma < 36.0 || mean_dark > 0.55 {
            flags.push("dark".to_owned());
        } else if mean_luma > 218.0 || mean_bright > 0.45 {
            flags.push("overexposed".to_owned());
        }
        if stability >= 0.78 {
            flags.push("steady".to_owned());
        } else if stability < 0.48 {
            flags.push("shaky".to_owned());
        }
        if scene_cut {
            flags.push("scene-cut".to_owned());
        }

        segments.push(SegmentObservation {
            start_s,
            end_s,
            quality,
            rating,
            sharpness,
            exposure,
            stability,
            scene_cut,
            flags,
        });
    }

    #[allow(clippy::cast_precision_loss)]
    let n_seg = segments.len() as f32;
    let overall_score = (segments.iter().map(|s| s.quality).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let mean_sharpness =
        (segments.iter().map(|s| s.sharpness).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let mean_exposure = (segments.iter().map(|s| s.exposure).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let mean_stability =
        (segments.iter().map(|s| s.stability).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let rating = QualityBand::from_score(overall_score);

    let best_window = find_best_window(&segments);

    let mut flags = Vec::new();
    if mean_sharpness >= 0.62 {
        flags.push("sharp".to_owned());
    } else if mean_sharpness < 0.38 {
        flags.push("blurry".to_owned());
    }
    if mean_stability >= 0.76 {
        flags.push("steady".to_owned());
    } else if mean_stability < 0.50 {
        flags.push("shaky".to_owned());
    }
    let dark_segs = segments
        .iter()
        .filter(|s| s.flags.iter().any(|f| f == "dark"))
        .count();
    let over_segs = segments
        .iter()
        .filter(|s| s.flags.iter().any(|f| f == "overexposed"))
        .count();
    if dark_segs * 3 >= segments.len() {
        flags.push("dark".to_owned());
    }
    if over_segs * 3 >= segments.len() {
        flags.push("overexposed".to_owned());
    }
    if !scene_cuts.is_empty() {
        flags.push(format!("{} cut(s)", scene_cuts.len()));
    }

    let summary = build_summary(rating, overall_score, &flags, best_window);

    let mut proposals = Vec::new();
    if let Some(best) = best_window
        && best.score >= 0.60
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let best_pct = (best.score * 100.0).round() as u32;
        proposals.push(Proposal {
            kind: "best-take-window".to_owned(),
            scope: "clip".to_owned(),
            value: serde_json::json!({
                "start_s": (best.start_s * 10.0).round() / 10.0,
                "end_s": (best.end_s * 10.0).round() / 10.0,
                "score": best.score,
            }),
            confidence: best.score,
            reason: format!("Highest-quality contiguous span ({best_pct}%)"),
            analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
            version: CLIP_QUALITY_VERSION,
            policy: ApplyPolicy::Suggest,
        });
    }

    ClipAnalysis {
        analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
        version: CLIP_QUALITY_VERSION,
        duration_s,
        overall_score,
        rating,
        summary,
        best_window,
        flags,
        scene_cuts,
        mean_sharpness,
        mean_exposure,
        mean_stability,
        segments,
        proposals,
    }
}

/// Finds the highest-value contiguous span of `Good` segments (or the single best segment if
/// none reached `Good`), weighting both duration and quality.
fn find_best_window(segments: &[SegmentObservation]) -> Option<TimeWindow> {
    if segments.is_empty() {
        return None;
    }
    let mut best: Option<(f64, TimeWindow)> = None;
    let mut i = 0;
    while i < segments.len() {
        if segments[i].rating == QualityBand::Good {
            let start = i;
            while i < segments.len() && segments[i].rating == QualityBand::Good {
                i += 1;
            }
            let slice = &segments[start..i];
            #[allow(clippy::cast_precision_loss)]
            let avg = slice.iter().map(|s| s.quality).sum::<f32>() / slice.len() as f32;
            let dur = slice[slice.len() - 1].end_s - slice[0].start_s;
            let rank = dur * f64::from(avg);
            let win = TimeWindow {
                start_s: slice[0].start_s,
                end_s: slice[slice.len() - 1].end_s,
                score: avg,
            };
            if best.is_none_or(|(r, _)| rank > r) {
                best = Some((rank, win));
            }
        } else {
            i += 1;
        }
    }
    if let Some((_, win)) = best {
        return Some(win);
    }
    // Fallback: pick the single best-scoring segment so the editor still gets a pointer.
    segments
        .iter()
        .max_by(|a, b| a.quality.total_cmp(&b.quality))
        .map(|s| TimeWindow {
            start_s: s.start_s,
            end_s: s.end_s,
            score: s.quality,
        })
}

fn fmt_mmss(sec: f64) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let total = sec.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

fn build_summary(
    rating: QualityBand,
    score: f32,
    flags: &[String],
    best_window: Option<TimeWindow>,
) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pct = (score * 100.0).round() as u32;
    let traits: Vec<&str> = flags
        .iter()
        .filter(|f| !f.ends_with("cut(s)"))
        .take(2)
        .map(String::as_str)
        .collect();
    let head = if traits.is_empty() {
        format!("{} ({pct}%)", rating.label())
    } else {
        format!("{} ({pct}%) · {}", rating.label(), traits.join(", "))
    };
    if let Some(best) = best_window
        && best.score >= 0.55
    {
        format!(
            "{head} · best {}–{}",
            fmt_mmss(best.start_s),
            fmt_mmss(best.end_s)
        )
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkerboard(w: usize, h: usize, lo: u8, hi: u8) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                v.push(if (x + y) % 2 == 0 { lo } else { hi });
            }
        }
        v
    }

    #[test]
    fn sharp_steady_beats_dark_blurry_and_detects_best_window_and_cut() {
        let (w, h) = (32, 18);
        let dark_blur = vec![8u8; w * h];
        let crisp = checkerboard(w, h, 80, 170);

        let mut samples = Vec::new();
        let mut prev: Option<&[u8]> = None;
        for i in 0..10 {
            let frame = if (3..8).contains(&i) {
                &crisp
            } else {
                &dark_blur
            };
            let s = measure_gray_frame(frame, w, h, prev, f64::from(i));
            samples.push(s);
            prev = Some(frame);
        }

        let res = build_clip_analysis(10.0, &samples);
        assert_eq!(res.segments.len(), 10);
        // Dark/flat frames should be Poor; crisp steady middle frames should be Good.
        assert_eq!(res.segments[0].rating, QualityBand::Poor);
        assert_eq!(res.segments[5].rating, QualityBand::Good);
        assert!(res.segments[5].sharpness > 0.8);
        assert!(!res.scene_cuts.is_empty(), "expected cut at transition");
        let best = res.best_window.expect("expected best window");
        assert!(best.start_s >= 2.5 && best.end_s <= 8.5, "got {best:?}");
        assert!(best.score >= 0.65);
        assert_eq!(res.proposals.len(), 1);
    }
}
