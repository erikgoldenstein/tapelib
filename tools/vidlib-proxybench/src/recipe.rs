//! Candidate proxy recipes (PLAN.md §Phase 0.10). Encoders are LGPL (gst-libav) or BSD
//! (openh264); x264 is GPL and deliberately not a candidate (Invariant 16).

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
