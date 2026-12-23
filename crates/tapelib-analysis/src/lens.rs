//! Modular full-frame (35mm) equivalent lens focal length & angle-of-view estimator.
//!
//! Combines three sources cleanly:
//! 1. **Exact metadata** (`FocalLengthIn35mmFilm`, or physical `FocalLength` × sensor crop factor).
//! 2. **Metadata range prior** (e.g. zoom lens `24-70mm`, `18-55mm`, or known fixed-lens camera
//!    like Sony ZV-1 24–70mm FF eq. / DJI Osmo Nano ultra-wide), converted to 35mm FF equivalent.
//! 3. **Visual video cues** (`lens.focal_equiv@1` observation emitted by the video analyzer from
//!    rotational pan/tilt quadratic optical-flow geometry, spatial DoF gradient, and perspective
//!    convergence).
//!
//! When a metadata range prior AND visual video cues are both available, Bayesian fusion in
//! log-focal-length space constrains the visual estimate to the lens's physical zoom envelope
//! while preserving full-frame equivalence across interchangeable and fixed-lens cameras.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Canonical observation schema for visual lens angle estimation (`lens.focal_equiv@1`).
pub const LENS_FOCAL_EQUIV_SCHEMA: (&str, u32) = ("lens.focal_equiv", 1);

/// Standard 35mm full-frame sensor width in millimeters (used for horizontal FoV calculation).
const FULL_FRAME_WIDTH_MM: f32 = 36.0;

/// Broad photographic angle-of-view bucket in 35mm full-frame equivalent terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum LensAngleClass {
    UltraWide,
    Wide,
    Standard,
    Telephoto,
    SuperTelephoto,
}

impl LensAngleClass {
    /// Classifies a 35mm full-frame equivalent focal length (mm) into a standard angle bucket.
    #[must_use]
    pub fn from_focal_mm_ff(mm: f32) -> Self {
        if mm < 24.0 {
            Self::UltraWide
        } else if mm < 35.0 {
            Self::Wide
        } else if mm < 70.0 {
            Self::Standard
        } else if mm < 200.0 {
            Self::Telephoto
        } else {
            Self::SuperTelephoto
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::UltraWide => "Ultra-wide",
            Self::Wide => "Wide",
            Self::Standard => "Standard",
            Self::Telephoto => "Telephoto",
            Self::SuperTelephoto => "Super-telephoto",
        }
    }
}

/// How the final lens angle estimate was derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum LensEstimateSource {
    /// Exact focal length read from container/EXIF metadata.
    MetadataExact,
    /// Visual video estimation fused with a metadata lens/camera range prior.
    VisualWithMetadataPrior,
    /// Metadata zoom range only (no visual signal yet).
    MetadataRangeOnly,
    /// Purely inferred from video cues (e.g. manual/unreported interchangeable lens).
    VisualOnly,
}

/// Metadata-derived focal prior (always normalized to 35mm full-frame equivalent mm).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LensPrior {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact_mm_ff: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_mm_ff: Option<(f32, f32)>,
    pub crop_factor: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens_label: Option<String>,
    pub basis: String,
}

/// Raw visual lens signal emitted by a video analyzer as a `lens.focal_equiv@1` observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct VisualLensSignal {
    /// Unconstrained visual estimate in 35mm full-frame equivalent millimeters.
    pub focal_mm_ff: f32,
    /// Lower uncertainty bound (35mm FF eq. mm).
    pub focal_min_mm_ff: f32,
    /// Upper uncertainty bound (35mm FF eq. mm).
    pub focal_max_mm_ff: f32,
    /// Visual estimation confidence in `[0.0, 1.0]`.
    pub confidence: f32,
    /// Number of usable pan/tilt frames contributing quadratic perspective flow fits.
    #[serde(default)]
    pub pan_samples: u32,
    /// Spatial center-vs-periphery sharpness isolation cue (`0..=1`, higher = shallower DoF).
    #[serde(default)]
    pub dof_gradient: f32,
    /// Outer-corner diagonal perspective convergence cue (`0..=1`, higher = wider perspective).
    #[serde(default)]
    pub perspective_cue: f32,
    /// Short method identifier (e.g. `pan-quadratic+dof+perspective`).
    pub method: String,
}

