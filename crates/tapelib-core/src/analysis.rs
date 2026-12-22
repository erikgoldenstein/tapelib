//! Content analysis schemas (`docs/content-analysis.md`): versioned objective per-segment
//! measurements (focus, exposure, clipping, motion speed, camera shake/jerk, impacts, scene cuts),
//! compact multi-metric library summaries, and Cutdown-inspired intent lenses (`SelectLens` /
//! `SelectFilter`) for dynamic, zero-reanalysis clip selection and rough-cut extraction.

use serde::{Deserialize, Serialize};

/// Default clip-quality analyzer identifier.
pub const CLIP_QUALITY_ANALYZER: &str = "clip-quality";
/// Current schema/algorithm version for `clip-quality`.
///
/// Version 2 replaces the coarse single-MAD heuristic with 320px top-tile subject focus,
/// 4-quadrant translational optical-flow alignment separating coherent motion from shake/jerk,
/// explicit shadow/highlight clipping, crash/impact detection, and multi-metric library strips.
pub const CLIP_QUALITY_VERSION: u32 = 2;
/// Derivative recipe name stored under `derived/analysis/<cid>/clip-quality-v1.json`.
/// Keeping the canonical recipe key while bumping [`CLIP_QUALITY_VERSION`] ensures workers and
/// hosts automatically upgrade v1 results in place without duplicating derivative entries.
pub const CLIP_QUALITY_RECIPE: &str = "clip-quality-v1";

/// Coarse technical usability band (retained for backwards compatibility; prefer intent lenses).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum QualityBand {
    Good,
    Fair,
    Poor,
}

impl QualityBand {
    /// Maps a normalized `[0.0, 1.0]` score to a band.
    #[must_use]
    pub fn from_score(score: f32) -> Self {
        if score >= 0.65 {
            Self::Good
        } else if score >= 0.40 {
            Self::Fair
        } else {
            Self::Poor
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Good => "Good",
            Self::Fair => "Fair",
            Self::Poor => "Poor",
        }
    }
}

/// One analyzed time window of a video clip (`docs/content-analysis.md` Observation).
///
/// Every metric is an objective, deterministic measurement in `0.0..=1.0` so editors can
/// dynamically filter, invert, and extract moments for any creative intent without re-analyzing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SegmentObservation {
    pub start_s: f64,
    pub end_s: f64,
    /// Technical cleanliness composite in `0.0..=1.0` (focus + exposure + low shake).
    pub quality: f32,
    pub rating: QualityBand,
    /// Subject focus sharpness in `0.0..=1.0` (top-tile edge gradient energy; immune to sky/bokeh).
    pub sharpness: f32,
    /// Exposure balance in `0.0..=1.0` (penalizes clipped shadows/highlights and extreme luma).
    pub exposure: f32,
    /// Coherent smoothness in `0.0..=1.0` (`1.0 - shake`; high during smooth FPV glides & pans).
    pub stability: f32,
    /// Camera/scene movement speed in `0.0..=1.0` (`0.0` = static, `0.4` = smooth glide/pan, `1.0` = fast action).
    #[serde(default)]
    pub motion: f32,
    /// Camera instability / jitter / tumble / crash intensity in `0.0..=1.0`.
    #[serde(default)]
    pub shake: f32,
    /// Peak frame-to-frame motion acceleration / direction-reversal spike in `0.0..=1.0`.
    #[serde(default)]
    pub jerk: f32,
    /// Mean normalized brightness in `0.0..=1.0`.
    #[serde(default)]
    pub mean_luma: f32,
    /// Fraction of pixels crushed in deep shadows (`0.0..=1.0`).
    #[serde(default)]
    pub shadow_clip: f32,
    /// Fraction of pixels blown out in highlights (`0.0..=1.0`).
    #[serde(default)]
    pub highlight_clip: f32,
    /// Normalized 10th–90th percentile luma contrast spread in `0.0..=1.0`.
    #[serde(default)]
    pub contrast: f32,
    /// True when a clean hard shot/scene cut occurs inside this window.
    #[serde(default)]
    pub scene_cut: bool,
    /// True when a sudden violent impact / crash / tumble spike occurs inside this window.
    #[serde(default)]
    pub impact: bool,
    /// Contiguous sampling span index (segments across disjoint sparse bursts have distinct
    /// span IDs and are never merged across uncovered temporal gaps).
    #[serde(default)]
    pub coverage_span: u32,
    /// Concise transparent tags describing observed traits (`sharp`, `soft-focus`, `smooth-motion`,
    /// `fast-motion`, `static`, `shaky`, `impact`, `dark`, `overexposed`, `clipped-highlights`,
    /// `scene-cut`).
    #[serde(default)]
    pub flags: Vec<String>,
}

