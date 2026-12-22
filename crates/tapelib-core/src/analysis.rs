//! Content analysis schemas (`docs/content-analysis.md`): versioned observations, per-segment
//! visual/stability/exposure scores, scene cuts, clip-level summaries for the library overview,
//! and proposals with explicit source, confidence, and apply policy.

use serde::{Deserialize, Serialize};

/// Default clip-quality analyzer identifier.
pub const CLIP_QUALITY_ANALYZER: &str = "clip-quality";
/// Current schema/algorithm version for `clip-quality`.
pub const CLIP_QUALITY_VERSION: u32 = 1;
/// Derivative recipe name stored under `derived/analysis/<cid>/clip-quality-v1.json`.
pub const CLIP_QUALITY_RECIPE: &str = "clip-quality-v1";

/// Coarse usability band for quick visual scanning in the library overview and playback bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum QualityBand {
    Good,
    Fair,
    Poor,
}

impl QualityBand {
    /// Maps a normalized `[0.0, 1.0]` quality score to a band.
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SegmentObservation {
    pub start_s: f64,
    pub end_s: f64,
    /// Composite usability score in `0.0..=1.0`.
    pub quality: f32,
    pub rating: QualityBand,
    /// Focus/sharpness score in `0.0..=1.0` (higher = crisper edges).
    pub sharpness: f32,
    /// Exposure balance score in `0.0..=1.0` (penalizes clipped blacks/highlights).
    pub exposure: f32,
    /// Camera steadiness in `0.0..=1.0` (higher = steadier framing).
    pub stability: f32,
    /// True when a shot/scene cut occurs at the start of this window.
    #[serde(default)]
    pub scene_cut: bool,
    /// Concise tags explaining why this window scored well or poorly (`sharp`, `steady`,
    /// `blurry`, `shaky`, `dark`, `overexposed`, `scene-cut`).
    #[serde(default)]
    pub flags: Vec<String>,
}

/// Best contiguous usable range inside a clip.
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
    /// One-line human-readable takeaway for clip selection.
    pub summary: String,
    /// Highest-scoring contiguous segment, when the clip has usable footage.
    #[serde(default)]
    pub best_window: Option<TimeWindow>,
    /// Clip-level flags (e.g. `sharp`, `steady`, `blurry`, `shaky`, `dark`, `overexposed`).
    #[serde(default)]
    pub flags: Vec<String>,
    /// Timestamps (seconds) of detected shot/scene cuts.
    #[serde(default)]
    pub scene_cuts: Vec<f64>,
    /// Mean normalized scores across the clip.
    pub mean_sharpness: f32,
    pub mean_exposure: f32,
    pub mean_stability: f32,
    /// Ordered time windows across the clip (rendered under the video player).
    pub segments: Vec<SegmentObservation>,
    /// Interpreter proposals derived from these observations.
    #[serde(default)]
    pub proposals: Vec<Proposal>,
}

/// Compact summary embedded in the catalog's `derivatives.made` JSON so the library overview can
/// display quality badges and mini heatmaps for hundreds of clips without reading JSON files.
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
    pub mean_sharpness: f32,
    pub mean_exposure: f32,
    pub mean_stability: f32,
    /// Compact per-segment quality bands (downsampled to at most 24 buckets) for library-card
    /// mini heatmaps.
    #[serde(default)]
    pub strip: Vec<QualityBand>,
}

impl ClipAnalysis {
    /// Extracts the compact catalog summary stored in `event::Derived.made`.
    #[must_use]
    pub fn to_summary(&self) -> ClipAnalysisSummary {
        let strip = downsample_strip(&self.segments, 24);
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
            mean_sharpness: self.mean_sharpness,
            mean_exposure: self.mean_exposure,
            mean_stability: self.mean_stability,
            strip,
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_band_thresholds_and_strip_downsampling() {
        assert_eq!(QualityBand::from_score(0.80), QualityBand::Good);
        assert_eq!(QualityBand::from_score(0.50), QualityBand::Fair);
        assert_eq!(QualityBand::from_score(0.20), QualityBand::Poor);

        let segs: Vec<SegmentObservation> = (0..48)
            .map(|i| SegmentObservation {
                start_s: f64::from(i),
                end_s: f64::from(i + 1),
                quality: if i < 24 { 0.8 } else { 0.2 },
                rating: if i < 24 {
                    QualityBand::Good
                } else {
                    QualityBand::Poor
                },
                sharpness: 0.7,
                exposure: 0.7,
                stability: 0.7,
                scene_cut: false,
                flags: Vec::new(),
            })
            .collect();
        let strip = downsample_strip(&segs, 24);
        assert_eq!(strip.len(), 24);
        assert!(strip[..12].iter().all(|b| *b == QualityBand::Good));
        assert!(strip[12..].iter().all(|b| *b == QualityBand::Poor));
    }
}
