//! Quick local system benchmark (~2–4 seconds) that measures this machine's hardware
//! acceleration, decode throughput, and random accurate-seek scrub latency on synthetic
//! clips, then proposes optimal resolution-independent proxy settings ([`ProxyTarget`] +
//! [`ProxySpec`]).

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serde::{Deserialize, Serialize};

use crate::hw::{detect_h264, detect_h264_decoder};
use crate::proxy::{ProxyCodec, ProxyColor, ProxyGop, ProxyScale, ProxySpec, ProxyTarget, Recipe};

/// Host hardware facts gathered alongside benchmark measurements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemInfo {
    pub cpu_cores: u32,
    pub cpu_model: String,
    pub ram_gib: u32,
    pub h264_decoder: String,
    pub h264_encoder: String,
    pub hw_decode: bool,
    pub hw_encode: bool,
}

/// Measured encode / decode / scrub metrics for one synthetic candidate tier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TierMeasurement {
    pub label: String,
    pub codec: ProxyCodec,
    pub width: u32,
    pub height: u32,
    pub encode_x_realtime: f64,
    pub decode_fps: f64,
    pub decode_x_realtime: f64,
    pub scrub_median_ms: f64,
    pub bytes_per_sec: u64,
}

/// Full local benchmark result and optimal proxy recommendation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemBenchmark {
    pub elapsed_ms: u64,
    pub system: SystemInfo,
    pub measurements: Vec<TierMeasurement>,
    pub recommended_target: ProxyTarget,
    pub recommended_spec: ProxySpec,
    /// Example resolved recipe for a 4K clip under the recommended policy.
    pub example_4k_recipe: String,
    /// Example resolved recipe for a 1080p clip under the recommended policy.
    pub example_1080p_recipe: String,
    pub rationale: String,
}

/// Probes local CPU, RAM, and GStreamer hardware decoder/encoder without running media pipelines.
#[must_use]
pub fn probe_system_info() -> SystemInfo {
    let cpu_cores =
        std::thread::available_parallelism().map_or(4, |n| u32::try_from(n.get()).unwrap_or(4));
    let cpu_model = read_cpu_model().unwrap_or_else(|| format!("{cpu_cores}-thread CPU"));
    let ram_gib = read_ram_gib().unwrap_or(8);
    let dec = detect_h264_decoder();
    let enc = detect_h264();
    SystemInfo {
        cpu_cores,
        cpu_model,
        ram_gib,
        h264_decoder: dec.label().to_owned(),
        h264_encoder: enc.label().to_owned(),
        hw_decode: dec.is_hardware(),
        hw_encode: enc.is_hardware(),
    }
}

