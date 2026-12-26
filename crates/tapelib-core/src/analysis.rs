//! Content analysis schemas (`docs/content-analysis.md`): versioned objective per-segment
//! measurements (focus, exposure, clipping, motion speed, camera shake/jerk, impacts, scene cuts),
//! compact multi-metric library summaries, and Cutdown-inspired intent lenses (`SelectLens` /
//! `SelectFilter`) for dynamic, zero-reanalysis clip selection and rough-cut extraction.

use serde::{Deserialize, Serialize};

/// Default clip-quality analyzer identifier.
pub const CLIP_QUALITY_ANALYZER: &str = "clip-quality";
/// Current schema/algorithm version for `clip-quality`.
///
/// Version 3 adds an orthogonal `artifacts` axis separating analog video degradation (RF snow,
/// impulse noise, horizontal line tearing, interlacing combing, rolling static bands, signal loss,
/// chroma dropout) and digital compression artifacts (native-resolution blockiness, macroblock
/// collapse, ringing, banding), plus per-axis measurement confidence so focus, exposure, motion,
/// shake, and impacts remain independent of visual noise and compression breakup.
/// Version 4 refines shake, impact, and digital/analog artifact calibration against the 16-chapter
/// rendered edge-case suite: centered non-causal trajectory curvature with oscillation-reversal
/// gating, zoom-vs-orientation decomposition (eliminating false shake on rippling water, moving
/// foreground subjects, slow zooms, and smooth pan ease-in/out), raw-LSB stair-step banding
/// detection, architectural edge guards on blockiness/ringing, and RF-gated color dropout.
/// Version 5 adds exact similarity scale/rotation extraction (`sqrt((1+a)^2+b^2)` / `atan2(b,1+a)`),
/// time-varying zoom level tracking per segment (`zoom_level`, `zoom_rate`, `zoom_confidence`,
/// `zoom_cause`, `zoom_strip`), exact analytical Sobel×Gaussian focus noise-energy subtraction,
/// orientation-independent banding, uniqueness-guarded line-tear, flash veto before cuts, and
/// actual-PTS segmentation.
/// Version 6 separates intentional low-frequency camera motion from high-frequency oscillatory
/// shake via gated signed-velocity decomposition (9-tap binomial low-pass + per-axis repeated
/// alternating acceleration gating), replaces stateless fixed-grid RANSAC with 8×8 adaptive corner
/// multi-frame persistent-anchor tracking (template NCC, 3-step cycle consistency, shoreline band
/// protection, background identity locking, centroid-centered IRLS + analytical lever-arm
/// uncertainty, and explicit full-frame non-rigid water uncertainty), fixes OSD masking so static
/// shorelines above moving water are never erased, and widens analog FPV tracking resilience.
/// Version 7 adds zero-copy active viewport cropping (eliminating 4:3 pillarbox & 2.39:1
/// letterbox matte bars before flow/artifact analysis), continuous sequential coverage up to
/// 6 minutes (`<= 60s` 6 fps, `<= 270s` 3 fps, `<= 360s` 2 fps), native micro-pair continuity
/// bridging & overlay-hijack override (tracking thin window frames and fast 3D indoor FPV
/// flight without `Nonrigid` gaps or Betaflight OSD `(0,0)` snaps), 2×2 coarse Haar upscaled
/// CVBS RF snow / `SignalLoss` detection, NTSC/PAL colorburst dropout & horizontal rainbow
/// chroma-band detectors, and tightened 4K optical-sharpening ringing guards.
/// Version 8 adds a continuous ~15 Hz (~67 ms) optical-flow velocity spine with two-scale
/// physical decomposition (`S_fast` σ=0.17 s for quick smooth turns + tortuosity-gated `S_slow`
/// σ=0.42 s for 1.3–2.0 Hz handheld bobbing), same-field-parity 33 ms micro-pairs, 1-tick
/// shake-peak dropout bridging, and directional-coherence anti-OSD hijack rejection so quick
/// smooth maneuvers stay pure Motion while brief shakes, bumps, and crashes score high Shake.
/// Version 9 adds state-space zoom persistence under uncertainty: confidence-weighted log-scale
/// shrinkage (`dz → 0` when radial observability is low), background-switch gating, and segment
/// carry-forward so `zoom_level` holds its prior state through uncertain stretches instead of
/// jumping to `1.0×` while still reporting low `zoom_confidence` and `unknown` cause.
/// Version 10 makes analog breakup decisive over secondary DVR digital compression (multi-cue
/// analog corroboration, DVR digital attenuation on analog breakup frames, burst-aware clip
/// artifact aggregation) and eliminates false zoom on fixed-lens drones / 3D forward flight via
/// quadrant radial-expansion parallax detection and shot-level 3D-flight / analog-FPV zoom gating.
pub const CLIP_QUALITY_VERSION: u32 = 10;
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

