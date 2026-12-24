//! Hardware video encoder detection and builder (NVENC on NVIDIA GPUs, VA-API on Intel/AMD
//! iGPUs, with automatic fallback to software `openh264enc`).
//!
//! Hardware *decoding* is handled automatically by `decodebin` when GStreamer's `nvcodec`
//! (`nvh264dec`, `nvh265dec`) or `va` (`vah264dec`, `vah265dec`, `vavp9dec`, `vaav1dec`) plugins
//! find a working GPU/VA-API driver in the environment.
//!
//! Set `TAPELIB_HWACCEL` to override auto-detection:
//! - `auto` (default): try NVENC, then VA-API, then software `openh264enc`.
//! - `nvenc` / `nvidia` / `cuda`: prefer NVIDIA NVENC, fall back to `openh264enc`.
//! - `va` / `vaapi` / `igpu` / `intel`: prefer VA-API (`vah264lpenc`, `vah264enc`), fall back to `openh264enc`.
//! - `none` / `cpu` / `software`: force software `openh264enc`.

use std::sync::OnceLock;

use anyhow::Result;
use gstreamer as gst;
use gstreamer::prelude::*;

/// Selected H.264 encoder backend for the current process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Backend {
    /// NVIDIA NVENC via `gst-plugins-bad`'s `nvcodec` plugin (`nvh264enc` / `nvautogpuh264enc`).
    Nvenc { factory: &'static str },
    /// VA-API via `gst-plugins-bad`'s `va` plugin (`vah264lpenc` on Intel Gen12+ VDENC, or `vah264enc`).
    Va { factory: &'static str },
    /// Apple Silicon / macOS VideoToolbox via `gst-plugins-bad`'s `applemedia` plugin (`vtenc_h264_hw` / `vtenc_h264`).
    VideoToolbox { factory: &'static str },
    /// Portable BSD software fallback (`openh264enc`).
    OpenH264,
}

impl H264Backend {
    /// GStreamer element factory name.
    #[must_use]
    pub const fn factory_name(self) -> &'static str {
        match self {
            Self::Nvenc { factory } | Self::Va { factory } | Self::VideoToolbox { factory } => {
                factory
            }
            Self::OpenH264 => "openh264enc",
        }
    }

    /// Preferred raw YUV pixel format for caps negotiation before this encoder.
    #[must_use]
    pub const fn raw_format(self) -> &'static str {
        match self {
            Self::Nvenc { .. } | Self::Va { .. } | Self::VideoToolbox { .. } => "NV12",
            Self::OpenH264 => "I420",
        }
    }

    /// True when encoding runs on a GPU / iGPU accelerator.
    #[must_use]
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::OpenH264)
    }

    /// Human-readable description for logs and diagnostics.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Nvenc {
                factory: "nvh264enc",
            } => "nvenc (nvh264enc)",
            Self::Nvenc { .. } => "nvenc (nvautogpuh264enc)",
            Self::Va {
                factory: "vah264lpenc",
            } => "vaapi (vah264lpenc)",
            Self::Va { .. } => "vaapi (vah264enc)",
            Self::VideoToolbox {
                factory: "vtenc_h264_hw",
            } => "videotoolbox (vtenc_h264_hw)",
            Self::VideoToolbox { .. } => "videotoolbox (vtenc_h264)",
            Self::OpenH264 => "cpu (openh264enc)",
        }
    }
}

static DETECTED_H264: OnceLock<H264Backend> = OnceLock::new();

/// Selected H.264 decoder backend available on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264DecoderBackend {
    Nvdec { factory: &'static str },
    Va { factory: &'static str },
    VideoToolbox { factory: &'static str },
    Software { factory: &'static str },
}

impl H264DecoderBackend {
    #[must_use]
    pub const fn factory_name(self) -> &'static str {
        match self {
            Self::Nvdec { factory }
            | Self::Va { factory }
            | Self::VideoToolbox { factory }
            | Self::Software { factory } => factory,
        }
    }

    #[must_use]
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::Software { .. })
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Nvdec {
                factory: "nvh264dec",
            } => "nvdec (nvh264dec)",
            Self::Nvdec { .. } => "nvdec (nvautogpuh264dec)",
            Self::Va {
                factory: "vah264dec",
            } => "vaapi (vah264dec)",
            Self::Va { .. } => "vaapi (vaapih264dec)",
            Self::VideoToolbox {
                factory: "vtdec_hw",
            } => "videotoolbox (vtdec_hw)",
            Self::VideoToolbox { .. } => "videotoolbox (vtdec)",
            Self::Software {
                factory: "avdec_h264",
            } => "cpu (avdec_h264)",
            Self::Software { .. } => "cpu (openh264dec)",
        }
    }
}