/// Final full-frame equivalent lens angle estimate surfaced to API clients and UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LensEstimate {
    /// Point estimate in 35mm full-frame equivalent millimeters.
    pub focal_mm_ff: f32,
    /// Lower bound of the estimated focal range (35mm FF eq. mm).
    pub focal_min_mm_ff: f32,
    /// Upper bound of the estimated focal range (35mm FF eq. mm).
    pub focal_max_mm_ff: f32,
    /// Estimated horizontal field of view in degrees (36mm full-frame sensor width).
    pub horizontal_fov_deg: f32,
    /// Standard angle-of-view class (`ultra-wide`, `wide`, `standard`, `telephoto`, `super-telephoto`).
    pub angle_class: LensAngleClass,
    /// Provenance of the estimate (`metadata-exact`, `visual-with-metadata-prior`, `metadata-range-only`, `visual-only`).
    pub source: LensEstimateSource,
    /// Metadata zoom range prior in 35mm FF equivalent mm, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_range_mm_ff: Option<(f32, f32)>,
    /// Sensor crop factor used to normalize physical focal lengths to 35mm full frame.
    pub crop_factor: f32,
    /// Lens model string from metadata when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens_label: Option<String>,
    /// Confidence in `[0.0, 1.0]`.
    pub confidence: f32,
    /// Human-readable explanation of how the estimate was computed.
    pub evidence: String,
}

/// Computes horizontal field of view in degrees for a 35mm full-frame equivalent focal length.
#[must_use]
pub fn horizontal_fov_deg(focal_mm_ff: f32) -> f32 {
    let f = focal_mm_ff.clamp(6.0, 1200.0);
    2.0 * (FULL_FRAME_WIDTH_MM / (2.0 * f)).atan().to_degrees()
}

/// Infers sensor crop factor relative to 35mm full frame (`1.0` = Full Frame) from camera make/model.
#[must_use]
pub fn infer_crop_factor(
    make: Option<&str>,
    model: Option<&str>,
    camera_name: Option<&str>,
) -> (f32, &'static str) {
    let combined = format!(
        "{} {} {}",
        make.unwrap_or(""),
        model.unwrap_or(""),
        camera_name.unwrap_or("")
    )
    .to_ascii_lowercase();

    // Known 1-inch compact cameras
    if combined.contains("zv-1")
        || combined.contains("zv1")
        || combined.contains("rx100")
        || combined.contains("osmo pocket 3")
    {
        return (2.72, "1-inch sensor (2.72x crop)");
    }

    // Sony / Fujifilm / Nikon APS-C (1.5x) — check `zv-e10` BEFORE `zv-e1`!
    if combined.contains("zv-e10")
        || combined.contains("ilce-6")
        || combined.contains("ilme-fx30")
        || combined.contains("a6000")
        || combined.contains("a6400")
        || combined.contains("a6600")
        || combined.contains("a6700")
        || combined.contains("fujifilm")
        || combined.contains("x-t")
        || combined.contains("x-h")
        || combined.contains("x-s")
        || combined.contains("nikon z 50")
        || combined.contains("nikon z 30")
        || combined.contains("nikon z fc")
    {
        return (1.5, "APS-C (1.5x crop)");
    }

    // Known Full-Frame bodies (Lumix S series, Sony A7/A9/A1/FX3/FX6, Canon R5/R6/R3, Nikon Z6/Z7/Z8/Z9)
    if combined.contains("dc-s9")
        || combined.contains("lumix s9")
        || combined.contains("dc-s5")
        || combined.contains("lumix s5")
        || combined.contains("dc-s1")
        || combined.contains("ilce-7")
        || combined.contains("ilce-9")
        || combined.contains("ilce-1")
        || combined.contains("ilme-fx3")
        || combined.contains("ilme-fx6")
        || combined.contains("zv-e1")
        || combined.contains("eos r5")
        || combined.contains("eos r6")
        || combined.contains("eos r3")
        || combined.contains("eos r8")
        || combined.contains("nikon z 6")
        || combined.contains("nikon z 7")
        || combined.contains("nikon z 8")
        || combined.contains("nikon z 9")
        || combined.contains("nikon zf")
    {
        return (1.0, "Full Frame (1.0x)");
    }

    // Micro Four Thirds
    if combined.contains("dc-gh")
        || combined.contains("dmc-gh")
        || combined.contains("dc-g9")
        || combined.contains("olympus")
        || combined.contains("om-1")
        || combined.contains("om-5")
        || combined.contains("bmpcc 4k")
    {
        return (2.0, "Micro Four Thirds (2.0x crop)");
    }

    // Canon APS-C (1.6x)
    if combined.contains("canon")
        && (combined.contains("r7")
            || combined.contains("r10")
            || combined.contains("r50")
            || combined.contains("m50")
            || combined.contains("80d")
            || combined.contains("90d"))
    {
        return (1.6, "Canon APS-C (1.6x crop)");
    }

    // Default to 1.0x (already full-frame equivalent unless metadata specifies otherwise)
    (1.0, "Full Frame equivalent (1.0x default)")
}