/// A matched contiguous time span inside a clip.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TimeWindow {
    pub start_s: f64,
    pub end_s: f64,
    pub score: f32,
}

/// Per-kind apply policy (`docs/content-analysis.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum ApplyPolicy {
    #[default]
    Suggest,
    FillMissing,
    Auto,
}

/// Stage 2 interpreter proposal derived from observations (`docs/content-analysis.md`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Proposal {
    pub kind: String,
    pub scope: String,
    pub value: serde_json::Value,
    pub confidence: f32,
    pub reason: String,
    pub analyzer: String,
    pub version: u32,
    pub policy: ApplyPolicy,
}

/// Full clip analysis document stored in `derived/analysis/<cid>/clip-quality-v1.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClipAnalysis {
    pub analyzer: String,
    pub version: u32,
    pub duration_s: f64,
    pub overall_score: f32,
    pub rating: QualityBand,
    /// Concise objective profile summary (e.g. `"Focus 81% · Smooth motion · 1 impact"`).
    pub summary: String,
    /// Highest-scoring contiguous clean span, when the clip has usable footage.
    #[serde(default)]
    pub best_window: Option<TimeWindow>,
    /// Clip-level objective trait flags.
    #[serde(default)]
    pub flags: Vec<String>,
    /// Timestamps (seconds) of detected hard shot/scene cuts.
    #[serde(default)]
    pub scene_cuts: Vec<f64>,
    /// Timestamps (seconds) of detected crash/impact spikes.
    #[serde(default)]
    pub impact_times: Vec<f64>,
    /// Mean normalized scores across the clip.
    pub mean_sharpness: f32,
    pub mean_exposure: f32,
    pub mean_stability: f32,
    #[serde(default)]
    pub mean_motion: f32,
    #[serde(default)]
    pub max_motion: f32,
    #[serde(default)]
    pub mean_shake: f32,
    #[serde(default)]
    pub max_shake: f32,
    #[serde(default)]
    pub mean_luma: f32,
    #[serde(default)]
    pub mean_shadow_clip: f32,
    #[serde(default)]
    pub mean_highlight_clip: f32,
    /// Ordered time windows across the clip (rendered as multi-lane graphs under the player).
    pub segments: Vec<SegmentObservation>,
    /// Interpreter proposals derived from these observations.
    #[serde(default)]
    pub proposals: Vec<Proposal>,
}