static DETECTED_H264_DEC: OnceLock<H264DecoderBackend> = OnceLock::new();

/// Probes the best working H.264 decoder once per process and caches the result.
#[must_use]
pub fn detect_h264_decoder() -> H264DecoderBackend {
    *DETECTED_H264_DEC.get_or_init(probe_h264_decoder_uncached)
}

/// Runs H.264 decoder detection without reading or updating the process-wide cache.
#[must_use]
pub fn probe_h264_decoder_uncached() -> H264DecoderBackend {
    let _ = gst::init();
    let mode = std::env::var("TAPELIB_HWACCEL")
        .unwrap_or_else(|_| "auto".to_owned())
        .trim()
        .to_ascii_lowercase();

    let probe_sw = || {
        for factory in ["avdec_h264", "openh264dec"] {
            if probe_factory(factory) {
                return H264DecoderBackend::Software { factory };
            }
        }
        H264DecoderBackend::Software {
            factory: "avdec_h264",
        }
    };
    let probe_nv = || {
        for factory in ["nvh264dec", "nvautogpuh264dec"] {
            if probe_factory(factory) {
                return Some(H264DecoderBackend::Nvdec { factory });
            }
        }
        None
    };
    let probe_va_dec = || {
        for factory in ["vah264dec", "vaapih264dec"] {
            if probe_factory(factory) {
                return Some(H264DecoderBackend::Va { factory });
            }
        }
        None
    };
    let probe_apple_dec = || {
        for factory in ["vtdec_hw", "vtdec"] {
            if probe_factory(factory) {
                return Some(H264DecoderBackend::VideoToolbox { factory });
            }
        }
        None
    };

    match mode.as_str() {
        "none" | "cpu" | "software" | "openh264" => probe_sw(),
        "nvenc" | "nvidia" | "cuda" => probe_nv().unwrap_or_else(probe_sw),
        "va" | "vaapi" | "igpu" | "intel" => probe_va_dec().unwrap_or_else(probe_sw),
        "vt" | "videotoolbox" | "apple" => probe_apple_dec().unwrap_or_else(probe_sw),
        _ => probe_nv()
            .or_else(probe_va_dec)
            .or_else(probe_apple_dec)
            .unwrap_or_else(probe_sw),
    }
}

/// Probes the best working H.264 encoder once per process and caches the result.
#[must_use]
pub fn detect_h264() -> H264Backend {
    *DETECTED_H264.get_or_init(probe_h264_uncached)
}

/// Runs H.264 encoder detection without reading or updating the process-wide cache.
#[must_use]
pub fn probe_h264_uncached() -> H264Backend {
    let _ = gst::init();
    let mode = std::env::var("TAPELIB_HWACCEL")
        .unwrap_or_else(|_| "auto".to_owned())
        .trim()
        .to_ascii_lowercase();

    match mode.as_str() {
        "none" | "cpu" | "software" | "openh264" => H264Backend::OpenH264,
        "nvenc" | "nvidia" | "cuda" => probe_nvenc().unwrap_or(H264Backend::OpenH264),
        "va" | "vaapi" | "igpu" | "intel" => probe_va().unwrap_or(H264Backend::OpenH264),
        "vt" | "videotoolbox" | "apple" => probe_vt().unwrap_or(H264Backend::OpenH264),
        _ => probe_nvenc()
            .or_else(probe_va)
            .or_else(probe_vt)
            .unwrap_or(H264Backend::OpenH264),
    }
}

fn probe_vt() -> Option<H264Backend> {
    for factory in ["vtenc_h264_hw", "vtenc_h264"] {
        if probe_factory(factory) {
            return Some(H264Backend::VideoToolbox { factory });
        }
    }
    None
}