/// Extracts a full-frame equivalent [`LensPrior`] from probe fields, media container tags, and
/// inferred camera identity.
#[must_use]
pub fn extract_lens_prior(
    probe_fields: Option<&BTreeMap<String, serde_json::Value>>,
    media_tags: Option<&BTreeMap<String, String>>,
    camera_name: Option<&str>,
) -> Option<LensPrior> {
    let make = lookup_str(probe_fields, media_tags, &["make", "camera_make"]);
    let model = lookup_str(probe_fields, media_tags, &["model", "camera_model"]);
    let lens_label = lookup_str(
        probe_fields,
        media_tags,
        &[
            "lens_model",
            "lensmodel",
            "lens",
            "lens_info",
            "lensinfo",
            "lens_spec",
        ],
    );
    let (crop_factor, crop_desc) =
        infer_crop_factor(make.as_deref(), model.as_deref(), camera_name);

    // 1. Exact 35mm equivalent focal length from EXIF/QuickTime metadata
    if let Some(f35) = lookup_f32(
        probe_fields,
        media_tags,
        &[
            "focal_length_35mm",
            "focallengthin35mmfilm",
            "focallengthin35mmformat",
            "focal_length_in_35mm_film",
        ],
    ) && (6.0..=1500.0).contains(&f35)
    {
        let range = lens_label
            .as_deref()
            .and_then(|l| parse_lens_focal_range_mm(l, crop_factor));
        return Some(LensPrior {
            exact_mm_ff: Some(f35),
            range_mm_ff: range,
            crop_factor,
            lens_label,
            basis: format!("Metadata 35mm-eq focal length ({f35:.0}mm)"),
        });
    }

    // 2. Physical focal length × sensor crop factor
    if let Some(f_phys) = lookup_f32(
        probe_fields,
        media_tags,
        &["focal_length", "focallength", "focal_length_mm"],
    ) && (1.5..=1200.0).contains(&f_phys)
    {
        let f_ff = (f_phys * crop_factor).clamp(6.0, 1500.0);
        let range = lens_label
            .as_deref()
            .and_then(|l| parse_lens_focal_range_mm(l, crop_factor));
        return Some(LensPrior {
            exact_mm_ff: Some(f_ff),
            range_mm_ff: range,
            crop_factor,
            lens_label,
            basis: format!(
                "Metadata physical focal length ({f_phys:.1}mm × {crop_factor:.2}x {crop_desc})"
            ),
        });
    }

    // 3. Lens model zoom range or prime focal length (e.g. "FE 24-70mm F2.8", "18-55mm", "50mm")
    if let Some(label) = &lens_label
        && let Some((lo, hi)) = parse_lens_focal_range_mm(label, crop_factor)
    {
        if (hi - lo).abs() < 0.5 {
            return Some(LensPrior {
                exact_mm_ff: Some(lo),
                range_mm_ff: Some((lo, hi)),
                crop_factor,
                lens_label: Some(label.clone()),
                basis: format!("Prime lens metadata ({label} → {lo:.0}mm FF eq.)"),
            });
        }
        return Some(LensPrior {
            exact_mm_ff: None,
            range_mm_ff: Some((lo, hi)),
            crop_factor,
            lens_label: Some(label.clone()),
            basis: format!(
                "Zoom lens range prior ({label} → {lo:.0}–{hi:.0}mm FF eq., {crop_desc})"
            ),
        });
    }

    // 4. Built-in fixed-lens camera priors when video container lacks focal tags
    let combined = format!(
        "{} {} {}",
        make.as_deref().unwrap_or(""),
        model.as_deref().unwrap_or(""),
        camera_name.unwrap_or("")
    )
    .to_ascii_lowercase();

    if combined.contains("zv-1") || combined.contains("zv1") {
        return Some(LensPrior {
            exact_mm_ff: None,
            range_mm_ff: Some((24.0, 70.0)),
            crop_factor: 2.72,
            lens_label: Some("Built-in 24-70mm eq. (Sony ZV-1)".into()),
            basis: "Sony ZV-1 built-in 24–70mm FF equivalent zoom prior".into(),
        });
    }
    if combined.contains("osmo nano") {
        return Some(LensPrior {
            exact_mm_ff: None,
            range_mm_ff: Some((13.0, 20.0)),
            crop_factor: 1.0,
            lens_label: Some("Built-in Ultra-Wide (DJI Osmo Nano)".into()),
            basis: "DJI Osmo Nano built-in ultra-wide lens prior (13–20mm FF eq.)".into(),
        });
    }
    if combined.contains("hdzero") || combined.contains("fpv") {
        return Some(LensPrior {
            exact_mm_ff: None,
            range_mm_ff: Some((12.0, 22.0)),
            crop_factor: 1.0,
            lens_label: Some("FPV Ultra-Wide".into()),
            basis: "FPV camera ultra-wide prior (12–22mm FF eq.)".into(),
        });
    }

    None
}

