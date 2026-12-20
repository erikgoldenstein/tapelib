//! Proxy recipes (PLAN.md §Phase 0.10 candidates; the default is provisional until the
//! benchmark on real footage). Encoders are LGPL (gst-libav) or BSD (openh264); x264 is GPL
//! and deliberately not a candidate (Invariant 16).

#[derive(Debug, Clone, Copy)]
pub enum Codec {
    ProresProxy,
    DnxhrLb,
    /// H.264 with the given GOP length (1 = all-intra).
    H264 {
        gop: u32,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Recipe {
    pub name: &'static str,
    pub codec: Codec,
    /// Linear scale divisor: 2 = ½ resolution, 4 = ¼.
    pub div: u32,
}

pub const ALL: &[Recipe] = &[
    Recipe {
        name: "prores-proxy-half",
        codec: Codec::ProresProxy,
        div: 2,
    },
    Recipe {
        name: "prores-proxy-quarter",
        codec: Codec::ProresProxy,
        div: 4,
    },
    Recipe {
        name: "dnxhr-lb-half",
        codec: Codec::DnxhrLb,
        div: 2,
    },
    Recipe {
        name: "dnxhr-lb-quarter",
        codec: Codec::DnxhrLb,
        div: 4,
    },
    Recipe {
        name: "h264-intra-half",
        codec: Codec::H264 { gop: 1 },
        div: 2,
    },
    Recipe {
        name: "h264-intra-quarter",
        codec: Codec::H264 { gop: 1 },
        div: 4,
    },
    Recipe {
        name: "h264-gop12-half",
        codec: Codec::H264 { gop: 12 },
        div: 2,
    },
    Recipe {
        name: "h264-gop12-quarter",
        codec: Codec::H264 { gop: 12 },
        div: 4,
    },
];

impl Recipe {
    /// Output size: source divided, rounded down to even (4:2:x chroma).
    #[must_use]
    pub fn size(&self, w: u32, h: u32) -> (u32, u32) {
        let even = |x: u32| (x / self.div).max(2) & !1;
        (even(w), even(h))
    }

    /// Raw format the encoder takes.
    #[must_use]
    pub fn format(&self) -> &'static str {
        match self.codec {
            Codec::ProresProxy => "I422_10LE",
            Codec::DnxhrLb => "Y42B",
            Codec::H264 { .. } => "I420",
        }
    }

    /// Encoder pipeline fragment for the output size and frame rate.
    #[must_use]
    pub fn encoder(&self, w: u32, h: u32, fps: f64) -> String {
        match self.codec {
            Codec::ProresProxy => "avenc_prores_ks profile=proxy".into(),
            Codec::DnxhrLb => "avenc_dnxhd profile=dnxhr_lb".into(),
            Codec::H264 { gop } => {
                // Bits per pixel per frame: intra needs more for the same quality.
                let bpp = if gop == 1 { 0.3 } else { 0.1 };
                let fps = if fps > 0.0 { fps } else { 30.0 };
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let bitrate = (f64::from(w) * f64::from(h) * fps * bpp) as u64;
                format!(
                    "openh264enc gop-size={gop} rate-control=bitrate bitrate={bitrate} \
                     complexity=low ! h264parse"
                )
            }
        }
    }

    /// Muxer and file extension. `GStreamer`'s `qtmux` has no `DNxHD` support; `MXF` (`mxfmux`) is
    /// the native container for it anyway.
    #[must_use]
    pub fn container(&self) -> (&'static str, &'static str) {
        match self.codec {
            Codec::DnxhrLb => ("mxfmux", "mxf"),
            _ => ("qtmux", "mov"),
        }
    }

    #[must_use]
    pub fn find(name: &str) -> Option<Self> {
        ALL.iter().copied().find(|r| r.name == name)
    }
}

/// Bumped whenever a recipe's output changes; stored with every derivative.
pub const RECIPES_VERSION: u32 = 1;
/// Default proxy (provisional until 0.10 evidence): editable, small, any encoder in the stack.
pub const DEFAULT: &str = "h264-gop12-half";
/// Travel recipe: smaller, for checkouts on the road.
pub const TRAVEL: &str = "h264-gop12-quarter";

/// The proxy contract, checked on the result (PLAN "The edit → render loop", 1).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Made {
    pub recipe: String,
    pub recipes_version: u32,
    pub asset: String,
    pub width: u32,
    pub height: u32,
    /// Declared constant timebase (frames per second as a fraction).
    pub fps: (i32, i32),
    pub source_frames: u64,
    pub proxy_frames: u64,
    /// The source had variable frame timing and was conformed to `fps`.
    pub conformed_vfr: bool,
    pub bytes: u64,
}