fn read_cpu_model() -> Option<String> {
    if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once(':')
                && k.trim() == "model name"
            {
                let m = v.trim();
                if !m.is_empty() {
                    return Some(m.to_owned());
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
        && out.status.success()
    {
        let m = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !m.is_empty() {
            return Some(m);
        }
    }
    None
}

fn read_ram_gib() -> Option<u32> {
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                // Round to nearest GiB.
                let gib = (kb + 524_288) / 1_048_576;
                return u32::try_from(gib.max(1)).ok();
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        && out.status.success()
        && let Ok(bytes) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>()
    {
        let gib = (bytes + (1 << 29)) >> 30;
        return u32::try_from(gib.max(1)).ok();
    }
    None
}

/// Runs a quick (~2–4 s) synthetic media benchmark and returns optimal proxy settings.
pub fn run() -> Result<SystemBenchmark> {
    // 1.0 s @ 30 fps = 30 frames: fast enough to finish in a couple of seconds while still
    // exercising real encode, full-stream decode, and 8 random accurate seeks.
    const FRAMES: u32 = 30;
    const FPS: f64 = 30.0;

    crate::init()?;
    let started = Instant::now();
    let system = probe_system_info();
    let dir = tempfile::tempdir()?;

    let mut measurements = Vec::new();

    if let Some(r) = Recipe::find("h264-intra-quarter")
        && let Ok(m) = bench_tier(
            dir.path(),
            "H.264 All-Intra 540p",
            ProxyCodec::H264,
            &r,
            960,
            540,
            FRAMES,
            FPS,
        )
    {
        measurements.push(m);
    }

    if let Some(r) = Recipe::find("h264-intra-half")
        && let Ok(m) = bench_tier(
            dir.path(),
            "H.264 All-Intra 1080p",
            ProxyCodec::H264,
            &r,
            1920,
            1080,
            FRAMES,
            FPS,
        )
    {
        measurements.push(m);
    }

    if let Some(r) = Recipe::find("prores-proxy-quarter")
        && let Ok(m) = bench_tier(
            dir.path(),
            "ProRes Proxy 540p",
            ProxyCodec::ProRes,
            &r,
            960,
            540,
            FRAMES,
            FPS,
        )
    {
        measurements.push(m);
    }

    let (recommended_target, recommended_spec, rationale) =
        choose_recommendation(&system, &measurements);

    let example_4k_recipe = recommended_target
        .resolve_recipe(recommended_spec, 3840, 2160)
        .name
        .to_owned();
    let example_1080p_recipe = recommended_target
        .resolve_recipe(recommended_spec, 1920, 1080)
        .name
        .to_owned();

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(SystemBenchmark {
        elapsed_ms,
        system,
        measurements,
        recommended_target,
        recommended_spec,
        example_4k_recipe,
        example_1080p_recipe,
        rationale,
    })
}

#[allow(clippy::too_many_arguments)]
fn bench_tier(
    dir: &Path,
    label: &str,
    codec: ProxyCodec,
    recipe: &Recipe,
    width: u32,
    height: u32,
    frames: u32,
    fps: f64,
) -> Result<TierMeasurement> {
    let ext = recipe.container().1;
    let out = dir.join(format!("{}_{}x{}.{ext}", recipe.name, width, height));
    let dur_s = f64::from(frames) / fps;
    let enc = recipe.encoder(width, height, fps);
    let desc = format!(
        "videotestsrc num-buffers={frames} pattern=smpte ! \
         video/x-raw,width={width},height={height},framerate=30/1,format={fmt} ! \
         {enc} ! queue ! {mux} ! filesink name=sink",
        fmt = recipe.format(),
        mux = recipe.container().0,
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("no sink"))?
        .set_property("location", &out);
    let t_enc = Instant::now();
    crate::run_to_eos(&pipeline, Duration::from_secs(30))?;
    let enc_s = t_enc.elapsed().as_secs_f64().max(1e-4);
    let bytes = std::fs::metadata(&out)?.len();

    // Decode throughput (full speed, unsynced).
    let (decode_fps, decode_x_realtime) = bench_decode(&out, fps)?;
    // Scrub latency (8 pseudo-random accurate seeks on a paused pipeline).
    let scrub_median_ms = bench_seeks(&out, dur_s, 8).unwrap_or(0.0);

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let bytes_per_sec = (bytes as f64 / dur_s).round() as u64;

    Ok(TierMeasurement {
        label: label.to_owned(),
        codec,
        width,
        height,
        encode_x_realtime: dur_s / enc_s,
        decode_fps,
        decode_x_realtime,
        scrub_median_ms,
        bytes_per_sec,
    })
}

fn bench_decode(path: &Path, src_fps: f64) -> Result<(f64, f64)> {
    let (sink, rec) = crate::recording_sink(false);
    let p = gst::ElementFactory::make("playbin")
        .property("uri", crate::uri(path)?)
        .build()?;
    p.set_property_from_str("flags", "video");
    p.set_property("video-sink", &sink);
    let pipeline = p
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("playbin is not a pipeline"))?;
    let t0 = Instant::now();
    crate::run_to_eos(&pipeline, Duration::from_secs(20))?;
    let secs = t0.elapsed().as_secs_f64().max(1e-4);
    let frames = rec
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len();
    #[allow(clippy::cast_precision_loss)]
    let fps = frames as f64 / secs;
    Ok((fps, if src_fps > 0.0 { fps / src_fps } else { 0.0 }))
}

fn bench_seeks(path: &Path, dur_s: f64, n: usize) -> Result<f64> {
    let sink = gst_app::AppSink::builder().sync(true).build();
    let p = gst::ElementFactory::make("playbin")
        .property("uri", crate::uri(path)?)
        .build()?;
    p.set_property_from_str("flags", "video");
    p.set_property("video-sink", &sink);
    let pipeline = p
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("playbin is not a pipeline"))?;
    let bus = pipeline.bus().ok_or_else(|| anyhow!("no bus"))?;
    pipeline.set_state(gst::State::Paused)?;
    let wait = |what: &str| -> Result<()> {
        let m = bus.timed_pop_filtered(
            crate::ct(Duration::from_secs(10)),
            &[gst::MessageType::AsyncDone, gst::MessageType::Error],
        );
        match m.as_ref().map(|m| m.view()) {
            Some(gst::MessageView::AsyncDone(_)) => Ok(()),
            Some(gst::MessageView::Error(e)) => bail!("{what}: {}", e.error()),
            _ => bail!("{what}: timed out"),
        }
    };
    wait("preroll")?;

    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut times = Vec::with_capacity(n);
    let max_t = (dur_s - 0.04).max(0.05);
    for _ in 0..n {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        #[allow(clippy::cast_precision_loss)]
        let target = (state % 10_000) as f64 / 10_000.0 * max_t;
        let t0 = Instant::now();
        pipeline.seek_simple(
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            crate::ct(Duration::from_secs_f64(target)),
        )?;
        wait("seek")?;
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let _ = pipeline.set_state(gst::State::Null);
    if times.is_empty() {
        bail!("no seeks");
    }
    times.sort_by(f64::total_cmp);
    Ok(times[times.len() / 2])
}

/// Pure decision function (easily unit-tested) that turns system hardware + measurements into
/// an optimal [`ProxyTarget`], [`ProxySpec`], and human-readable rationale.
#[must_use]
pub fn choose_recommendation(
    sys: &SystemInfo,
    measurements: &[TierMeasurement],
) -> (ProxyTarget, ProxySpec, String) {
    let h264_540 = measurements
        .iter()
        .find(|m| m.codec == ProxyCodec::H264 && m.height <= 600);
    let h264_1080 = measurements
        .iter()
        .find(|m| m.codec == ProxyCodec::H264 && m.height >= 900);
    let prores_540 = measurements.iter().find(|m| m.codec == ProxyCodec::ProRes);

    // Workstation tier: >= 24 GiB RAM, >= 12 threads, and effortless 1080p decode (>= 6x RT, <= 25ms scrub).
    let workstation_1080 = sys.ram_gib >= 24
        && sys.cpu_cores >= 12
        && h264_1080.is_some_and(|m| m.decode_x_realtime >= 6.0 && m.scrub_median_ms <= 25.0);

    // Balanced 720p tier: >= 16 GiB RAM with strong 1080p headroom (>= 3.5x RT and <= 30ms scrub).
    let balanced_720 = sys.ram_gib >= 16
        && sys.cpu_cores >= 10
        && h264_1080.is_some_and(|m| m.decode_x_realtime >= 3.5 && m.scrub_median_ms <= 30.0);

    // Default laptop tier (e.g. ThinkPad X1 Carbon Gen 6: 8 threads, 16 GiB RAM, UHD 620 VA-API):
    // Auto ~540p H.264 All-Intra 8-bit 4:2:0 MOV gives 960x540 for both 4K (1/4) and 1080p (1/2)
    // with hardware decode and instant keyframe scrubbing.
    if workstation_1080 {
        // ProRes Proxy is nice on high-RAM desktops if ProRes decode is also >= 6x RT; otherwise
        // stick with H.264 All-Intra when HW decode is available.
        let use_prores = !sys.hw_decode
            && prores_540.is_some_and(|m| m.decode_x_realtime >= 6.0 && m.scrub_median_ms <= 20.0);
        let (codec, color) = if use_prores {
            (ProxyCodec::ProRes, ProxyColor::Bit10_422)
        } else {
            (ProxyCodec::H264, ProxyColor::Bit8_420)
        };
        let spec = ProxySpec {
            scale: ProxyScale::Half,
            codec,
            gop: ProxyGop::AllIntra,
            color,
        };
        let m = h264_1080.map_or(String::new(), |m| {
            format!(
                "1080p decode {:.0} fps ({:.1}× RT, {:.0} ms scrub)",
                m.decode_fps, m.decode_x_realtime, m.scrub_median_ms
            )
        });
        let rationale = format!(
            "{} threads · {} GiB RAM · {} — {m}. Recommending Auto ~1080p {} All-Intra.",
            sys.cpu_cores,
            sys.ram_gib,
            sys.h264_decoder,
            codec.short_label()
        );
        return (ProxyTarget::Auto1080p, spec, rationale);
    }

    if balanced_720 {
        let spec = ProxySpec {
            scale: ProxyScale::Half,
            codec: ProxyCodec::H264,
            gop: ProxyGop::AllIntra,
            color: ProxyColor::Bit8_420,
        };
        let m = h264_1080.map_or(String::new(), |m| {
            format!(
                "1080p decode {:.0} fps ({:.1}× RT, {:.0} ms scrub)",
                m.decode_fps, m.decode_x_realtime, m.scrub_median_ms
            )
        });
        let rationale = format!(
            "{} threads · {} GiB RAM · {} — {m}. Recommending Auto ~720p H.264 All-Intra.",
            sys.cpu_cores, sys.ram_gib, sys.h264_decoder
        );
        return (ProxyTarget::Auto720p, spec, rationale);
    }

    let spec = ProxySpec {
        scale: ProxyScale::Quarter,
        codec: ProxyCodec::H264,
        gop: ProxyGop::AllIntra,
        color: ProxyColor::Bit8_420,
    };
    let stats = match (h264_540, h264_1080) {
        (Some(m540), Some(m1080)) => format!(
            "540p {:.0} fps ({:.1}× RT, {:.0} ms scrub) vs 1080p {:.0} fps ({:.1}× RT)",
            m540.decode_fps,
            m540.decode_x_realtime,
            m540.scrub_median_ms,
            m1080.decode_fps,
            m1080.decode_x_realtime
        ),
        (Some(m540), None) => format!(
            "540p {:.0} fps ({:.1}× RT, {:.0} ms scrub)",
            m540.decode_fps, m540.decode_x_realtime, m540.scrub_median_ms
        ),
        _ => "fallback laptop profile".to_owned(),
    };
    let rationale = format!(
        "{} threads · {} GiB RAM · {} — {stats}. Recommending Auto ~540p H.264 All-Intra (960×540 for 4K & 1080p).",
        sys.cpu_cores, sys.ram_gib, sys.h264_decoder
    );
    (ProxyTarget::Auto540p, spec, rationale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommends_auto_540p_h264_intra_for_thinkpad_x1_profile() {
        let sys = SystemInfo {
            cpu_cores: 8,
            cpu_model: "Intel(R) Core(TM) i7-8650U CPU @ 1.90GHz".into(),
            ram_gib: 16,
            h264_decoder: "vaapi (vah264dec)".into(),
            h264_encoder: "vaapi (vah264enc)".into(),
            hw_decode: true,
            hw_encode: true,
        };
        let meas = vec![
            TierMeasurement {
                label: "H.264 All-Intra 540p".into(),
                codec: ProxyCodec::H264,
                width: 960,
                height: 540,
                encode_x_realtime: 3.5,
                decode_fps: 180.0,
                decode_x_realtime: 6.0,
                scrub_median_ms: 11.0,
                bytes_per_sec: 3_500_000,
            },
            TierMeasurement {
                label: "H.264 All-Intra 1080p".into(),
                codec: ProxyCodec::H264,
                width: 1920,
                height: 1080,
                encode_x_realtime: 1.4,
                decode_fps: 75.0,
                decode_x_realtime: 2.5,
                scrub_median_ms: 28.0,
                bytes_per_sec: 12_000_000,
            },
        ];
        let (target, spec, why) = choose_recommendation(&sys, &meas);
        assert_eq!(target, ProxyTarget::Auto540p);
        assert_eq!(spec.codec, ProxyCodec::H264);
        assert_eq!(spec.gop, ProxyGop::AllIntra);
        assert_eq!(spec.color, ProxyColor::Bit8_420);
        assert_eq!(
            target.resolve_recipe(spec, 3840, 2160).name,
            "h264-intra-quarter"
        );
        assert_eq!(
            target.resolve_recipe(spec, 1920, 1080).name,
            "h264-intra-half"
        );
        assert!(why.contains("Auto ~540p"));
    }

    #[test]
    fn recommends_auto_1080p_for_high_spec_workstation() {
        let sys = SystemInfo {
            cpu_cores: 16,
            cpu_model: "AMD Ryzen 9".into(),
            ram_gib: 32,
            h264_decoder: "nvdec (nvh264dec)".into(),
            h264_encoder: "nvenc (nvh264enc)".into(),
            hw_decode: true,
            hw_encode: true,
        };
        let meas = vec![TierMeasurement {
            label: "H.264 All-Intra 1080p".into(),
            codec: ProxyCodec::H264,
            width: 1920,
            height: 1080,
            encode_x_realtime: 8.0,
            decode_fps: 320.0,
            decode_x_realtime: 10.6,
            scrub_median_ms: 8.0,
            bytes_per_sec: 12_000_000,
        }];
        let (target, spec, _) = choose_recommendation(&sys, &meas);
        assert_eq!(target, ProxyTarget::Auto1080p);
        assert_eq!(spec.codec, ProxyCodec::H264);
        assert_eq!(spec.gop, ProxyGop::AllIntra);
    }

    #[test]
    fn live_system_benchmark_executes_quickly() {
        let report = run().expect("sysbench run");
        assert_ne!(report.measurements.len(), 0);
        assert_ne!(report.example_4k_recipe, "");
        assert_ne!(report.example_1080p_recipe, "");
        assert_ne!(report.rationale, "");
    }
}
