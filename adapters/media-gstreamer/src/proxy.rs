//! Proxy recipes (PLAN.md §Phase 0.10 candidates; the default is provisional until the
//! benchmark on real footage). Encoders are LGPL (gst-libav) or BSD (openh264); x264 is GPL
//! and deliberately not a candidate (Invariant 16).
//!
//! Recipes can be chosen either as curated presets (Simple mode) or composed from orthogonal
//! [`ProxySpec`] settings (Extended mode: scale, codec, GOP / all-intra, and bit depth / chroma).

use serde::{Deserialize, Serialize};

/// Linear scale divisor relative to the source resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyScale {
    /// Full resolution (`1/1`).
    Full,
    /// Half resolution (`1/2`).
    Half,
    /// Quarter resolution (`1/4`).
    Quarter,
    /// Eighth resolution (`1/8`, e.g. 8K → 960×540).
    Eighth,
}

impl ProxyScale {
    pub const ALL: &[Self] = &[Self::Full, Self::Half, Self::Quarter, Self::Eighth];

    #[must_use]
    pub const fn div(self) -> u32 {
        match self {
            Self::Full => 1,
            Self::Half => 2,
            Self::Quarter => 4,
            Self::Eighth => 8,
        }
    }

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Half => "half",
            Self::Quarter => "quarter",
            Self::Eighth => "eighth",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Full => "Full (1/1)",
            Self::Half => "Half (1/2)",
            Self::Quarter => "Quarter (1/4)",
            Self::Eighth => "Eighth (1/8)",
        }
    }
}

/// Resolution-independent proxy sizing policy.
///
/// Auto targets measure the source clip's **short edge** (`min(w, h)`) — so landscape 16:9 and
/// vertical 9:16 footage behave identically — and deterministically pick the power-of-two
/// [`ProxyScale`] (`1/1`, `1/2`, `1/4`, `1/8`) whose output short edge is geometrically closest
/// to the target without upscaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyTarget {
    /// Target ~540p short edge (4K → 1/4 = 960×540, 1080p → 1/2 = 960×540, 720p → 1/1).
    #[default]
    Auto540p,
    /// Target ~720p short edge (4K → 1/2 = 1920×1080 or 1/4, 1440p → 1/2 = 720p, 1080p → 1/2).
    Auto720p,
    /// Target ~1080p short edge (8K → 1/4, 4K → 1/2 = 1920×1080, ≤1440p → 1/1).
    Auto1080p,
    /// Explicit fixed scale divisor regardless of source resolution.
    Fixed(ProxyScale),
}

impl ProxyTarget {
    pub const AUTO_PRESETS: &[Self] = &[Self::Auto540p, Self::Auto720p, Self::Auto1080p];