fn probe_nvenc() -> Option<H264Backend> {
    for factory in ["nvh264enc", "nvautogpuh264enc"] {
        if probe_factory(factory) {
            return Some(H264Backend::Nvenc { factory });
        }
    }
    None
}

fn probe_va() -> Option<H264Backend> {
    // Prefer Intel's fixed-function low-power VDENC (`vah264lpenc`) when exposed (Gen12+ UHD 770
    // and SR-IOV VFs), falling back to general `vah264enc`.
    for factory in ["vah264lpenc", "vah264enc"] {
        if probe_factory(factory) {
            return Some(H264Backend::Va { factory });
        }
    }
    None
}

/// Instantiates `factory` and checks a `Null -> Ready -> Null` transition to confirm the GPU
/// device / driver is actually openable in this environment.
fn probe_factory(factory: &str) -> bool {
    let Ok(el) = gst::ElementFactory::make(factory).build() else {
        return false;
    };
    let ok = el.set_state(gst::State::Ready).is_ok();
    let _ = el.set_state(gst::State::Null);
    ok
}

/// Converts bits/sec into a sane kbit/sec value for NVENC / VA-API encoders.
#[must_use]
fn to_kbps(bitrate_bps: u64) -> u32 {
    #[allow(clippy::cast_possible_truncation)]
    let kbps = (bitrate_bps / 1000).clamp(150, 50_000) as u32;
    kbps
}

/// Builds a configured H.264 encoder element for programmatic pipelines (`live.rs`), returning
/// `(encoder_element, preferred_raw_format)`.
pub fn make_h264_encoder(
    bitrate_bps: u32,
    gop: u32,
    low_latency: bool,
) -> Result<(gst::Element, &'static str)> {
    let backend = detect_h264();
    let el = build_h264_element(backend, bitrate_bps, gop, low_latency)?;
    Ok((el, backend.raw_format()))
}

fn build_h264_element(
    backend: H264Backend,
    bitrate_bps: u32,
    gop: u32,
    low_latency: bool,
) -> Result<gst::Element> {
    match backend {
        H264Backend::Nvenc { factory } => {
            let el = gst::ElementFactory::make(factory).build()?;
            let kbps = to_kbps(u64::from(bitrate_bps));
            if el.find_property("bitrate").is_some() {
                el.set_property("bitrate", kbps);
            }
            if el.find_property("gop-size").is_some() {
                el.set_property("gop-size", i32::try_from(gop).unwrap_or(60));
            }
            if el.find_property("b-frames").is_some() {
                el.set_property("b-frames", 0u32);
            }
            if el.find_property("rc-mode").is_some() {
                el.set_property_from_str("rc-mode", if low_latency { "cbr" } else { "vbr" });
            }
            if low_latency && el.find_property("zerolatency").is_some() {
                el.set_property("zerolatency", true);
            }
            Ok(el)
        }
        H264Backend::Va { factory } => {
            let el = gst::ElementFactory::make(factory).build()?;
            let kbps = to_kbps(u64::from(bitrate_bps));
            if el.find_property("rate-control").is_some() {
                el.set_property_from_str("rate-control", "cbr");
            }
            if el.find_property("bitrate").is_some() {
                el.set_property("bitrate", kbps);
            }
            if el.find_property("key-int-max").is_some() {
                el.set_property("key-int-max", gop);
            }
            if el.find_property("b-frames").is_some() {
                el.set_property("b-frames", 0u32);
            }
            if el.find_property("target-usage").is_some() {
                el.set_property("target-usage", if low_latency { 6u32 } else { 4u32 });
            }
            Ok(el)
        }
        H264Backend::VideoToolbox { factory } => {
            let el = gst::ElementFactory::make(factory).build()?;
            let kbps = to_kbps(u64::from(bitrate_bps));
            if el.find_property("bitrate").is_some() {
                el.set_property("bitrate", kbps);
            }
            if el.find_property("max-keyframe-interval").is_some() {
                el.set_property("max-keyframe-interval", i32::try_from(gop).unwrap_or(60));
            }
            if el.find_property("allow-frame-reordering").is_some() {
                el.set_property("allow-frame-reordering", false);
            }
            if low_latency && el.find_property("realtime").is_some() {
                el.set_property("realtime", true);
            }
            Ok(el)
        }
        H264Backend::OpenH264 => {
            let threads = std::thread::available_parallelism()
                .map_or(2, |n| u32::try_from(n.get()).unwrap_or(2).clamp(1, 4));
            let el = gst::ElementFactory::make("openh264enc")
                .property_from_str("complexity", "low")
                .property_from_str("rate-control", "bitrate")
                .property("bitrate", bitrate_bps)
                .property("gop-size", gop)
                .property("multi-thread", threads)
                .build()?;
            Ok(el)
        }
    }
}