/// Fuses an optional metadata prior with an optional visual video signal into a final
/// 35mm full-frame equivalent [`LensEstimate`].
#[must_use]
pub fn fuse_lens_estimate(
    prior: Option<&LensPrior>,
    visual: Option<&VisualLensSignal>,
) -> Option<LensEstimate> {
    // 1. Exact focal length from metadata always wins (with visual agreement note if present).
    if let Some(p) = prior
        && let Some(exact) = p.exact_mm_ff
    {
        let f = exact.clamp(8.0, 1200.0);
        let lo = (f * 0.97).max(8.0);
        let hi = (f * 1.03).min(1200.0);
        let evidence = if let Some(v) = visual.filter(|v| v.confidence >= 0.2) {
            format!(
                "{} (visual video estimate: ~{:.0}mm FF eq.)",
                p.basis, v.focal_mm_ff
            )
        } else {
            p.basis.clone()
        };
        return Some(LensEstimate {
            focal_mm_ff: round1(f),
            focal_min_mm_ff: round1(lo),
            focal_max_mm_ff: round1(hi),
            horizontal_fov_deg: round1(horizontal_fov_deg(f)),
            angle_class: LensAngleClass::from_focal_mm_ff(f),
            source: LensEstimateSource::MetadataExact,
            prior_range_mm_ff: p.range_mm_ff,
            crop_factor: p.crop_factor,
            lens_label: p.lens_label.clone(),
            confidence: 0.98,
            evidence,
        });
    }

    // 2. Metadata range prior + visual video estimate -> Bayesian log-focal fusion!
    if let Some(p) = prior
        && let Some((prior_lo, prior_hi)) = p.range_mm_ff
    {
        let lo = prior_lo.clamp(8.0, 1200.0);
        let hi = prior_hi.clamp(lo, 1200.0);
        if let Some(v) = visual.filter(|v| v.confidence >= 0.15 && v.focal_mm_ff.is_finite()) {
            let ln_lo = lo.ln();
            let ln_hi = hi.ln();
            let mu_p = f32::midpoint(ln_lo, ln_hi);
            let sigma_p = ((ln_hi - ln_lo) * 0.34).max(0.18);

            let v_f = v.focal_mm_ff.clamp(8.0, 1200.0);
            let mu_v = v_f.ln();
            // Higher visual confidence -> tighter visual variance (dominates within the range prior).
            let sigma_v = (0.55 - 0.38 * v.confidence.clamp(0.0, 1.0)).clamp(0.15, 0.55);

            let prec_p = 1.0 / (sigma_p * sigma_p);
            let prec_v = 1.0 / (sigma_v * sigma_v);
            let post_mu = (mu_p * prec_p + mu_v * prec_v) / (prec_p + prec_v);
            let post_sigma = (1.0 / (prec_p + prec_v)).sqrt();

            // Respect physical zoom envelope `[lo, hi]`.
            let fused_f = post_mu.exp().clamp(lo, hi);
            let fused_lo = (post_mu - post_sigma).exp().clamp(lo, fused_f);
            let fused_hi = (post_mu + post_sigma).exp().clamp(fused_f, hi);
            let conf = (0.45 + 0.45 * v.confidence.clamp(0.0, 1.0)).clamp(0.45, 0.90);

            return Some(LensEstimate {
                focal_mm_ff: round1(fused_f),
                focal_min_mm_ff: round1(fused_lo),
                focal_max_mm_ff: round1(fused_hi),
                horizontal_fov_deg: round1(horizontal_fov_deg(fused_f)),
                angle_class: LensAngleClass::from_focal_mm_ff(fused_f),
                source: LensEstimateSource::VisualWithMetadataPrior,
                prior_range_mm_ff: Some((round1(lo), round1(hi))),
                crop_factor: p.crop_factor,
                lens_label: p.lens_label.clone(),
                confidence: round2(conf),
                evidence: format!(
                    "Fused video cues (~{:.0}mm, {} pan fits) with {}",
                    v_f, v.pan_samples, p.basis
                ),
            });
        }

        // Metadata range only (no visual signal yet)
        let geo_mean = (lo * hi).sqrt();
        return Some(LensEstimate {
            focal_mm_ff: round1(geo_mean),
            focal_min_mm_ff: round1(lo),
            focal_max_mm_ff: round1(hi),
            horizontal_fov_deg: round1(horizontal_fov_deg(geo_mean)),
            angle_class: LensAngleClass::from_focal_mm_ff(geo_mean),
            source: LensEstimateSource::MetadataRangeOnly,
            prior_range_mm_ff: Some((round1(lo), round1(hi))),
            crop_factor: p.crop_factor,
            lens_label: p.lens_label.clone(),
            confidence: 0.50,
            evidence: format!("{} (run clip analysis to narrow within range)", p.basis),
        });
    }

    // 3. Visual-only estimate (e.g. interchangeable manual lens with no EXIF lens metadata)
    let v = visual.filter(|v| v.focal_mm_ff.is_finite() && v.confidence > 0.05)?;
    let f = v.focal_mm_ff.clamp(10.0, 600.0);
    let lo = v.focal_min_mm_ff.clamp(8.0, f);
    let hi = v.focal_max_mm_ff.clamp(f, 800.0);
    let crop = prior.map_or(1.0, |p| p.crop_factor);
    Some(LensEstimate {
        focal_mm_ff: round1(f),
        focal_min_mm_ff: round1(lo),
        focal_max_mm_ff: round1(hi),
        horizontal_fov_deg: round1(horizontal_fov_deg(f)),
        angle_class: LensAngleClass::from_focal_mm_ff(f),
        source: LensEstimateSource::VisualOnly,
        prior_range_mm_ff: None,
        crop_factor: crop,
        lens_label: prior.and_then(|p| p.lens_label.clone()),
        confidence: round2(v.confidence.clamp(0.0, 0.85)),
        evidence: format!(
            "Estimated visually from video ({}; {} pan/tilt perspective fits)",
            v.method, v.pan_samples
        ),
    })
}

