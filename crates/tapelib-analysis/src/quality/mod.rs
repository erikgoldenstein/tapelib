//! Clip-quality projection and interpreter built cleanly on top of the generic observation model.
//!
//! Re-exports the legacy `tapelib_core::analysis` DTOs during incremental migration so there is
//! never a duplicate DTO definition or a Cargo dependency cycle.

pub mod interpreter;
pub mod projection;

pub use tapelib_core::analysis::{
    ActivityKind, ApplyPolicy, ArtifactBreakdown, CLIP_QUALITY_ANALYZER, CLIP_QUALITY_RECIPE,
    CLIP_QUALITY_VERSION, CameraMode, ClipAnalysis, ClipAnalysisSummary, MetricRange,
    MoveDirection, Proposal as LegacyQualityProposal, QualityBand, SegmentConfidence,
    SegmentDynamics, SegmentObservation, SelectFilter, SelectLens, SelectMoment, TimeWindow,
    UnobservableReason,
};

pub const QUALITY_ANALYZER_ID: &str = CLIP_QUALITY_ANALYZER;
pub const QUALITY_ANALYZER_VERSION: u32 = CLIP_QUALITY_VERSION;
pub const QUALITY_PROJECTION_VERSION: u32 = 2;
pub const QUALITY_INTERPRETER_VERSION: u32 = 2;