/// Compact summary embedded in the catalog's `derivatives.made` JSON so the library overview can
/// dynamically re-score, filter, and render multi-metric sparklines for hundreds of clips live
/// under any creative intent lens without extra requests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClipAnalysisSummary {
    pub analyzer: String,
    pub version: u32,
    pub duration_s: f64,
    pub overall_score: f32,
    pub rating: QualityBand,
    pub summary: String,
    #[serde(default)]
    pub best_window: Option<TimeWindow>,
    #[serde(default)]
    pub flags: Vec<String>,
    pub scene_cut_count: u32,
    #[serde(default)]
    pub impact_count: u32,
    pub mean_sharpness: f32,
    pub mean_exposure: f32,
    pub mean_stability: f32,
    #[serde(default)]
    pub mean_motion: f32,
    #[serde(default)]
    pub max_motion: f32,
    #[serde(default)]
    pub mean_shake: f32,
    #[serde(default)]
    pub max_shake: f32,
    #[serde(default)]
    pub mean_shadow_clip: f32,
    #[serde(default)]
    pub mean_highlight_clip: f32,
    /// Compact per-segment quality bands (downsampled to at most 24 buckets).
    #[serde(default)]
    pub strip: Vec<QualityBand>,
    /// Quantized `0..=100` per-bucket focus strip (≤24 buckets) for live library lens scoring.
    #[serde(default)]
    pub focus_strip: Vec<u8>,
    /// Quantized `0..=100` per-bucket exposure strip (≤24 buckets).
    #[serde(default)]
    pub exposure_strip: Vec<u8>,
    /// Quantized `0..=100` per-bucket motion speed strip (≤24 buckets).
    #[serde(default)]
    pub motion_strip: Vec<u8>,
    /// Quantized `0..=100` per-bucket camera shake strip (≤24 buckets, peak-preserving).
    #[serde(default)]
    pub shake_strip: Vec<u8>,
    /// Quantized `0..=100` per-bucket blown-highlight fraction strip (≤24 buckets, peak-preserving).
    #[serde(default)]
    pub highlight_strip: Vec<u8>,
    /// Quantized `0..=100` per-bucket crushed-shadow fraction strip (≤24 buckets, peak-preserving).
    #[serde(default)]
    pub shadow_strip: Vec<u8>,
    /// Optional per-bucket coverage mask (`true` = observed, `false` = uncovered temporal gap).
    /// Empty means legacy dense summary (all buckets treated as observed).
    #[serde(default)]
    pub coverage_mask: Vec<bool>,
}

impl ClipAnalysis {
    /// Extracts the compact catalog summary stored in `event::Derived.made`.
    #[must_use]
    pub fn to_summary(&self) -> ClipAnalysisSummary {
        let strip = downsample_strip(&self.segments, 24);
        let focus_strip = downsample_metric(&self.segments, 24, |s| s.sharpness, false);
        let exposure_strip = downsample_metric(&self.segments, 24, |s| s.exposure, false);
        let motion_strip = downsample_metric(&self.segments, 24, |s| s.motion, false);
        // Preserve peak shake & clipping per bucket so short spikes never average away!
        let shake_strip = downsample_metric(&self.segments, 24, |s| s.shake, true);
        let highlight_strip = downsample_metric(&self.segments, 24, |s| s.highlight_clip, true);
        let shadow_strip = downsample_metric(&self.segments, 24, |s| s.shadow_clip, true);
        let coverage_mask = compute_coverage_mask(&self.segments, self.duration_s, strip.len());
        ClipAnalysisSummary {
            analyzer: self.analyzer.clone(),
            version: self.version,
            duration_s: self.duration_s,
            overall_score: self.overall_score,
            rating: self.rating,
            summary: self.summary.clone(),
            best_window: self.best_window,
            flags: self.flags.clone(),
            scene_cut_count: u32::try_from(self.scene_cuts.len()).unwrap_or(u32::MAX),
            impact_count: u32::try_from(self.impact_times.len()).unwrap_or(u32::MAX),
            mean_sharpness: self.mean_sharpness,
            mean_exposure: self.mean_exposure,
            mean_stability: self.mean_stability,
            mean_motion: self.mean_motion,
            max_motion: self.max_motion,
            mean_shake: self.mean_shake,
            max_shake: self.max_shake,
            mean_shadow_clip: self.mean_shadow_clip,
            mean_highlight_clip: self.mean_highlight_clip,
            strip,
            focus_strip,
            exposure_strip,
            motion_strip,
            shake_strip,
            highlight_strip,
            shadow_strip,
            coverage_mask,
        }
    }
}