/// Parses physical lens focal lengths or zoom ranges like `"FE 24-70mm F2.8"`, `"18-55 mm"`,
/// or `"50mm f/1.8"` and converts them to 35mm full-frame equivalent millimeters.
#[must_use]
pub fn parse_lens_focal_range_mm(label: &str, crop_factor: f32) -> Option<(f32, f32)> {
    let lower = label.to_ascii_lowercase();
    let already_eq = lower.contains("eq") || lower.contains("35mm");
    let scale = if already_eq {
        1.0
    } else {
        crop_factor.max(0.5)
    };

    // Scan tokens ending with "mm" or followed by "mm"
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let first: f32 = lower[start..i].parse().ok()?;
            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            // Check for range `A-Bmm` or `A-B mm`
            if j < bytes.len() && matches!(bytes[j], b'-' | b'~') {
                j += 1;
                while j < bytes.len() && bytes[j] == b' ' {
                    j += 1;
                }
                let s2 = j;
                while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
                    j += 1;
                }
                if j > s2
                    && let Ok(second) = lower[s2..j].parse::<f32>()
                {
                    let mut k = j;
                    while k < bytes.len() && bytes[k] == b' ' {
                        k += 1;
                    }
                    if lower[k..].starts_with("mm") && first >= 3.0 && second >= first {
                        return Some((
                            (first * scale).clamp(6.0, 1500.0),
                            (second * scale).clamp(6.0, 1500.0),
                        ));
                    }
                }
            }
            // Check for prime `Amm` or `A mm`
            if lower[j..].starts_with("mm") && (4.0..=1200.0).contains(&first) {
                let eq = (first * scale).clamp(6.0, 1500.0);
                return Some((eq, eq));
            }
        } else {
            i += 1;
        }
    }
    None
}