/// Detailed breakdown of orthogonal analog and digital visual artifacts (`0.0..=1.0`, higher =
/// more severe). Every field is optional so detectors that didn't run (e.g. chroma on GRAY8) emit
/// `None` rather than a misleading `0.0`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ArtifactBreakdown {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snow: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impulse: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_tear: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combing: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_band: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_loss: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blockiness: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macroblock_collapse: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ringing: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banding: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma_noise: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_dropout: Option<f32>,
}

/// Scene activity character orthogonal to camera motion (`dynamics.activity_kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum ActivityKind {
    #[default]
    Static,
    /// Stochastic / spatially distributed world motion (water ripples, swaying leaves, rain).
    Ambient,
    /// Localized coherent moving subject(s) with a trajectory (car, person, bird).
    Subject,
    /// Both ambient background texture motion and localized moving subject(s).
    Mixed,
}

/// Explicit cause when rigid camera ego-motion is unobservable (`dynamics.cam_unobservable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum UnobservableReason {
    /// Non-rigid / deforming texture dominates frame (e.g. full-frame choppy water, foliage).
    Nonrigid,
    /// Insufficient visual structure / contrast (fog, blank wall, clear sky, blackout).
    Featureless,
    /// Extreme motion / blur exceeded trackable displacement (fast whip, FPV crash blur).
    TooFast,
    /// RF static snow / analog signal loss obscures scene.
    SignalLoss,
    /// Conflicting rigid layers / glass reflections / periodic screen overlay.
    Overlay,
}

/// Editorial camera-mode classification derived at display/query time from physical [`SegmentDynamics`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum CameraMode {
    Locked,
    Hold,
    Move,
    ShakyMove,
    Chaotic,
    Unknown,
}

/// Dominant intentional camera movement direction derived from `dynamics.move_mix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum MoveDirection {
    Pan,
    Tilt,
    Roll,
    Zoom,
    Travel,
}

/// Physical, cadence-invariant camera & scene dynamics for one timeline segment.
///
/// Stores real physical quantities rather than threshold-baked 0..1 ramps so editorial modes,
/// stabilization crop limits, and zero-reanalysis lenses can evolve without re-decoding media.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SegmentDynamics {
    /// Smooth intentional camera path speed `||dS/dt||` in frame-widths/sec (`0.25` = crosses frame in 4 s).
    pub move_speed: f32,
    /// Directional energy shares `[pan, tilt, roll, zoom, travel]` (`u8`, summing to ~255 when moving).
    pub move_mix: [u8; 5],
    /// RMS camera path deviation `||P - S||` (plus micro-pair high-freq tremor) in frame-percent (`1.0` = 1% of frame width).
    pub instability: f32,
    /// Instability energy shares `[tremor (>4Hz), sway/bob (0.7–4Hz), bumps (transient)]` (`u8`, summing to ~255 when unstable).
    pub instability_bands: [u8; 3],
    /// Estimated crop fraction (`0.0..=0.5`) a software stabilizer would need (`max|P - S|`).
    pub stab_crop: f32,
    /// Motion-compensated scene/subject activity in `0.0..=1.0` (falls back to raw temporal diff when camera is unobservable).
    pub activity: f32,
    /// Fraction of the frame (`0.0..=1.0`) exhibiting active scene motion.
    pub activity_coverage: f32,
    /// Character of scene activity (`static`, `ambient`, `subject`, `mixed`).
    pub activity_kind: ActivityKind,
    /// Camera ego-motion observability confidence (`0.0..=1.0`).
    pub cam_conf: f32,
    /// Explicit cause whenever `cam_conf` is low / camera ego-motion is unobservable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cam_unobservable: Option<UnobservableReason>,
    /// Share of frame (`0.0..=1.0`) occupied by screen-locked layers (OSD, window frame, letterbox).
    #[serde(default)]
    pub screen_locked_frac: f32,
}

impl SegmentDynamics {
    /// Derives the editorial [`CameraMode`] from physical measurements at display/query time.
    #[must_use]
    pub fn camera_mode(&self, impact: bool) -> CameraMode {
        if impact {
            return CameraMode::Chaotic;
        }
        if self.cam_unobservable == Some(UnobservableReason::TooFast) {
            return CameraMode::Chaotic;
        }
        if self.cam_conf < 0.25 || self.cam_unobservable.is_some() {
            return CameraMode::Unknown;
        }
        if self.instability >= 2.8 {
            return CameraMode::Chaotic;
        }
        let moving = self.move_speed >= 0.045;
        let shaky = self.instability >= 0.95;
        match (moving, shaky) {
            (false, false) if self.instability < 0.25 => CameraMode::Locked,
            (false, false) => CameraMode::Hold,
            (false, true) => CameraMode::Chaotic,
            (true, false) => CameraMode::Move,
            (true, true) => CameraMode::ShakyMove,
        }
    }

