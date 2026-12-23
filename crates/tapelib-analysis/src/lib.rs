//! Pure content-analysis domain (`docs/content-analysis.md`):
//!
//! - Declarative analyzer manifests, input contracts, and canonical idempotence keys (`AnalysisKey`)
//! - Generic observation envelopes, run manifests, active pointers, and 3-level streaming validation
//! - Generalized `FieldCandidate<T>` / `ResolvedField<T>` with provenance precedence and conflict detection
//! - Pure `Interpreter` trait, deterministic `Proposal`s, and `ApplyPolicy` evaluation
//! - Unified `MarkerCodec` supporting both legacy QR formats and Marker v2 payloads
//! - `quality` projection & interpreter built cleanly on top of the generic observation model

pub mod candidate;
pub mod interpreter;
pub mod key;
pub mod lens;
pub mod manifest;
pub mod marker;
pub mod observation;
pub mod policy;
pub mod proposal;
pub mod quality;
pub mod validation;