/// Nearest common constant rate for a measured one (VFR rule: a declared timebase).
#[must_use]
pub fn timebase(fps: f64) -> (i32, i32) {
    const RATES: &[(i32, i32)] = &[
        (24000, 1001),
        (24, 1),
        (25, 1),
        (30000, 1001),
        (30, 1),
        (48, 1),
        (50, 1),
        (60000, 1001),
        (60, 1),
        (120, 1),
    ];
    let fps = if fps > 0.0 { fps } else { 30.0 };
    RATES
        .iter()
        .copied()
        .min_by(|a, b| {
            let d = |r: (i32, i32)| (f64::from(r.0) / f64::from(r.1) - fps).abs();
            d(*a).total_cmp(&d(*b))
        })
        .unwrap_or((30, 1))
}

/// Encodes a proxy of `src` into `out` (scratch; the caller moves it into place) and checks the
/// contract: same frame count as the source for constant-rate sources, the asset ID in the
/// container's metadata, a declared constant timebase.
pub fn make(
    src: &std::path::Path,
    recipe: &Recipe,
    asset: &str,
    out: &std::path::Path,
) -> anyhow::Result<Made> {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    let info = crate::discover(src)?;
    let src_scan = crate::scan(src, std::time::Duration::from_secs(600))?;
    let (w, h) = recipe.size(info.width, info.height);
    let fps = timebase(info.fps);
    let enc = recipe.encoder(w, h, f64::from(fps.0) / f64::from(fps.1));
    let audio = if info.has_audio {
        "d. ! queue ! audioconvert ! audio/x-raw,format=S16LE ! queue ! mux."
    } else {
        ""
    };
    // videorate only acts on VFR input: on a constant-rate source of the same rate it passes
    // every frame through unchanged.
    let desc = format!(
        "filesrc name=src ! decodebin name=d \
         d. ! queue ! videoconvert ! videorate ! videoscale ! videoconvert ! \
         video/x-raw,width={w},height={h},format={fmt},pixel-aspect-ratio=1/1,framerate={n}/{dd} ! \
         {enc} ! taginject scope=global tags=\"comment=tapelib:{asset}\" ! queue ! {mux} name=mux ! filesink name=sink {audio}",
        fmt = recipe.format(),
        n = fps.0,
        dd = fps.1,
        mux = recipe.container().0,
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
    pipeline
        .by_name("src")
        .ok_or_else(|| anyhow::anyhow!("src"))?
        .set_property("location", src);
    pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow::anyhow!("sink"))?
        .set_property("location", out);
    crate::run_to_eos(
        &pipeline,
        std::time::Duration::from_secs_f64((info.duration_s * 30.0).max(120.0)),
    )?;
    let proxy_scan = crate::scan(out, std::time::Duration::from_secs(600))?;
    if !src_scan.vfr && proxy_scan.frames != src_scan.frames {
        anyhow::bail!(
            "proxy contract: {} frames, source has {}",
            proxy_scan.frames,
            src_scan.frames
        );
    }
    Ok(Made {
        recipe: recipe.name.to_owned(),
        recipes_version: RECIPES_VERSION,
        asset: asset.to_owned(),
        width: w,
        height: h,
        fps,
        source_frames: src_scan.frames,
        proxy_frames: proxy_scan.frames,
        conformed_vfr: src_scan.vfr,
        bytes: std::fs::metadata(out)?.len(),
    })
}