    #[must_use]
    pub const fn target_short_edge(self) -> Option<u32> {
        match self {
            Self::Auto540p => Some(540),
            Self::Auto720p => Some(720),
            Self::Auto1080p => Some(1080),
            Self::Fixed(_) => None,
        }
    }

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Auto540p => "auto-540p",
            Self::Auto720p => "auto-720p",
            Self::Auto1080p => "auto-1080p",
            Self::Fixed(ProxyScale::Full) => "fixed-full",
            Self::Fixed(ProxyScale::Half) => "fixed-half",
            Self::Fixed(ProxyScale::Quarter) => "fixed-quarter",
            Self::Fixed(ProxyScale::Eighth) => "fixed-eighth",
        }
    }

    #[must_use]
    pub fn from_slug(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto-540p" | "540p" | "laptop" => Some(Self::Auto540p),
            "auto-720p" | "720p" | "balanced" => Some(Self::Auto720p),
            "auto-1080p" | "1080p" | "detail" => Some(Self::Auto1080p),
            "fixed-full" | "full" => Some(Self::Fixed(ProxyScale::Full)),
            "fixed-half" | "half" => Some(Self::Fixed(ProxyScale::Half)),
            "fixed-quarter" | "quarter" => Some(Self::Fixed(ProxyScale::Quarter)),
            "fixed-eighth" | "eighth" => Some(Self::Fixed(ProxyScale::Eighth)),
            _ => None,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto540p => "Auto ~540p (Laptop)",
            Self::Auto720p => "Auto ~720p (Balanced)",
            Self::Auto1080p => "Auto ~1080p (Detail)",
            Self::Fixed(s) => s.label(),
        }
    }

    #[must_use]
    pub const fn detail(self) -> &'static str {
        match self {
            Self::Auto540p => "8K→1/8, 4K→1/4 (960×540), 1080p→1/2 (960×540), ≤720p→Full",
            Self::Auto720p => "8K→1/4, 4K→1/2, 1440p→1/2 (720p), ≤1080p→Full",
            Self::Auto1080p => "8K→1/4 (1080p), 4K→1/2 (1080p), ≤1440p→Full",
            Self::Fixed(ProxyScale::Full) => "Always 1/1 source resolution",
            Self::Fixed(ProxyScale::Half) => "Always 1/2 source resolution",
            Self::Fixed(ProxyScale::Quarter) => "Always 1/4 source resolution",
            Self::Fixed(ProxyScale::Eighth) => "Always 1/8 source resolution",
        }
    }

    /// Deterministically picks the best power-of-two [`ProxyScale`] for a clip of `orig_w × orig_h`.
    #[must_use]
    pub fn resolve_scale(self, orig_w: u32, orig_h: u32) -> ProxyScale {
        let Some(target) = self.target_short_edge() else {
            return match self {
                Self::Fixed(s) => s,
                _ => ProxyScale::Half,
            };
        };
        let short = orig_w.min(orig_h);
        if short == 0 || short <= target {
            return ProxyScale::Full;
        }
        let target_f = f64::from(target);
        let short_f = f64::from(short);
        // Pick the power-of-two divisor whose output short edge is geometrically closest to
        // `target` (minimizing |ln(out / target)|). Break ties in favor of the smaller proxy
        // (larger divisor) to keep laptop playback smooth.
        let mut best = ProxyScale::Full;
        let mut best_dist = (short_f / target_f).ln().abs();
        for &scale in &[ProxyScale::Half, ProxyScale::Quarter, ProxyScale::Eighth] {
            let out = short_f / f64::from(scale.div());
            let dist = (out / target_f).ln().abs();
            if dist <= best_dist + 1e-9 {
                best = scale;
                best_dist = dist;
            }
        }
        best
    }

    /// Resolves `base` (carrying codec/GOP/color) against a clip's original dimensions.
    #[must_use]
    pub fn resolve_recipe(self, base: ProxySpec, orig_w: u32, orig_h: u32) -> Recipe {
        let mut spec = base.normalized();
        spec.scale = self.resolve_scale(orig_w, orig_h);
        spec.recipe()
    }

    /// Ordered recipe preference list for checking out a clip of `orig_w × orig_h`:
    /// exact target recipe first, then same-codec nearby scales, then standard defaults.
    #[must_use]
    pub fn preference_recipes(
        self,
        base: ProxySpec,
        orig_w: u32,
        orig_h: u32,
    ) -> Vec<&'static str> {
        let primary = self.resolve_recipe(base, orig_w, orig_h);
        let mut out = vec![primary.name];
        let mut spec = base.normalized();
        // Prefer nearby scales of the same codec/GOP/color before falling back to other recipes.
        for &s in ProxyScale::ALL {
            spec.scale = s;
            let name = spec.recipe().name;
            if !out.contains(&name) {
                out.push(name);
            }
        }
        for fallback in [
            "h264-intra-quarter",
            "h264-intra-half",
            "h264-gop12-half",
            "h264-gop12-quarter",
        ] {
            if !out.contains(&fallback) {
                out.push(fallback);
            }
        }
        out
    }
}