/// Creative-intent selects preset (Cutdown-inspired, zero re-analysis required).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum SelectLens {
    /// Smooth cinematic movement (FPV glides, gimbal pans): sharp, balanced, low shake, active motion.
    #[default]
    CinematicSmooth,
    /// Locked-off / tripod / talking head: sharp, balanced, very low motion and shake.
    StaticClean,
    /// High-energy dynamic action / fast flight: high motion, tolerates handheld energy.
    DynamicAction,
    /// Inverted shake/impact hunting: crashes, bumps, chaotic/shaky moments.
    CrashAndShake,
    /// Cutdown classic technical clean keepers: sharp, well-exposed, low shake (any motion).
    TechnicalClean,
}

impl SelectLens {
    pub const ALL: &[Self] = &[
        Self::CinematicSmooth,
        Self::StaticClean,
        Self::DynamicAction,
        Self::CrashAndShake,
        Self::TechnicalClean,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CinematicSmooth => "Cinematic Smooth",
            Self::StaticClean => "Static / Locked",
            Self::DynamicAction => "Fast Action",
            Self::CrashAndShake => "Crash / Shaky",
            Self::TechnicalClean => "Clean Keepers",
        }
    }

    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::CinematicSmooth => "Cinematic",
            Self::StaticClean => "Static",
            Self::DynamicAction => "Action",
            Self::CrashAndShake => "Crash/Shaky",
            Self::TechnicalClean => "Clean",
        }
    }

    #[must_use]
    pub const fn filter(self) -> SelectFilter {
        match self {
            Self::CinematicSmooth => SelectFilter {
                focus: MetricRange::new(0.45, 1.0, false),
                exposure: MetricRange::new(0.42, 1.0, false),
                motion: MetricRange::new(0.12, 0.85, false),
                shake: MetricRange::new(0.0, 0.28, false),
                highlights: MetricRange::new(0.0, 0.35, false),
                shadows: MetricRange::new(0.0, 0.40, false),
                max_clip: 0.35,
                min_duration_s: 1.0,
                handle_s: 0.5,
                impacts_only: false,
            },
            Self::StaticClean => SelectFilter {
                focus: MetricRange::new(0.50, 1.0, false),
                exposure: MetricRange::new(0.45, 1.0, false),
                motion: MetricRange::new(0.0, 0.16, false),
                shake: MetricRange::new(0.0, 0.16, false),
                highlights: MetricRange::new(0.0, 0.35, false),
                shadows: MetricRange::new(0.0, 0.40, false),
                max_clip: 0.35,
                min_duration_s: 1.0,
                handle_s: 0.5,
                impacts_only: false,
            },
            Self::DynamicAction => SelectFilter {
                focus: MetricRange::new(0.32, 1.0, false),
                exposure: MetricRange::new(0.35, 1.0, false),
                motion: MetricRange::new(0.35, 1.0, false),
                shake: MetricRange::new(0.0, 0.55, false),
                highlights: MetricRange::new(0.0, 0.45, false),
                shadows: MetricRange::new(0.0, 0.50, false),
                max_clip: 0.45,
                min_duration_s: 0.8,
                handle_s: 0.5,
                impacts_only: false,
            },
            Self::CrashAndShake => SelectFilter {
                focus: MetricRange::new(0.0, 1.0, false),
                exposure: MetricRange::new(0.0, 1.0, false),
                motion: MetricRange::new(0.0, 1.0, false),
                // Inverted: select high-shake / crash / impact moments!
                shake: MetricRange::new(0.42, 1.0, false),
                highlights: MetricRange::new(0.0, 1.0, false),
                shadows: MetricRange::new(0.0, 1.0, false),
                max_clip: 1.0,
                min_duration_s: 0.3,
                handle_s: 1.0,
                impacts_only: false,
            },
            Self::TechnicalClean => SelectFilter {
                focus: MetricRange::new(0.50, 1.0, false),
                exposure: MetricRange::new(0.45, 1.0, false),
                motion: MetricRange::new(0.0, 1.0, false),
                shake: MetricRange::new(0.0, 0.32, false),
                highlights: MetricRange::new(0.0, 0.35, false),
                shadows: MetricRange::new(0.0, 0.40, false),
                max_clip: 0.35,
                min_duration_s: 1.0,
                handle_s: 0.5,
                impacts_only: false,
            },
        }
    }
}