    /// Returns the dominant intentional camera direction when moving (`move_speed >= 0.03`).
    #[must_use]
    pub fn dominant_direction(&self) -> Option<MoveDirection> {
        let total: u32 = self.move_mix.iter().map(|&v| u32::from(v)).sum();
        if total == 0 || self.move_speed < 0.03 {
            return None;
        }
        let dirs = [
            MoveDirection::Pan,
            MoveDirection::Tilt,
            MoveDirection::Roll,
            MoveDirection::Zoom,
            MoveDirection::Travel,
        ];
        let (idx, &peak) = self.move_mix.iter().enumerate().max_by_key(|&(_, v)| v)?;
        if peak >= 40 { Some(dirs[idx]) } else { None }
    }
}

/// Per-axis measurement confidence in `0.0..=1.0`.
///
/// When RF static snow or severe breakup obscures the underlying scene, `artifacts` remains high
/// with high confidence while `sharpness`/`motion`/`shake` confidence drops near `0.0` so unknown
/// scene measurements never falsely match clean or static filters.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SegmentConfidence {
    #[serde(default = "default_one")]
    pub sharpness: f32,
    #[serde(default = "default_one")]
    pub exposure: f32,
    #[serde(default = "default_one")]
    pub motion: f32,
    #[serde(default = "default_one")]
    pub shake: f32,
    #[serde(default = "default_one")]
    pub artifacts: f32,
}

impl Default for SegmentConfidence {
    fn default() -> Self {
        Self {
            sharpness: 1.0,
            exposure: 1.0,
            motion: 1.0,
            shake: 1.0,
            artifacts: 1.0,
        }
    }
}