fn lookup_str(
    probe: Option<&BTreeMap<String, serde_json::Value>>,
    tags: Option<&BTreeMap<String, String>>,
    keys: &[&str],
) -> Option<String> {
    if let Some(map) = probe {
        for (k, v) in map {
            let lk = k.to_ascii_lowercase();
            if keys.iter().any(|want| lk == *want)
                && let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty())
            {
                return Some(s.to_owned());
            }
        }
    }
    if let Some(map) = tags {
        for (k, v) in map {
            let lk = k.to_ascii_lowercase();
            if keys.iter().any(|want| lk == *want) {
                let t = v.trim();
                if !t.is_empty() {
                    return Some(t.to_owned());
                }
            }
        }
    }
    None
}

fn lookup_f32(
    probe: Option<&BTreeMap<String, serde_json::Value>>,
    tags: Option<&BTreeMap<String, String>>,
    keys: &[&str],
) -> Option<f32> {
    let parse_str_num = |s: &str| -> Option<f32> {
        let t = s.trim().trim_end_matches("mm").trim();
        if let Some((a, b)) = t.split_once('/') {
            let num: f32 = a.trim().parse().ok()?;
            let den: f32 = b.trim().parse().ok()?;
            if den > 0.0 {
                return Some(num / den);
            }
        }
        t.split_whitespace().next()?.parse::<f32>().ok()
    };
    if let Some(map) = probe {
        for (k, v) in map {
            let lk = k.to_ascii_lowercase();
            if keys.iter().any(|want| lk == *want) {
                #[allow(clippy::cast_possible_truncation)]
                if let Some(n) = v.as_f64() {
                    return Some(n as f32);
                }
                if let Some(s) = v.as_str()
                    && let Some(n) = parse_str_num(s)
                {
                    return Some(n);
                }
            }
        }
    }
    if let Some(map) = tags {
        for (k, v) in map {
            let lk = k.to_ascii_lowercase();
            if keys.iter().any(|want| lk == *want)
                && let Some(n) = parse_str_num(v)
            {
                return Some(n);
            }
        }
    }
    None
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_zoom_ranges_and_converts_with_crop_factor() {
        let ff = parse_lens_focal_range_mm("LUMIX S 20-60mm F3.5-5.6", 1.0).unwrap();
        assert_eq!(ff, (20.0, 60.0));
        let apsc = parse_lens_focal_range_mm("E 18-55mm F3.5-5.6 OSS", 1.5).unwrap();
        assert!((apsc.0 - 27.0).abs() < 0.2 && (apsc.1 - 82.5).abs() < 0.2);
        let prime = parse_lens_focal_range_mm("FE 35mm F1.8", 1.0).unwrap();
        assert_eq!(prime, (35.0, 35.0));
    }

    #[test]
    fn fuses_zoom_range_prior_with_visual_signal_in_ff_equivalent() {
        let mut fields = BTreeMap::new();
        fields.insert("make".into(), serde_json::json!("Panasonic"));
        fields.insert("model".into(), serde_json::json!("DC-S9"));
        fields.insert(
            "lens_model".into(),
            serde_json::json!("LUMIX S 24-70mm F2.8"),
        );

        let prior = extract_lens_prior(Some(&fields), None, Some("Panasonic Lumix S9")).unwrap();
        assert_eq!(prior.range_mm_ff, Some((24.0, 70.0)));
        assert_eq!(prior.crop_factor, 1.0);

        // Visual says ~26mm wide-angle with solid confidence -> fused stays wide inside [24, 70]
        let vis_wide = VisualLensSignal {
            focal_mm_ff: 26.0,
            focal_min_mm_ff: 20.0,
            focal_max_mm_ff: 34.0,
            confidence: 0.75,
            pan_samples: 14,
            dof_gradient: 0.15,
            perspective_cue: 0.65,
            method: "pan-quadratic+dof+perspective".into(),
        };
        let est = fuse_lens_estimate(Some(&prior), Some(&vis_wide)).unwrap();
        assert_eq!(est.source, LensEstimateSource::VisualWithMetadataPrior);
        assert!((24.0..=36.0).contains(&est.focal_mm_ff), "{est:?}");
        assert!(est.focal_min_mm_ff >= 24.0 && est.focal_max_mm_ff <= 70.0);

        // Visual outlier (12mm) on a 24-70mm lens is constrained by the physical lens prior
        let vis_outlier = VisualLensSignal {
            focal_mm_ff: 12.0,
            focal_min_mm_ff: 10.0,
            focal_max_mm_ff: 16.0,
            confidence: 0.6,
            pan_samples: 5,
            dof_gradient: 0.1,
            perspective_cue: 0.8,
            method: "pan-quadratic".into(),
        };
        let clamped = fuse_lens_estimate(Some(&prior), Some(&vis_outlier)).unwrap();
        assert!(clamped.focal_mm_ff >= 22.8, "{clamped:?}");
    }

    #[test]
    fn visual_only_works_for_unreported_interchangeable_lens() {
        let vis = VisualLensSignal {
            focal_mm_ff: 85.0,
            focal_min_mm_ff: 65.0,
            focal_max_mm_ff: 115.0,
            confidence: 0.68,
            pan_samples: 12,
            dof_gradient: 0.72,
            perspective_cue: 0.18,
            method: "pan-quadratic+dof".into(),
        };
        let est = fuse_lens_estimate(None, Some(&vis)).unwrap();
        assert_eq!(est.source, LensEstimateSource::VisualOnly);
        assert_eq!(est.angle_class, LensAngleClass::Telephoto);
        assert!((est.focal_mm_ff - 85.0).abs() < 0.2);
        assert!(est.horizontal_fov_deg > 20.0 && est.horizontal_fov_deg < 28.0);
    }

    #[test]
    fn exact_physical_focal_length_applies_sensor_crop() {
        let mut fields = BTreeMap::new();
        fields.insert("make".into(), serde_json::json!("Sony"));
        fields.insert("model".into(), serde_json::json!("ZV-E10"));
        fields.insert("focal_length".into(), serde_json::json!(35.0));
        let prior = extract_lens_prior(Some(&fields), None, Some("Sony ZV-E10")).unwrap();
        let est = fuse_lens_estimate(Some(&prior), None).unwrap();
        assert_eq!(est.source, LensEstimateSource::MetadataExact);
        assert!((est.focal_mm_ff - 52.5).abs() < 0.2, "{est:?}");
        assert_eq!(est.angle_class, LensAngleClass::Standard);
    }
}