/// Returns `(encoder_pipeline_fragment, preferred_raw_format)` for `gst::parse::launch` pipelines
/// (`proxy.rs`, `derive.rs`, `render.rs`). The fragment ends with `h264parse`.
#[must_use]
pub fn h264_encoder_pipeline(bitrate_bps: u64, gop: u32) -> (String, &'static str) {
    let backend = detect_h264();
    (
        format_h264_pipeline(backend, bitrate_bps, gop),
        backend.raw_format(),
    )
}

#[must_use]
fn format_h264_pipeline(backend: H264Backend, bitrate_bps: u64, gop: u32) -> String {
    match backend {
        H264Backend::Nvenc { factory } => {
            let kbps = to_kbps(bitrate_bps);
            format!("{factory} bitrate={kbps} gop-size={gop} b-frames=0 rc-mode=cbr ! h264parse")
        }
        H264Backend::Va { factory } => {
            let kbps = to_kbps(bitrate_bps);
            format!(
                "{factory} rate-control=cbr bitrate={kbps} key-int-max={gop} b-frames=0 target-usage=4 ! h264parse"
            )
        }
        H264Backend::VideoToolbox { factory } => {
            let kbps = to_kbps(bitrate_bps);
            format!(
                "{factory} bitrate={kbps} max-keyframe-interval={gop} allow-frame-reordering=false ! h264parse"
            )
        }
        H264Backend::OpenH264 => {
            format!(
                "openh264enc gop-size={gop} rate-control=bitrate bitrate={bitrate_bps} complexity=low ! h264parse"
            )
        }
    }
}

/// Modular hardware & driver telemetry reported by worker nodes (`tapelib-worker`, `tapelib-render`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerHardwareProfile {
    /// Selected GStreamer H.264 encoder backend (e.g. `nvenc (nvh264enc)`).
    pub encoder: String,
    /// Graphics/acceleration driver summary (e.g. `NVIDIA NVENC / CUDA (560.35)`, `VA-API (Intel iHD)`).
    pub driver: String,
    /// Compute capacity summary (e.g. `16 CPU threads · 32 GiB RAM · NVIDIA RTX 3060`).
    pub compute: String,
}

impl WorkerHardwareProfile {
    /// Standard HTTP headers attached to worker mTLS requests.
    #[must_use]
    pub fn telemetry_headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("x-tapelib-hw", self.encoder.clone()),
            ("x-tapelib-worker-driver", self.driver.clone()),
            ("x-tapelib-worker-compute", self.compute.clone()),
        ]
    }
}

/// Probes the current worker's encoder, acceleration driver, and compute capacity (CPU threads,
/// RAM, and detected GPU/iGPU model) without spawning slow external subprocesses.
#[must_use]
pub fn detect_worker_hardware() -> WorkerHardwareProfile {
    let backend = detect_h264();
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let ram_gib = read_mem_total_gib();
    let driver = detect_driver_label(backend);
    let gpu = detect_gpu_model(backend);

    let mut compute_parts = vec![format!("{threads} CPU threads")];
    if let Some(gib) = ram_gib {
        compute_parts.push(format!("{gib} GiB RAM"));
    }
    if let Some(model) = gpu {
        compute_parts.push(model);
    }

    WorkerHardwareProfile {
        encoder: backend.label().to_owned(),
        driver,
        compute: compute_parts.join(" · "),
    }
}

fn read_mem_total_gib() -> Option<u64> {
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some((kib + (1 << 19)) >> 20);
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
        return Some((bytes + (1 << 29)) >> 30);
    }
    None
}