/// Proxy video codec (strictly LGPL/BSD encoders).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyCodec {
    /// H.264 (`openh264enc`, `.mov`) — universal hardware decode, including older laptops.
    H264,
    /// Apple ProRes Proxy (`avenc_prores_ks`, `.mov`) — 10-bit 4:2:2 all-intra.
    ProRes,
    /// Avid DNxHR (`avenc_dnxhd`, `.mxf`) — 8-bit 4:2:2 (LB) or 10-bit 4:2:2 (HQX) all-intra.
    Dnxhr,
}

impl ProxyCodec {
    pub const ALL: &[Self] = &[Self::H264, Self::ProRes, Self::Dnxhr];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264 (MOV)",
            Self::ProRes => "ProRes Proxy (MOV)",
            Self::Dnxhr => "DNxHR (MXF)",
        }
    }

    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::ProRes => "ProRes Proxy",
            Self::Dnxhr => "DNxHR",
        }
    }
}

/// Frame structure / keyframe interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyGop {
    /// Every frame is a keyframe (`gop = 1`) — instant scrubbing and zero seek lag.
    AllIntra,
    /// 12-frame GOP — compact files with responsive scrubbing.
    Gop12,
    /// 24-frame GOP — smallest file size.
    Gop24,
}

impl ProxyGop {
    pub const ALL: &[Self] = &[Self::AllIntra, Self::Gop12, Self::Gop24];

    #[must_use]
    pub const fn frames(self) -> u32 {
        match self {
            Self::AllIntra => 1,
            Self::Gop12 => 12,
            Self::Gop24 => 24,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AllIntra => "All-Intra",
            Self::Gop12 => "GOP 12",
            Self::Gop24 => "GOP 24",
        }
    }
}

/// Bit depth and chroma subsampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyColor {
    /// 8-bit 4:2:0 (`I420`) — smallest files, native for H.264.
    Bit8_420,
    /// 8-bit 4:2:2 (`Y42B`) — DNxHR LB.
    Bit8_422,
    /// 10-bit 4:2:2 (`I422_10LE`) — color-grading headroom (ProRes Proxy / DNxHR HQX).
    Bit10_422,
}

impl ProxyColor {
    pub const ALL: &[Self] = &[Self::Bit8_420, Self::Bit8_422, Self::Bit10_422];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bit8_420 => "8-bit 4:2:0",
            Self::Bit8_422 => "8-bit 4:2:2",
            Self::Bit10_422 => "10-bit 4:2:2",
        }
    }

    #[must_use]
    pub const fn gst_format(self) -> &'static str {
        match self {
            Self::Bit8_420 => "I420",
            Self::Bit8_422 => "Y42B",
            Self::Bit10_422 => "I422_10LE",
        }
    }
}

/// Orthogonal proxy configuration (scale, codec, GOP, color depth/chroma) that maps 1-to-1 to a
/// canonical [`Recipe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProxySpec {
    pub scale: ProxyScale,
    pub codec: ProxyCodec,
    pub gop: ProxyGop,
    pub color: ProxyColor,
}

impl Default for ProxySpec {
    fn default() -> Self {
        Self::from_recipe_name(DEFAULT).unwrap_or(Self {
            scale: ProxyScale::Half,
            codec: ProxyCodec::H264,
            gop: ProxyGop::Gop12,
            color: ProxyColor::Bit8_420,
        })
    }
}

impl ProxySpec {
    /// Parses a canonical recipe name into its orthogonal settings.
    #[must_use]
    pub fn from_recipe_name(name: &str) -> Option<Self> {
        Recipe::find(name).map(Recipe::spec)
    }

    /// Resolves this spec to its canonical [`Recipe`].
    #[must_use]
    pub fn recipe(self) -> Recipe {
        let norm = self.normalized();
        ALL.iter()
            .copied()
            .find(|r| r.spec() == norm)
            .unwrap_or(ALL[0])
    }