/// Inclusive normalized range `[min, max]` with optional inversion (select outside range).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MetricRange {
    pub min: f32,
    pub max: f32,
    pub invert: bool,
}

impl MetricRange {
    #[must_use]
    pub const fn new(min: f32, max: f32, invert: bool) -> Self {
        Self { min, max, invert }
    }

    #[must_use]
    pub fn matches(self, v: f32) -> bool {
        let inside = v >= self.min - 1e-4 && v <= self.max + 1e-4;
        if self.invert { !inside } else { inside }
    }
}

/// Full granular Cutdown-style parameter set for selecting moments from a [`ClipAnalysis`].
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SelectFilter {
    pub focus: MetricRange,
    pub exposure: MetricRange,
    pub motion: MetricRange,
    pub shake: MetricRange,
    /// Blown-highlight fraction range (`0.0..=1.0`, e.g. `0.20..=1.0` to hunt overexposed shots).
    #[serde(default = "default_unit_range")]
    pub highlights: MetricRange,
    /// Crushed-shadow fraction range (`0.0..=1.0`, e.g. `0.30..=1.0` to hunt dark/underexposed shots).
    #[serde(default = "default_unit_range")]
    pub shadows: MetricRange,
    /// Maximum tolerated shadow or highlight clip fraction (`0.0..=1.0`).
    pub max_clip: f32,
    /// Minimum contiguous moment length in seconds.
    pub min_duration_s: f64,
    /// Padding handles (seconds) added before/after each exported select.
    pub handle_s: f64,
    /// When true, only segments flagged with `impact` match.
    pub impacts_only: bool,
}

const fn default_unit_range() -> MetricRange {
    MetricRange::new(0.0, 1.0, false)
}

/// One matched contiguous moment extracted under a [`SelectFilter`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelectMoment {
    pub start_s: f64,
    pub end_s: f64,
    pub padded_start_s: f64,
    pub padded_end_s: f64,
    pub mean_focus: f32,
    pub mean_exposure: f32,
    pub mean_motion: f32,
    pub max_shake: f32,
    pub has_impact: bool,
}

impl SelectFilter {
    /// Returns true when a full [`SegmentObservation`] matches this filter.
    #[must_use]
    pub fn matches_segment(&self, seg: &SegmentObservation) -> bool {
        if self.impacts_only && !seg.impact {
            return false;
        }
        let shake = if seg.shake > 0.0 || seg.motion > 0.0 {
            seg.shake
        } else {
            // Backwards-compatible fallback for v1 records lacking `shake`.
            (1.0 - seg.stability).clamp(0.0, 1.0)
        };
        let clip_ok = seg.shadow_clip <= self.max_clip
            && seg.highlight_clip <= self.max_clip
            && self.highlights.matches(seg.highlight_clip)
            && self.shadows.matches(seg.shadow_clip);
        self.focus.matches(seg.sharpness)
            && self.exposure.matches(seg.exposure)
            && self.motion.matches(seg.motion)
            && (self.shake.matches(shake) || (self.shake.min >= 0.40 && seg.impact))
            && clip_ok
    }