fn detect_driver_label(backend: H264Backend) -> String {
    match backend {
        H264Backend::Nvenc { .. } => {
            if let Some(ver) = std::fs::read_to_string("/sys/module/nvidia/version")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                format!("NVIDIA NVENC / CUDA ({ver})")
            } else {
                "NVIDIA NVENC / CUDA".to_owned()
            }
        }
        H264Backend::Va { .. } => {
            let libva = std::env::var("LIBVA_DRIVER_NAME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let kmod = detect_drm_driver();
            match (libva, kmod) {
                (Some(va), Some(km)) => format!("VA-API ({va} / {km})"),
                (Some(va), None) => format!("VA-API ({va})"),
                (None, Some(km)) => format!("VA-API ({km})"),
                (None, None) => "VA-API".to_owned(),
            }
        }
        H264Backend::VideoToolbox { .. } => "Apple VideoToolbox".to_owned(),
        H264Backend::OpenH264 => "CPU Software (OpenH264)".to_owned(),
    }
}

fn detect_drm_driver() -> Option<String> {
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("renderD") {
            continue;
        }
        let uevent = entry.path().join("device/uevent");
        if let Ok(text) = std::fs::read_to_string(uevent) {
            for line in text.lines() {
                if let Some(drv) = line.strip_prefix("DRIVER=") {
                    let drv = drv.trim();
                    if !drv.is_empty() {
                        return Some(drv.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn detect_gpu_model(backend: H264Backend) -> Option<String> {
    match backend {
        H264Backend::Nvenc { .. } => {
            if let Ok(entries) = std::fs::read_dir("/proc/driver/nvidia/gpus") {
                for entry in entries.flatten() {
                    if let Ok(info) = std::fs::read_to_string(entry.path().join("information")) {
                        for line in info.lines() {
                            if let Some(model) = line.strip_prefix("Model:") {
                                let m = model.trim();
                                if !m.is_empty() {
                                    return Some(m.to_owned());
                                }
                            }
                        }
                    }
                }
            }
            Some("NVIDIA GPU".to_owned())
        }
        H264Backend::Va { .. } => match detect_drm_driver().as_deref() {
            Some("i915" | "xe") => Some("Intel iGPU (VA-API)".to_owned()),
            Some("amdgpu") => Some("AMD GPU (VA-API)".to_owned()),
            Some(other) => Some(format!("GPU ({other})")),
            None => Some("VA-API Accelerator".to_owned()),
        },
        H264Backend::VideoToolbox { .. } => Some("Apple Media Engine (VideoToolbox)".to_owned()),
        H264Backend::OpenH264 => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_nvenc_va_and_openh264_pipelines_with_correct_units() {
        let nv = format_h264_pipeline(
            H264Backend::Nvenc {
                factory: "nvh264enc",
            },
            2_400_000,
            12,
        );
        assert!(nv.contains("nvh264enc"));
        assert!(nv.contains("bitrate=2400"));
        assert!(nv.contains("gop-size=12"));
        assert!(nv.contains("b-frames=0"));
        assert!(nv.ends_with("h264parse"));

        let va = format_h264_pipeline(
            H264Backend::Va {
                factory: "vah264lpenc",
            },
            2_400_000,
            12,
        );
        assert!(va.contains("vah264lpenc"));
        assert!(va.contains("bitrate=2400"));
        assert!(va.contains("key-int-max=12"));
        assert!(va.contains("rate-control=cbr"));
        assert!(va.ends_with("h264parse"));

        let cpu = format_h264_pipeline(H264Backend::OpenH264, 2_400_000, 12);
        assert!(cpu.contains("openh264enc"));
        assert!(cpu.contains("bitrate=2400000"));
        assert!(cpu.contains("gop-size=12"));
    }

    #[test]
    fn raw_formats_match_encoder_requirements() {
        assert_eq!(
            H264Backend::Nvenc {
                factory: "nvh264enc"
            }
            .raw_format(),
            "NV12"
        );
        assert_eq!(
            H264Backend::Va {
                factory: "vah264lpenc"
            }
            .raw_format(),
            "NV12"
        );
        assert_eq!(H264Backend::OpenH264.raw_format(), "I420");
    }
}