const fn default_one() -> f32 {
    1.0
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
    /// Technical cleanliness composite in `0.0..=1.0` (focus + exposure + low shake + low artifacts).
    pub quality: f32,
    pub rating: QualityBand,
    /// Subject focus sharpness in `0.0..=1.0` (multiscale structural sharpness, decoupled from noise).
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
    /// Relative magnification factor within the current contiguous shot (`1.0` = widest framing
    /// observed in the shot; e.g. `2.1` = 2.1× zoomed in). `None` when unobservable or legacy v1–v4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_level: Option<f32>,
    /// Signed logarithmic zoom rate `d(ln s)/dt` in `s⁻¹` (`+0.35` ≈ 2× zoom-in over 2 s,
    /// `-0.35` ≈ 2× zoom-out over 2 s, `0.0` = steady focal length).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_rate: Option<f32>,
    /// Radial zoom observability confidence in `0.0..=1.0` (depends on radial track spread & rigid support).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_confidence: Option<f32>,
    /// Inferred cause of observed scale change (`constant`, `consistent-with-optical`, `parallax`,
    /// `mixed`, `unknown`), keeping apparent magnification distinct from optical-vs-dolly attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_cause: Option<String>,
    /// Physical cadence-invariant camera path, instability bands, scene activity & observability.
    /// `None` for legacy v1–v5 analysis documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamics: Option<SegmentDynamics>,
    /// Orthogonal visual degradation severity in `0.0..=1.0` (`max(analog, digital)`). `None` for legacy v1/v2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<f32>,
    /// Analog video artifact family severity (`0.0..=1.0`: RF snow, impulses, line tear, combing, bands, signal loss).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analog_artifacts: Option<f32>,
    /// Digital compression artifact family severity (`0.0..=1.0`: DCT blockiness, collapse, ringing, banding).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digital_artifacts: Option<f32>,
    /// Per-detector artifact sub-scores for hover diagnostics and compound search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_detail: Option<ArtifactBreakdown>,
    /// Per-axis measurement confidence (`0.0..=1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<SegmentConfidence>,
    /// Fraction of frame pixels valid/unmasked for scene measurements (`0.0..=1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_fraction: Option<f32>,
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
    /// `scene-cut`, `analog-artifacts`, `digital-artifacts`, `signal-loss`, `noisy`, `blocky`).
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_artifacts: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_artifacts: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_analog_artifacts: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_digital_artifacts: Option<f32>,
    /// Minimum relative zoom factor observed across the clip (typically `1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_min: Option<f32>,
    /// Maximum relative zoom factor observed across the clip (e.g. `2.1` for a 2.1× zoom).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_max: Option<f32>,
    /// Total observed magnification span (`zoom_max / zoom_min`, `>= 1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_change: Option<f32>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_artifacts: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_artifacts: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_analog_artifacts: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_digital_artifacts: Option<f32>,
    /// Maximum relative zoom factor observed in the clip (`>= 1.0`, e.g. `2.1` for a 2.1× zoom).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_zoom: Option<f32>,
    /// Mean motion-compensated scene/subject activity (`0.0..=1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_activity: Option<f32>,
    /// Dominant derived camera mode across the clip (`locked`, `hold`, `move`, `shaky-move`, `chaotic`, `unknown`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_mode: Option<CameraMode>,
    /// Dominant intentional camera direction when moving (`pan`, `tilt`, `roll`, `zoom`, `travel`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dominant_move: Option<MoveDirection>,
    /// Estimated stabilization crop fraction (`0.0..=0.5`, p90 across measurable segments).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_stab_crop: Option<f32>,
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
    /// Quantized `0..=100` per-bucket overall artifact severity strip (≤24 buckets, peak-preserving). Empty for legacy v1/v2.
    #[serde(default)]
    pub artifact_strip: Vec<u8>,
    /// Quantized `0..=100` per-bucket analog artifact severity strip (≤24 buckets, peak-preserving).
    #[serde(default)]
    pub analog_strip: Vec<u8>,
    /// Quantized `0..=100` per-bucket digital artifact severity strip (≤24 buckets, peak-preserving).
    #[serde(default)]
    pub digital_strip: Vec<u8>,
    /// Quantized `0..=100` per-bucket relative zoom trajectory strip (≤24 buckets, logarithmic:
    /// `0 = 1.0×`, `50 = 2.0×`, `100 = 4.0×`). Empty for legacy v1–v4 summaries.
    #[serde(default)]
    pub zoom_strip: Vec<u8>,
    /// Quantized `0..=100` per-bucket motion-compensated scene activity strip (≤24 buckets).
    #[serde(default)]
    pub activity_strip: Vec<u8>,
    /// Optional per-bucket scene-measurability mask (`false` when RF signal loss obscures scene).
    #[serde(default)]
    pub valid_mask: Vec<bool>,
    /// Optional per-bucket coverage mask (`true` = observed, `false` = uncovered temporal gap).
    /// Empty means legacy dense summary (all buckets treated as observed).
    #[serde(default)]
    pub coverage_mask: Vec<bool>,
}