    /// Evaluates a compact library [`ClipAnalysisSummary`] bucket-by-bucket, returning
    /// `(matched_bucket_flags, match_ratio_0_to_1)`.
    #[must_use]
    pub fn evaluate_summary(&self, sum: &ClipAnalysisSummary) -> (Vec<bool>, f32) {
        if self.impacts_only && sum.impact_count == 0 {
            let len = sum.focus_strip.len().max(sum.strip.len()).max(1);
            return (vec![false; len], 0.0);
        }
        let n = sum
            .focus_strip
            .len()
            .min(sum.exposure_strip.len())
            .min(sum.motion_strip.len())
            .min(sum.shake_strip.len());
        if n == 0 {
            // Graceful fallback for v1 summaries before re-analysis completes.
            let shake = (1.0 - sum.mean_stability).clamp(0.0, 1.0);
            let ok = self.focus.matches(sum.mean_sharpness)
                && self.exposure.matches(sum.mean_exposure)
                && self.shake.matches(shake)
                && self.highlights.matches(sum.mean_highlight_clip)
                && self.shadows.matches(sum.mean_shadow_clip);
            let flags = vec![ok; sum.strip.len().max(1)];
            return (flags, if ok { 1.0 } else { 0.0 });
        }
        let mut flags = Vec::with_capacity(n);
        let mut hits = 0usize;
        let mut covered = 0usize;
        for i in 0..n {
            if sum.coverage_mask.get(i).copied() == Some(false) {
                flags.push(false);
                continue;
            }
            covered += 1;
            let focus = f32::from(sum.focus_strip[i]) / 100.0;
            let exposure = f32::from(sum.exposure_strip[i]) / 100.0;
            let motion = f32::from(sum.motion_strip[i]) / 100.0;
            let shake = f32::from(sum.shake_strip[i]) / 100.0;
            let hi = sum
                .highlight_strip
                .get(i)
                .map_or(sum.mean_highlight_clip, |&v| f32::from(v) / 100.0);
            let sh = sum
                .shadow_strip
                .get(i)
                .map_or(sum.mean_shadow_clip, |&v| f32::from(v) / 100.0);
            let ok = self.focus.matches(focus)
                && self.exposure.matches(exposure)
                && self.motion.matches(motion)
                && self.shake.matches(shake)
                && self.highlights.matches(hi)
                && self.shadows.matches(sh);
            if ok {
                hits += 1;
            }
            flags.push(ok);
        }
        #[allow(clippy::cast_precision_loss)]
        let ratio = if covered == 0 {
            0.0
        } else {
            hits as f32 / covered as f32
        };
        (flags, ratio)
    }

    /// Extracts merged contiguous matching moments from a full [`ClipAnalysis`].
    /// Never merges segments across temporal gaps or disjoint sparse coverage spans.
    #[must_use]
    pub fn extract_moments(&self, analysis: &ClipAnalysis) -> Vec<SelectMoment> {
        const GAP_TOLERANCE_S: f64 = 0.25;
        let segs = &analysis.segments;
        let mut out = Vec::new();
        let mut i = 0;
        while i < segs.len() {
            if !self.matches_segment(&segs[i]) {
                i += 1;
                continue;
            }
            let start = i;
            i += 1;
            while i < segs.len()
                && self.matches_segment(&segs[i])
                && segs[i].coverage_span == segs[i - 1].coverage_span
                && segs[i].start_s <= segs[i - 1].end_s + GAP_TOLERANCE_S
            {
                i += 1;
            }
            let slice = &segs[start..i];
            let start_s = slice[0].start_s;
            let end_s = slice[slice.len() - 1].end_s;
            if end_s - start_s + 1e-6 < self.min_duration_s {
                continue;
            }
            #[allow(clippy::cast_precision_loss)]
            let n = slice.len() as f32;
            let mean_focus = slice.iter().map(|s| s.sharpness).sum::<f32>() / n;
            let mean_exposure = slice.iter().map(|s| s.exposure).sum::<f32>() / n;
            let mean_motion = slice.iter().map(|s| s.motion).sum::<f32>() / n;
            let max_shake = slice.iter().map(|s| s.shake).fold(0.0_f32, f32::max);
            let has_impact = slice.iter().any(|s| s.impact);
            out.push(SelectMoment {
                start_s,
                end_s,
                padded_start_s: (start_s - self.handle_s).max(0.0),
                padded_end_s: (end_s + self.handle_s).min(analysis.duration_s),
                mean_focus,
                mean_exposure,
                mean_motion,
                max_shake,
                has_impact,
            });
        }
        out
    }
}

