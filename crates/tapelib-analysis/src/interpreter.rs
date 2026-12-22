//! Stage 2 pure, versioned [`Interpreter`] trait decoupled from storage, journal, and organizer.

use tapelib_core::id::ContentId;

use crate::observation::{ObservationEnvelope, RunManifest};
use crate::proposal::Proposal;

/// Read-only snapshot of one subject clip supplied to an interpreter (avoids depending on
/// `tapelib-organize` directly and keeps interpreters deterministic).
#[derive(Debug, Clone, PartialEq)]
pub struct SubjectFacts {
    pub content: ContentId,
    pub duration_s: Option<f64>,
    pub device: Option<String>,
    pub has_gps: bool,
    pub has_project: bool,
    pub tags: Vec<String>,
}

/// Summary of an already-journaled annotation decision visible to interpreters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionFact {
    pub seq: u64,
    pub proposal_id: String,
    pub semantic_key: String,
    pub kind: String,
    pub accepted: bool,
}

/// Read-only interpretation context constructed by the store/server before running interpreters.
#[derive(Debug, Clone)]
pub struct InterpretationContext<'a> {
    pub subject: &'a SubjectFacts,
    pub related: &'a [SubjectFacts],
    pub decisions: &'a [DecisionFact],
}

/// One validated observation paired with its 0-based ordinal inside its run's `observations.jsonl`.
#[derive(Debug, Clone, PartialEq)]
pub struct ObservationRecord {
    pub ordinal: u64,
    pub envelope: ObservationEnvelope,
}

/// A validated observation run fed into one or more [`Interpreter`]s.
#[derive(Debug, Clone, PartialEq)]
pub struct ObservationSet {
    pub manifest: RunManifest,
    pub records: Vec<ObservationRecord>,
}

/// Pure, versioned interpreter rule (`Observations -> Proposals`).
///
/// Interpreters have NO journal-writing or archive-mutating capability.
pub trait Interpreter: Send + Sync {
    fn id(&self) -> &'static str;
    fn version(&self) -> u32;
    /// Observation schema IDs (`"<kind>@<schema>"`) that trigger this interpreter.
    fn consumes(&self) -> &'static [&'static str];

    fn interpret(
        &self,
        context: &InterpretationContext<'_>,
        observations: &ObservationSet,
    ) -> Vec<Proposal>;
}