impl ClipAnalysis {
    /// Extracts the compact catalog summary stored in `analysis_summaries` (or legacy `made`).
    #[must_use]
    pub fn to_summary(&self) -> ClipAnalysisSummary {
        let buckets = self.segments.len().clamp(1, 24);
        let strip = downsample_strip_temporal(&self.segments, self.duration_s, buckets);
        let focus_strip = downsample_metric_temporal(
            &self.segments,
            self.duration_s,
            buckets,
            |s| s.sharpness,
            false,
        );
        let exposure_strip = downsample_metric_temporal(
            &self.segments,
            self.duration_s,
            buckets,
            |s| s.exposure,
            false,
        );
        let motion_strip = downsample_metric_temporal(
            &self.segments,
            self.duration_s,
            buckets,
            |s| s.motion,
            false,
        );
        // Preserve peak shake, clipping, and artifact severity per bucket so short spikes never average away!
        let shake_strip =
            downsample_metric_temporal(&self.segments, self.duration_s, buckets, |s| s.shake, true);
        let highlight_strip = downsample_metric_temporal(
            &self.segments,
            self.duration_s,
            buckets,
            |s| s.highlight_clip,
            true,
        );
        let shadow_strip = downsample_metric_temporal(
            &self.segments,
            self.duration_s,
            buckets,
            |s| s.shadow_clip,
            true,
        );
        let has_artifacts = self.segments.iter().any(|s| s.artifacts.is_some());
        let artifact_strip = if has_artifacts {
            downsample_metric_temporal(
                &self.segments,
                self.duration_s,
                buckets,
                |s| s.artifacts.unwrap_or(0.0),
                true,
            )
        } else {
            Vec::new()
        };
        let analog_strip = if has_artifacts {
            downsample_metric_temporal(
                &self.segments,
                self.duration_s,
                buckets,
                |s| s.analog_artifacts.unwrap_or(0.0),
                true,
            )
        } else {
            Vec::new()
        };
        let digital_strip = if has_artifacts {
            downsample_metric_temporal(
                &self.segments,
                self.duration_s,
                buckets,
                |s| s.digital_artifacts.unwrap_or(0.0),
                true,
            )
        } else {
            Vec::new()
        };
        let has_zoom = self.segments.iter().any(|s| s.zoom_level.is_some());
        let zoom_strip = if has_zoom {
            downsample_metric_temporal(
                &self.segments,
                self.duration_s,
                buckets,
                |s| {
                    let z = s.zoom_level.unwrap_or(1.0).max(1.0);
                    (z.log2() / 2.0).clamp(0.0, 1.0)
                },
                false,
            )
        } else {
            Vec::new()
        };
        let has_dynamics = self.segments.iter().any(|s| s.dynamics.is_some());
        let activity_strip = if has_dynamics {
            downsample_metric_temporal(
                &self.segments,
                self.duration_s,
                buckets,
                |s| s.dynamics.as_ref().map_or(0.0, |d| d.activity),
                false,
            )
        } else {
            Vec::new()
        };
        let (mean_activity, camera_mode, dominant_move, mean_stab_crop) = if has_dynamics {
            let dyn_segs: Vec<(&SegmentDynamics, bool)> = self
                .segments
                .iter()
                .filter_map(|s| s.dynamics.as_ref().map(|d| (d, s.impact)))
                .collect();
            #[allow(clippy::cast_precision_loss)]
            let act_mean = (dyn_segs.iter().map(|(d, _)| d.activity).sum::<f32>()
                / dyn_segs.len().max(1) as f32)
                .clamp(0.0, 1.0);
            let mut mode_counts = [0usize; 6];
            let mut dir_sums = [0u32; 5];
            let mut crops: Vec<f32> = Vec::new();
            for &(d, imp) in &dyn_segs {
                let m = d.camera_mode(imp);
                let mi = match m {
                    CameraMode::Locked => 0,
                    CameraMode::Hold => 1,
                    CameraMode::Move => 2,
                    CameraMode::ShakyMove => 3,
                    CameraMode::Chaotic => 4,
                    CameraMode::Unknown => 5,
                };
                mode_counts[mi] += 1;
                if d.move_speed >= 0.03 {
                    for (k, &v) in d.move_mix.iter().enumerate() {
                        dir_sums[k] = dir_sums[k].saturating_add(u32::from(v));
                    }
                }
                if d.cam_conf >= 0.25 {
                    crops.push(d.stab_crop);
                }
            }
            let modes = [
                CameraMode::Locked,
                CameraMode::Hold,
                CameraMode::Move,
                CameraMode::ShakyMove,
                CameraMode::Chaotic,
                CameraMode::Unknown,
            ];
            let best_mode = mode_counts
                .iter()
                .enumerate()
                .max_by_key(|&(_, &c)| c)
                .map(|(i, _)| modes[i]);
            let dirs = [
                MoveDirection::Pan,
                MoveDirection::Tilt,
                MoveDirection::Roll,
                MoveDirection::Zoom,
                MoveDirection::Travel,
            ];
            let best_dir = dir_sums
                .iter()
                .enumerate()
                .max_by_key(|&(_, &s)| s)
                .filter(|&(_, &s)| s >= 80)
                .map(|(i, _)| dirs[i]);
            let stab_crop = if crops.is_empty() {
                None
            } else {
                crops.sort_by(f32::total_cmp);
                let idx = ((crops.len() - 1) * 9 + 5) / 10;
                Some(crops[idx.min(crops.len() - 1)])
            };
            (Some(act_mean), best_mode, best_dir, stab_crop)
        } else {
            (None, None, None, None)
        };
        let valid_mask = compute_valid_mask(&self.segments, self.duration_s, strip.len());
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
            mean_artifacts: self.mean_artifacts,
            max_artifacts: self.max_artifacts,
            mean_analog_artifacts: self.mean_analog_artifacts,
            mean_digital_artifacts: self.mean_digital_artifacts,
            max_zoom: self.zoom_max,
            mean_activity,
            camera_mode,
            dominant_move,
            mean_stab_crop,
            strip,
            focus_strip,
            exposure_strip,
            motion_strip,
            shake_strip,
            highlight_strip,
            shadow_strip,
            artifact_strip,
            analog_strip,
            digital_strip,
            zoom_strip,
            activity_strip,
            valid_mask,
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
    /// Cutdown classic technical clean keepers: sharp, well-exposed, low shake, low artifacts.
    TechnicalClean,
    /// Hunt analog RF noise, static bands, line tearing, or digital blockiness/breakup.
    ArtifactHunt,
}

impl SelectLens {
    pub const ALL: &[Self] = &[
        Self::CinematicSmooth,
        Self::StaticClean,
        Self::DynamicAction,
        Self::CrashAndShake,
        Self::TechnicalClean,
        Self::ArtifactHunt,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CinematicSmooth => "Cinematic Smooth",
            Self::StaticClean => "Static / Locked",
            Self::DynamicAction => "Fast Action",
            Self::CrashAndShake => "Crash / Shaky",
            Self::TechnicalClean => "Clean Keepers",
            Self::ArtifactHunt => "Artifacts / Glitch",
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
            Self::ArtifactHunt => "Artifacts",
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
                artifacts: MetricRange::new(0.0, 0.45, false),
                analog_artifacts: MetricRange::new(0.0, 1.0, false),
                digital_artifacts: MetricRange::new(0.0, 1.0, false),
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
                artifacts: MetricRange::new(0.0, 0.35, false),
                analog_artifacts: MetricRange::new(0.0, 1.0, false),
                digital_artifacts: MetricRange::new(0.0, 1.0, false),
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
                artifacts: MetricRange::new(0.0, 0.65, false),
                analog_artifacts: MetricRange::new(0.0, 1.0, false),
                digital_artifacts: MetricRange::new(0.0, 1.0, false),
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
                artifacts: MetricRange::new(0.0, 1.0, false),
                analog_artifacts: MetricRange::new(0.0, 1.0, false),
                digital_artifacts: MetricRange::new(0.0, 1.0, false),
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
                artifacts: MetricRange::new(0.0, 0.30, false),
                analog_artifacts: MetricRange::new(0.0, 1.0, false),
                digital_artifacts: MetricRange::new(0.0, 1.0, false),
                max_clip: 0.35,
                min_duration_s: 1.0,
                handle_s: 0.5,
                impacts_only: false,
            },
            Self::ArtifactHunt => SelectFilter {
                focus: MetricRange::new(0.0, 1.0, false),
                exposure: MetricRange::new(0.0, 1.0, false),
                motion: MetricRange::new(0.0, 1.0, false),
                shake: MetricRange::new(0.0, 1.0, false),
                highlights: MetricRange::new(0.0, 1.0, false),
                shadows: MetricRange::new(0.0, 1.0, false),
                artifacts: MetricRange::new(0.35, 1.0, false),
                analog_artifacts: MetricRange::new(0.0, 1.0, false),
                digital_artifacts: MetricRange::new(0.0, 1.0, false),
                max_clip: 1.0,
                min_duration_s: 0.3,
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

    /// True when this range actually constrains values (not the wide-open `0..=1` default).
    #[must_use]
    pub fn is_constrained(self) -> bool {
        self.invert || self.min > 1e-4 || self.max < 1.0 - 1e-4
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
    /// Overall orthogonal visual artifact severity range (`0.0..=1.0`, higher = more degraded).
    #[serde(default = "default_unit_range")]
    pub artifacts: MetricRange,
    /// Analog artifact family range (`0.0..=1.0`: RF snow, line tear, combing, bands, signal loss).
    #[serde(default = "default_unit_range")]
    pub analog_artifacts: MetricRange,
    /// Digital compression artifact family range (`0.0..=1.0`: blockiness, collapse, ringing, banding).
    #[serde(default = "default_unit_range")]
    pub digital_artifacts: MetricRange,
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
    ///
    /// Respects per-axis measurement confidence: if a constrained scene metric (focus, exposure,
    /// motion, or shake) is unmeasurable (confidence < 0.20, e.g. during complete RF snow), the
    /// segment never falsely matches that constraint.
    #[must_use]
    pub fn matches_segment(&self, seg: &SegmentObservation) -> bool {
        if self.impacts_only && !seg.impact {
            return false;
        }
        let conf = seg.confidence.unwrap_or_default();
        if self.focus.is_constrained() && conf.sharpness < 0.20 {
            return false;
        }
        if self.exposure.is_constrained() && conf.exposure < 0.20 {
            return false;
        }
        if self.motion.is_constrained() && conf.motion < 0.20 {
            return false;
        }
        if self.shake.is_constrained() && conf.shake < 0.20 && !seg.impact {
            return false;
        }
        if self.artifacts.is_constrained() {
            match seg.artifacts {
                Some(a) => {
                    if !self.artifacts.matches(a) {
                        return false;
                    }
                }
                // Explicit artifact hunting requires measured v3 artifact data; clean-lens upper
                // ceilings degrade gracefully on un-migrated v2 runs.
                None => {
                    if self.artifacts.min > 1e-4 || self.artifacts.invert {
                        return false;
                    }
                }
            }
        }
        if self.analog_artifacts.is_constrained() {
            let Some(a) = seg.analog_artifacts else {
                return false;
            };
            if !self.analog_artifacts.matches(a) {
                return false;
            }
        }
        if self.digital_artifacts.is_constrained() {
            let Some(d) = seg.digital_artifacts else {
                return false;
            };
            if !self.digital_artifacts.matches(d) {
                return false;
            }
        }
        let shake = if seg.shake > 0.0 || seg.motion > 0.0 || seg.confidence.is_some() {
            seg.shake
        } else {
            // Backwards-compatible fallback for v1 records lacking `shake`.
            (1.0 - seg.stability).clamp(0.0, 1.0)
        };
        let clip_ok = seg.shadow_clip <= self.max_clip + 1e-4
            && seg.highlight_clip <= self.max_clip + 1e-4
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
        let scene_constrained = self.focus.is_constrained()
            || self.exposure.is_constrained()
            || self.motion.is_constrained()
            || self.shake.is_constrained();
        let n = sum
            .focus_strip
            .len()
            .min(sum.exposure_strip.len())
            .min(sum.motion_strip.len())
            .min(sum.shake_strip.len());
        if n == 0 {
            // Graceful fallback for v1 summaries before re-analysis completes.
            let shake = (1.0 - sum.mean_stability).clamp(0.0, 1.0);
            let art_ok = match sum.mean_artifacts {
                Some(a) => self.artifacts.matches(a),
                None => !self.artifacts.invert && self.artifacts.min <= 1e-4,
            };
            let an_ok = !self.analog_artifacts.is_constrained()
                || sum
                    .mean_analog_artifacts
                    .is_some_and(|a| self.analog_artifacts.matches(a));
            let dig_ok = !self.digital_artifacts.is_constrained()
                || sum
                    .mean_digital_artifacts
                    .is_some_and(|d| self.digital_artifacts.matches(d));
            let ok = self.focus.matches(sum.mean_sharpness)
                && self.exposure.matches(sum.mean_exposure)
                && self.shake.matches(shake)
                && sum.mean_highlight_clip <= self.max_clip + 1e-4
                && sum.mean_shadow_clip <= self.max_clip + 1e-4
                && self.highlights.matches(sum.mean_highlight_clip)
                && self.shadows.matches(sum.mean_shadow_clip)
                && art_ok
                && an_ok
                && dig_ok;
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
            if scene_constrained && sum.valid_mask.get(i).copied() == Some(false) {
                flags.push(false);
                continue;
            }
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
            let art_ok = if self.artifacts.is_constrained() {
                match sum.artifact_strip.get(i) {
                    Some(&v) => self.artifacts.matches(f32::from(v) / 100.0),
                    None => !self.artifacts.invert && self.artifacts.min <= 1e-4,
                }
            } else {
                true
            };
            let an_ok = if self.analog_artifacts.is_constrained() {
                sum.analog_strip
                    .get(i)
                    .is_some_and(|&v| self.analog_artifacts.matches(f32::from(v) / 100.0))
            } else {
                true
            };
            let dig_ok = if self.digital_artifacts.is_constrained() {
                sum.digital_strip
                    .get(i)
                    .is_some_and(|&v| self.digital_artifacts.matches(f32::from(v) / 100.0))
            } else {
                true
            };
            let ok = self.focus.matches(focus)
                && self.exposure.matches(exposure)
                && self.motion.matches(motion)
                && self.shake.matches(shake)
                && hi <= self.max_clip + 1e-4
                && sh <= self.max_clip + 1e-4
                && self.highlights.matches(hi)
                && self.shadows.matches(sh)
                && art_ok
                && an_ok
                && dig_ok;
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

fn downsample_strip_temporal(
    segments: &[SegmentObservation],
    duration_s: f64,
    buckets: usize,
) -> Vec<QualityBand> {
    if segments.is_empty() || buckets == 0 {
        return Vec::new();
    }
    if duration_s <= 0.0 || segments.len() <= buckets && is_dense(segments, duration_s) {
        return segments.iter().map(|s| s.rating).collect();
    }
    #[allow(clippy::cast_precision_loss)]
    let bucket_w = duration_s / buckets as f64;
    let mut out = Vec::with_capacity(buckets);
    for i in 0..buckets {
        #[allow(clippy::cast_precision_loss)]
        let b0 = i as f64 * bucket_w;
        let b1 = b0 + bucket_w;
        let mut w_sum = 0.0_f64;
        let mut v_sum = 0.0_f64;
        for s in segments {
            let ov = (s.end_s.min(b1) - s.start_s.max(b0)).max(0.0);
            if ov > 0.0 {
                w_sum += ov;
                v_sum += ov * f64::from(s.quality);
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        let mean = if w_sum > 0.0 {
            (v_sum / w_sum) as f32
        } else {
            0.0
        };
        out.push(QualityBand::from_score(mean));
    }
    out
}

fn downsample_metric_temporal(
    segments: &[SegmentObservation],
    duration_s: f64,
    buckets: usize,
    get: impl Fn(&SegmentObservation) -> f32,
    use_max: bool,
) -> Vec<u8> {
    if segments.is_empty() || buckets == 0 {
        return Vec::new();
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let quant = |v: f32| (v.clamp(0.0, 1.0) * 100.0).round() as u8;
    if duration_s <= 0.0 || segments.len() <= buckets && is_dense(segments, duration_s) {
        return segments.iter().map(|s| quant(get(s))).collect();
    }
    #[allow(clippy::cast_precision_loss)]
    let bucket_w = duration_s / buckets as f64;
    let mut out = Vec::with_capacity(buckets);
    for i in 0..buckets {
        #[allow(clippy::cast_precision_loss)]
        let b0 = i as f64 * bucket_w;
        let b1 = b0 + bucket_w;
        let mut w_sum = 0.0_f64;
        let mut v_sum = 0.0_f64;
        let mut v_max = 0.0_f32;
        for s in segments {
            let ov = (s.end_s.min(b1) - s.start_s.max(b0)).max(0.0);
            if ov > 0.0 {
                let v = get(s);
                w_sum += ov;
                v_sum += ov * f64::from(v);
                v_max = v_max.max(v);
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        let val = if w_sum <= 0.0 {
            0.0
        } else if use_max {
            v_max
        } else {
            (v_sum / w_sum) as f32
        };
        out.push(quant(val));
    }
    out
}

fn is_dense(segments: &[SegmentObservation], duration_s: f64) -> bool {
    let span_count = segments
        .iter()
        .map(|s| s.coverage_span)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let covered_s: f64 = segments
        .iter()
        .map(|s| (s.end_s - s.start_s).max(0.0))
        .sum();
    span_count <= 1 && covered_s >= duration_s * 0.85
}

fn compute_valid_mask(
    segments: &[SegmentObservation],
    duration_s: f64,
    buckets: usize,
) -> Vec<bool> {
    if segments.is_empty() || buckets == 0 || duration_s <= 0.0 {
        return Vec::new();
    }
    let has_any_invalid = segments.iter().any(|s| {
        s.confidence.is_some_and(|c| {
            c.sharpness < 0.20 && c.exposure < 0.20 && c.motion < 0.20 && c.shake < 0.20
        }) || s.valid_fraction.is_some_and(|vf| vf < 0.15)
    });
    if !has_any_invalid {
        return Vec::new();
    }
    #[allow(clippy::cast_precision_loss)]
    let bucket_w = duration_s / buckets as f64;
    (0..buckets)
        .map(|i| {
            #[allow(clippy::cast_precision_loss)]
            let b0 = i as f64 * bucket_w;
            let b1 = b0 + bucket_w;
            segments.iter().any(|s| {
                s.end_s > b0
                    && s.start_s < b1
                    && s.valid_fraction.unwrap_or(1.0) >= 0.15
                    && s.confidence.is_none_or(|c| {
                        c.sharpness >= 0.20
                            || c.exposure >= 0.20
                            || c.motion >= 0.20
                            || c.shake >= 0.20
                    })
            })
        })
        .collect()
}

fn compute_coverage_mask(
    segments: &[SegmentObservation],
    duration_s: f64,
    buckets: usize,
) -> Vec<bool> {
    if segments.is_empty() || buckets == 0 || duration_s <= 0.0 {
        return Vec::new();
    }
    // Dense coverage: omit mask to keep legacy summaries compact.
    if is_dense(segments, duration_s) {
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
            zoom_level: None,
            zoom_rate: None,
            zoom_confidence: None,
            zoom_cause: None,
            dynamics: None,
            artifacts: None,
            analog_artifacts: None,
            digital_artifacts: None,
            artifact_detail: None,
            confidence: None,
            valid_fraction: None,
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
            mean_artifacts: None,
            max_artifacts: None,
            mean_analog_artifacts: None,
            mean_digital_artifacts: None,
            zoom_min: None,
            zoom_max: None,
            zoom_change: None,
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
            mean_artifacts: None,
            max_artifacts: None,
            mean_analog_artifacts: None,
            mean_digital_artifacts: None,
            zoom_min: None,
            zoom_max: None,
            zoom_change: None,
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