fn downsample_strip(segments: &[SegmentObservation], max_buckets: usize) -> Vec<QualityBand> {
    if segments.is_empty() || max_buckets == 0 {
        return Vec::new();
    }
    if segments.len() <= max_buckets {
        return segments.iter().map(|s| s.rating).collect();
    }
    let mut out = Vec::with_capacity(max_buckets);
    for i in 0..max_buckets {
        let lo = i * segments.len() / max_buckets;
        let hi = ((i + 1) * segments.len() / max_buckets).max(lo + 1);
        #[allow(clippy::cast_precision_loss)]
        let mean = segments[lo..hi].iter().map(|s| s.quality).sum::<f32>() / (hi - lo) as f32;
        out.push(QualityBand::from_score(mean));
    }
    out
}

fn downsample_metric(
    segments: &[SegmentObservation],
    max_buckets: usize,
    get: impl Fn(&SegmentObservation) -> f32,
    use_max: bool,
) -> Vec<u8> {
    if segments.is_empty() || max_buckets == 0 {
        return Vec::new();
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let quant = |v: f32| (v.clamp(0.0, 1.0) * 100.0).round() as u8;
    if segments.len() <= max_buckets {
        return segments.iter().map(|s| quant(get(s))).collect();
    }
    let mut out = Vec::with_capacity(max_buckets);
    for i in 0..max_buckets {
        let lo = i * segments.len() / max_buckets;
        let hi = ((i + 1) * segments.len() / max_buckets).max(lo + 1);
        let val = if use_max {
            segments[lo..hi].iter().map(&get).fold(0.0_f32, f32::max)
        } else {
            #[allow(clippy::cast_precision_loss)]
            {
                segments[lo..hi].iter().map(&get).sum::<f32>() / (hi - lo) as f32
            }
        };
        out.push(quant(val));
    }
    out
}

fn compute_coverage_mask(
    segments: &[SegmentObservation],
    duration_s: f64,
    buckets: usize,
) -> Vec<bool> {
    if segments.is_empty() || buckets == 0 || duration_s <= 0.0 {
        return Vec::new();
    }
    let span_count = segments
        .iter()
        .map(|s| s.coverage_span)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let covered_s: f64 = segments
        .iter()
        .map(|s| (s.end_s - s.start_s).max(0.0))
        .sum();
    // Dense coverage: omit mask to keep legacy summaries compact.
    if span_count <= 1 && covered_s >= duration_s * 0.85 {
        return Vec::new();
    }
    #[allow(clippy::cast_precision_loss)]
    let bucket_w = duration_s / buckets as f64;
    (0..buckets)
        .map(|i| {
            #[allow(clippy::cast_precision_loss)]
            let b_start = i as f64 * bucket_w;
            let b_end = b_start + bucket_w;
            segments
                .iter()
                .any(|s| s.end_s > b_start && s.start_s < b_end)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(
        start: f64,
        end: f64,
        focus: f32,
        exp: f32,
        motion: f32,
        shake: f32,
        impact: bool,
    ) -> SegmentObservation {
        let stability = (1.0 - shake).clamp(0.0, 1.0);
        let quality = (0.4 * focus + 0.3 * exp + 0.3 * stability).clamp(0.0, 1.0);
        SegmentObservation {
            start_s: start,
            end_s: end,
            quality,
            rating: QualityBand::from_score(quality),
            sharpness: focus,
            exposure: exp,
            stability,
            motion,
            shake,
            jerk: shake,
            mean_luma: 0.5,
            shadow_clip: 0.0,
            highlight_clip: 0.0,
            contrast: 0.6,
            scene_cut: false,
            impact,
            coverage_span: 0,
            flags: Vec::new(),
        }
    }

    #[test]
    fn extract_moments_does_not_bridge_sparse_gaps() {
        let mut s1 = seg(0.0, 1.0, 0.85, 0.80, 0.45, 0.08, false);
        s1.coverage_span = 0;
        let mut s2 = seg(30.0, 31.0, 0.85, 0.80, 0.45, 0.08, false);
        s2.coverage_span = 1;
        let analysis = ClipAnalysis {
            analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
            version: CLIP_QUALITY_VERSION,
            duration_s: 60.0,
            overall_score: 0.8,
            rating: QualityBand::Good,
            summary: String::new(),
            best_window: None,
            flags: Vec::new(),
            scene_cuts: Vec::new(),
            impact_times: Vec::new(),
            mean_sharpness: 0.85,
            mean_exposure: 0.80,
            mean_stability: 0.92,
            mean_motion: 0.45,
            max_motion: 0.45,
            mean_shake: 0.08,
            max_shake: 0.08,
            mean_luma: 0.5,
            mean_shadow_clip: 0.0,
            mean_highlight_clip: 0.0,
            segments: vec![s1, s2],
            proposals: Vec::new(),
        };
        let mut f = SelectLens::CinematicSmooth.filter();
        f.min_duration_s = 0.5;
        let moments = f.extract_moments(&analysis);
        assert_eq!(
            moments.len(),
            2,
            "must not bridge a 29s gap into one moment"
        );
        assert!((moments[0].end_s - 1.0).abs() < 1e-6);
        assert!((moments[1].start_s - 30.0).abs() < 1e-6);
    }

    #[test]
    fn intent_lenses_separate_cinematic_flight_from_crash_and_dead_grass() {
        // 0..4s: smooth FPV flight (good focus, high coherent motion, low shake)
        // 4..6s: crash! (high shake + impact)
        // 6..10s: drone lying dead in crisp grass (sharp, 0 motion, 0 shake)
        let segs = vec![
            seg(0.0, 2.0, 0.80, 0.80, 0.52, 0.10, false),
            seg(2.0, 4.0, 0.82, 0.78, 0.58, 0.12, false),
            seg(4.0, 6.0, 0.30, 0.65, 0.75, 0.88, true),
            seg(6.0, 8.0, 0.95, 0.75, 0.01, 0.01, false),
            seg(8.0, 10.0, 0.95, 0.75, 0.01, 0.01, false),
        ];
        let analysis = ClipAnalysis {
            analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
            version: CLIP_QUALITY_VERSION,
            duration_s: 10.0,
            overall_score: 0.7,
            rating: QualityBand::Good,
            summary: String::new(),
            best_window: None,
            flags: Vec::new(),
            scene_cuts: Vec::new(),
            impact_times: vec![4.5],
            mean_sharpness: 0.76,
            mean_exposure: 0.75,
            mean_stability: 0.78,
            mean_motion: 0.37,
            max_motion: 0.75,
            mean_shake: 0.22,
            max_shake: 0.88,
            mean_luma: 0.5,
            mean_shadow_clip: 0.0,
            mean_highlight_clip: 0.0,
            segments: segs,
            proposals: Vec::new(),
        };

        // Cinematic Smooth picks ONLY the smooth flight (0..4s) — rejects crash AND dead grass!
        let cin = SelectLens::CinematicSmooth
            .filter()
            .extract_moments(&analysis);
        assert_eq!(cin.len(), 1);
        assert!((cin[0].start_s - 0.0).abs() < 1e-6);
        assert!((cin[0].end_s - 4.0).abs() < 1e-6);

        // Crash / Shaky picks ONLY the crash (4..6s)!
        let crash = SelectLens::CrashAndShake
            .filter()
            .extract_moments(&analysis);
        assert_eq!(crash.len(), 1);
        assert!((crash[0].start_s - 4.0).abs() < 1e-6);
        assert!((crash[0].end_s - 6.0).abs() < 1e-6);
        assert!(crash[0].has_impact);

        // Static / Locked picks ONLY the motionless segment (6..10s)!
        let stat = SelectLens::StaticClean.filter().extract_moments(&analysis);
        assert_eq!(stat.len(), 1);
        assert!((stat[0].start_s - 6.0).abs() < 1e-6);
        assert!((stat[0].end_s - 10.0).abs() < 1e-6);
    }
}
