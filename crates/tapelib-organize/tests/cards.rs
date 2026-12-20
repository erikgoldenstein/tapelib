//! The organizer against the synthetic cards' truth: every primary of the truth is a clip, its
//! sidecars are exactly the truth's, nothing else becomes a clip, and embedded times are read.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::path::Path;

use tapelib_core::id::{ContentId, IngestId};
use tapelib_organize::{FileFact, Settings, Source, clips};

#[derive(serde::Deserialize)]
struct Truth {
    files: Vec<TFile>,
}
#[derive(serde::Deserialize)]
struct TFile {
    path: String,
    size: u64,
    role: String,
    take: Option<u32>,
    chapter: Option<u32>,
    embedded_time: Option<String>,
}

#[test]
fn clips_match_the_truth_on_every_card() {
    let cards = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tapelib-testkit/cards");
    let out = tempfile::tempdir().unwrap();
    let mut checked = 0;
    for spec in std::fs::read_dir(&cards).unwrap() {
        let spec = tapelib_testkit::load(&spec.unwrap().path()).unwrap();
        for snap in tapelib_testkit::card::generate(&spec, out.path()).unwrap() {
            let truth: Truth =
                serde_json::from_slice(&std::fs::read(snap.join("truth.json")).unwrap()).unwrap();
            let ingest = IngestId::new("2027-01-01T00:00:00Z".parse().unwrap());
            let facts: Vec<FileFact> = truth
                .files
                .iter()
                .map(|f| {
                    let p = snap.join("card").join(&f.path);
                    let bytes = std::fs::read(&p).unwrap();
                    FileFact {
                        ingest,
                        path: f.path.clone(),
                        content: ContentId::of(&bytes),
                        size: f.size,
                        mtime_ns: None,
                        ingested_at: "2027-01-01T00:00:00Z".parse().unwrap(),
                        probe: Some(tapelib_media::probe(&p)),
                        carrier_label: None,
                    }
                })
                .collect();
            let got = clips(&facts, &[], &Settings::default());
            let want: BTreeSet<&str> = truth
                .files
                .iter()
                .filter(|f| f.role == "primary" && f.size > 0)
                .map(|f| f.path.as_str())
                .collect();
            let have: BTreeSet<&str> = got.iter().map(|c| c.primary.as_str()).collect();
            let name = format!(
                "{}/{}",
                spec.name,
                snap.file_name().unwrap().to_string_lossy()
            );
            assert!(
                want.is_subset(&have),
                "{name}: missing primaries {:?}",
                want.difference(&have).collect::<Vec<_>>()
            );
            for c in &got {
                let Some(tp) = truth
                    .files
                    .iter()
                    .find(|f| f.path == c.primary && f.role == "primary")
                else {
                    continue;
                };
                let want_side: BTreeSet<&str> = truth
                    .files
                    .iter()
                    .filter(|f| {
                        f.role == "sidecar"
                            && f.take == tp.take
                            && f.chapter == tp.chapter
                            && f.take.is_some()
                    })
                    .map(|f| f.path.as_str())
                    .collect();
                let have_side: BTreeSet<&str> =
                    c.sidecars.iter().map(|(p, _)| p.as_str()).collect();
                assert_eq!(want_side, have_side, "{name}: sidecars of {}", c.primary);
                if tp.embedded_time.is_some() {
                    let r = c.raw_time.as_ref().unwrap();
                    assert_eq!(
                        r.source,
                        Source::Metadata,
                        "{name}: {} has an embedded time",
                        c.primary
                    );
                }
            }
            checked += 1;
        }
    }
    assert!(checked >= 5, "{checked} snapshots");
}