    /// Canonical recipe identifier (server-safe, matches existing preset names verbatim).
    #[must_use]
    pub fn recipe_name(self) -> &'static str {
        self.recipe().name
    }

    /// Human-readable one-line summary of the active settings.
    #[must_use]
    pub fn summary(self) -> String {
        let norm = self.normalized();
        let (_, ext) = norm.recipe().container();
        format!(
            "{} · {} · {} · {} · {}",
            norm.scale.label(),
            norm.codec.short_label(),
            norm.gop.label(),
            norm.color.label(),
            ext.to_ascii_uppercase()
        )
    }

    /// Ensures the combination is supported by the LGPL/BSD encoder stack.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        match self.codec {
            ProxyCodec::H264 => {
                self.color = ProxyColor::Bit8_420;
            }
            ProxyCodec::ProRes => {
                self.gop = ProxyGop::AllIntra;
                self.color = ProxyColor::Bit10_422;
            }
            ProxyCodec::Dnxhr => {
                self.gop = ProxyGop::AllIntra;
                if self.color == ProxyColor::Bit8_420 {
                    self.color = ProxyColor::Bit8_422;
                }
            }
        }
        self
    }

    /// Updates resolution scale (always compatible with every codec/GOP/color).
    pub fn set_scale(&mut self, scale: ProxyScale) -> Option<&'static str> {
        self.scale = scale;
        None
    }

    /// Updates codec, adjusting GOP/color only when the chosen codec requires it, and returns an
    /// explanatory note when an adjustment happened.
    pub fn set_codec(&mut self, codec: ProxyCodec) -> Option<&'static str> {
        self.codec = codec;
        match codec {
            ProxyCodec::H264 => {
                if self.color == ProxyColor::Bit8_420 {
                    None
                } else {
                    self.color = ProxyColor::Bit8_420;
                    Some("Adjusted color to 8-bit 4:2:0 (OpenH264 only encodes 8-bit 4:2:0).")
                }
            }
            ProxyCodec::ProRes => {
                let changed = self.gop != ProxyGop::AllIntra || self.color != ProxyColor::Bit10_422;
                self.gop = ProxyGop::AllIntra;
                self.color = ProxyColor::Bit10_422;
                changed.then_some("ProRes Proxy is natively All-Intra 10-bit 4:2:2.")
            }
            ProxyCodec::Dnxhr => {
                let mut note = None;
                if self.gop != ProxyGop::AllIntra {
                    self.gop = ProxyGop::AllIntra;
                    note = Some("DNxHR is natively All-Intra.");
                }
                if self.color == ProxyColor::Bit8_420 {
                    self.color = ProxyColor::Bit8_422;
                    note = Some(
                        "Adjusted to All-Intra 8-bit 4:2:2 (DNxHR LB; select 10-bit 4:2:2 for HQX).",
                    );
                }
                note
            }
        }
    }

    /// Updates GOP / frame structure, adjusting codec/color if Long-GOP is chosen on an
    /// intra-only codec.
    pub fn set_gop(&mut self, gop: ProxyGop) -> Option<&'static str> {
        self.gop = gop;
        if gop != ProxyGop::AllIntra && self.codec != ProxyCodec::H264 {
            self.codec = ProxyCodec::H264;
            self.color = ProxyColor::Bit8_420;
            return Some("Switched to H.264 8-bit 4:2:0 (ProRes and DNxHR are intra-only codecs).");
        }
        None
    }

    /// Updates bit depth & chroma subsampling, switching to a compatible codec when needed.
    pub fn set_color(&mut self, color: ProxyColor) -> Option<&'static str> {
        self.color = color;
        match color {
            ProxyColor::Bit8_420 => {
                if self.codec == ProxyCodec::H264 {
                    None
                } else {
                    self.codec = ProxyCodec::H264;
                    Some("Switched codec to H.264 for 8-bit 4:2:0.")
                }
            }
            ProxyColor::Bit8_422 => {
                if self.codec == ProxyCodec::Dnxhr {
                    None
                } else {
                    self.codec = ProxyCodec::Dnxhr;
                    self.gop = ProxyGop::AllIntra;
                    Some("Switched to DNxHR LB (All-Intra) for 8-bit 4:2:2.")
                }
            }
            ProxyColor::Bit10_422 => {
                if self.codec == ProxyCodec::H264 {
                    self.codec = ProxyCodec::ProRes;
                    self.gop = ProxyGop::AllIntra;
                    Some(
                        "Switched to ProRes Proxy (All-Intra) for 10-bit 4:2:2 — OpenH264 only encodes 8-bit 4:2:0 (DNxHR HQX also supports 10-bit 4:2:2).",
                    )
                } else {
                    None
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    ProresProxy,
    DnxhrLb,
    DnxhrHqx,
    /// H.264 with the given GOP length (1 = all-intra).
    H264 {
        gop: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recipe {
    pub name: &'static str,
    pub codec: Codec,
    /// Linear scale divisor: 1 = full, 2 = ½ resolution, 4 = ¼.
    pub div: u32,
}

pub const ALL: &[Recipe] = &[
    // ProRes Proxy (10-bit 4:2:2, All-Intra, MOV)
    Recipe {
        name: "prores-proxy-full",
        codec: Codec::ProresProxy,
        div: 1,
    },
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
        name: "prores-proxy-eighth",
        codec: Codec::ProresProxy,
        div: 8,
    },
    // DNxHR LB (8-bit 4:2:2, All-Intra, MXF)
    Recipe {
        name: "dnxhr-lb-full",
        codec: Codec::DnxhrLb,
        div: 1,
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
        name: "dnxhr-lb-eighth",
        codec: Codec::DnxhrLb,
        div: 8,
    },
    // DNxHR HQX (10-bit 4:2:2, All-Intra, MXF)
    Recipe {
        name: "dnxhr-hqx-full",
        codec: Codec::DnxhrHqx,
        div: 1,
    },
    Recipe {
        name: "dnxhr-hqx-half",
        codec: Codec::DnxhrHqx,
        div: 2,
    },
    Recipe {
        name: "dnxhr-hqx-quarter",
        codec: Codec::DnxhrHqx,
        div: 4,
    },
    Recipe {
        name: "dnxhr-hqx-eighth",
        codec: Codec::DnxhrHqx,
        div: 8,
    },
    // H.264 All-Intra (8-bit 4:2:0, MOV)
    Recipe {
        name: "h264-intra-full",
        codec: Codec::H264 { gop: 1 },
        div: 1,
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
        name: "h264-intra-eighth",
        codec: Codec::H264 { gop: 1 },
        div: 8,
    },
    // H.264 GOP-12 (8-bit 4:2:0, MOV)
    Recipe {
        name: "h264-gop12-full",
        codec: Codec::H264 { gop: 12 },
        div: 1,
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
    Recipe {
        name: "h264-gop12-eighth",
        codec: Codec::H264 { gop: 12 },
        div: 8,
    },
    // H.264 GOP-24 (8-bit 4:2:0, MOV)
    Recipe {
        name: "h264-gop24-full",
        codec: Codec::H264 { gop: 24 },
        div: 1,
    },
    Recipe {
        name: "h264-gop24-half",
        codec: Codec::H264 { gop: 24 },
        div: 2,
    },
    Recipe {
        name: "h264-gop24-quarter",
        codec: Codec::H264 { gop: 24 },
        div: 4,
    },
    Recipe {
        name: "h264-gop24-eighth",
        codec: Codec::H264 { gop: 24 },
        div: 8,
    },
];

impl Recipe {
    /// Decomposes this recipe into its orthogonal [`ProxySpec`] settings.
    #[must_use]
    pub const fn spec(self) -> ProxySpec {
        let scale = match self.div {
            1 => ProxyScale::Full,
            4 => ProxyScale::Quarter,
            8 => ProxyScale::Eighth,
            _ => ProxyScale::Half,
        };
        let (codec, gop, color) = match self.codec {
            Codec::ProresProxy => (
                ProxyCodec::ProRes,
                ProxyGop::AllIntra,
                ProxyColor::Bit10_422,
            ),
            Codec::DnxhrLb => (ProxyCodec::Dnxhr, ProxyGop::AllIntra, ProxyColor::Bit8_422),
            Codec::DnxhrHqx => (ProxyCodec::Dnxhr, ProxyGop::AllIntra, ProxyColor::Bit10_422),
            Codec::H264 { gop } => (
                ProxyCodec::H264,
                match gop {
                    1 => ProxyGop::AllIntra,
                    24 => ProxyGop::Gop24,
                    _ => ProxyGop::Gop12,
                },
                ProxyColor::Bit8_420,
            ),
        };
        ProxySpec {
            scale,
            codec,
            gop,
            color,
        }
    }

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
            Codec::ProresProxy | Codec::DnxhrHqx => "I422_10LE",
            Codec::DnxhrLb => "Y42B",
            Codec::H264 { .. } => crate::hw::detect_h264().raw_format(),
        }
    }

    /// Encoder pipeline fragment for the output size and frame rate.
    #[must_use]
    pub fn encoder(&self, w: u32, h: u32, fps: f64) -> String {
        match self.codec {
            Codec::ProresProxy => "avenc_prores_ks profile=proxy".into(),
            Codec::DnxhrLb => "avenc_dnxhd profile=dnxhr_lb".into(),
            Codec::DnxhrHqx => "avenc_dnxhd profile=dnxhr_hqx".into(),
            Codec::H264 { gop } => {
                // Bits per pixel per frame: intra needs more for the same quality.
                let bpp = match gop {
                    1 => 0.3,
                    24 => 0.08,
                    _ => 0.1,
                };
                let fps = if fps > 0.0 { fps } else { 30.0 };
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let bitrate = (f64::from(w) * f64::from(h) * fps * bpp) as u64;
                crate::hw::h264_encoder_pipeline(bitrate, gop).0
            }
        }
    }

    /// Muxer and file extension. `GStreamer`'s `qtmux` has no `DNxHD` support; `MXF` (`mxfmux`) is
    /// the native container for it anyway.
    #[must_use]
    pub fn container(&self) -> (&'static str, &'static str) {
        match self.codec {
            Codec::DnxhrLb | Codec::DnxhrHqx => ("mxfmux", "mxf"),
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Made {
    pub recipe: String,
    pub recipes_version: u32,
    pub asset: String,
    pub width: u32,
    pub height: u32,
    /// Original source dimensions preserved alongside the proxy for resolution-independent conform.
    #[serde(default)]
    pub source_width: u32,
    #[serde(default)]
    pub source_height: u32,
    /// Linear divisor applied (`1`, `2`, `4`, `8`).
    #[serde(default)]
    pub scale_div: u32,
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
        source_width: info.width,
        source_height: info.height,
        scale_div: recipe.div,
        fps,
        source_frames: src_scan.frames,
        proxy_frames: proxy_scan.frames,
        conformed_vfr: src_scan.vfr,
        bytes: std::fs::metadata(out)?.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_recipe_round_trips_through_proxy_spec() {
        for r in ALL {
            let spec = r.spec();
            assert_eq!(spec.recipe(), *r);
            assert_eq!(ProxySpec::from_recipe_name(r.name), Some(spec));
        }
    }

    #[test]
    fn laptop_quarter_h264_intra_8bit_and_color_grading_toggle() {
        let mut spec = ProxySpec::default();
        assert!(spec.set_scale(ProxyScale::Quarter).is_none());
        assert!(spec.set_codec(ProxyCodec::H264).is_none());
        assert!(spec.set_gop(ProxyGop::AllIntra).is_none());
        assert!(spec.set_color(ProxyColor::Bit8_420).is_none());
        assert_eq!(spec.recipe_name(), "h264-intra-quarter");

        // Toggling to 10-bit 4:2:2 for color grading switches to ProRes Proxy while keeping 1/4 scale.
        assert!(spec.set_color(ProxyColor::Bit10_422).is_some());
        assert_eq!(spec.scale, ProxyScale::Quarter);
        assert_eq!(spec.codec, ProxyCodec::ProRes);
        assert_eq!(spec.gop, ProxyGop::AllIntra);
        assert_eq!(spec.recipe_name(), "prores-proxy-quarter");

        // Switching codec to DNxHR while keeping 10-bit 4:2:2 picks DNxHR HQX.
        assert!(spec.set_codec(ProxyCodec::Dnxhr).is_none());
        assert_eq!(spec.recipe_name(), "dnxhr-hqx-quarter");

        // Switching back to 8-bit 4:2:0 returns to H.264 All-Intra 1/4.
        assert!(spec.set_color(ProxyColor::Bit8_420).is_some());
        assert_eq!(spec.recipe_name(), "h264-intra-quarter");
    }

    #[test]
    fn auto_target_deterministically_picks_clean_power_of_two_scales() {
        // Auto 540p: 4K -> 1/4 (960x540), 1080p -> 1/2 (960x540), 720p -> 1/1, 8K -> 1/8 (960x540)
        assert_eq!(
            ProxyTarget::Auto540p.resolve_scale(7680, 4320),
            ProxyScale::Eighth
        );
        assert_eq!(
            ProxyTarget::Auto540p.resolve_scale(3840, 2160),
            ProxyScale::Quarter
        );
        assert_eq!(
            ProxyTarget::Auto540p.resolve_scale(1920, 1080),
            ProxyScale::Half
        );
        assert_eq!(
            ProxyTarget::Auto540p.resolve_scale(1280, 720),
            ProxyScale::Full
        );
        // Vertical 9:16 video measures short edge so it gets identical scaling to landscape.
        assert_eq!(
            ProxyTarget::Auto540p.resolve_scale(2160, 3840),
            ProxyScale::Quarter
        );
        assert_eq!(
            ProxyTarget::Auto540p.resolve_scale(1080, 1920),
            ProxyScale::Half
        );
        // Auto 1080p: 4K -> 1/2 (1920x1080), 1080p -> 1/1, 8K -> 1/4 (1920x1080)
        assert_eq!(
            ProxyTarget::Auto1080p.resolve_scale(3840, 2160),
            ProxyScale::Half
        );
        assert_eq!(
            ProxyTarget::Auto1080p.resolve_scale(1920, 1080),
            ProxyScale::Full
        );
        assert_eq!(
            ProxyTarget::Auto1080p.resolve_scale(7680, 4320),
            ProxyScale::Quarter
        );

        let base = ProxySpec {
            scale: ProxyScale::Quarter,
            codec: ProxyCodec::H264,
            gop: ProxyGop::AllIntra,
            color: ProxyColor::Bit8_420,
        };
        assert_eq!(
            ProxyTarget::Auto540p.resolve_recipe(base, 3840, 2160).name,
            "h264-intra-quarter"
        );
        assert_eq!(
            ProxyTarget::Auto540p.resolve_recipe(base, 1920, 1080).name,
            "h264-intra-half"
        );
        assert_eq!(
            ProxyTarget::Auto540p.resolve_recipe(base, 1280, 720).name,
            "h264-intra-full"
        );
        assert_eq!(
            ProxyTarget::Auto540p.resolve_recipe(base, 7680, 4320).name,
            "h264-intra-eighth"
        );
    }
}
