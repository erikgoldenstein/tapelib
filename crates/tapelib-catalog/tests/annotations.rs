//! Verifies durable `annotation.accepted` and `annotation.rejected` journal replay,
//! catalog rebuild equivalence (`Catalog::dump`), and zero dependence on derived artifacts.

use tapelib_catalog::{AnnotationDecisionBody, Catalog};
use tapelib_core::event::{
    AnnotationAccepted, AnnotationEvidence, AnnotationRejected, AnnotationSource, AnnotationTarget,
    DecisionActor, RuleRef, kind,
};
use tapelib_core::id::ContentId;
use tapelib_journal::Journal;

#[test]
fn annotation_decisions_replay_and_dump_deterministically() {
    let dir = tempfile::tempdir().unwrap();
    let jdir = dir.path().join("journal");
    let (mut journal, _) = Journal::open(&jdir).unwrap();
    let cid = ContentId::of(b"clip-bytes");

    let accepted = AnnotationAccepted {
        schema: 1,
        proposal_id: "prop-001".into(),
        semantic_key: "sem-001".into(),
        kind: "location".into(),
        target: AnnotationTarget::Clip { content: cid },
        value: serde_json::json!({"lat": 47.3769, "lon": 8.5417, "accuracy_m": 8.0}),
        source: AnnotationSource::Measurement,
        interpreter: Some(RuleRef {
            id: "marker.metadata".into(),
            version: 1,
        }),
        evidence: vec![AnnotationEvidence {
            run_id: "run-deleted-later".into(),
            ordinal: 2,
        }],
        actor: DecisionActor::User {
            actor: "admin".into(),
        },
        supersedes_seq: None,
    };
    let rejected = AnnotationRejected {
        schema: 1,
        proposal_id: "prop-002".into(),
        semantic_key: "sem-002".into(),
        kind: "project".into(),
        target: AnnotationTarget::Clip { content: cid },
        actor: DecisionActor::User {
            actor: "admin".into(),
        },
        reason: Some("wrong take".into()),
        supersedes_seq: None,
    };

    // Live catalog catches up incrementally after each append.
    let live_path = dir.path().join("live.db");
    let mut live = Catalog::open(&live_path).unwrap();
    let _ = journal
        .append("test", kind::ANNOTATION_ACCEPTED, &accepted)
        .unwrap();
    live.catch_up(&jdir).unwrap();
    let _ = journal
        .append("test", kind::ANNOTATION_REJECTED, &rejected)
        .unwrap();
    live.catch_up(&jdir).unwrap();

    // Rebuilt catalog replays purely from journal (zero observation artifacts on disk).
    let rebuilt_path = dir.path().join("rebuilt.db");
    let mut rebuilt = Catalog::open(&rebuilt_path).unwrap();
    rebuilt.catch_up(&jdir).unwrap();

    assert_eq!(live.dump().unwrap(), rebuilt.dump().unwrap());
    let rows = rebuilt.annotation_decisions().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(matches!(rows[0].body, AnnotationDecisionBody::Accepted(_)));
    assert!(matches!(rows[1].body, AnnotationDecisionBody::Rejected(_)));
}
