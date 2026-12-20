//! Layout properties the assessment relies on (docs/layout-assessment.md): what a crash leaves
//! visible inside `originals`, and that deduplicated manifests only ever point one level deep,
//! to a sealed ingest that holds the bytes.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::SignedDuration;
use tapelib_core::event::AgentClock;
use tapelib_core::protection::{FailureDomain, Location, Policy};
use tapelib_ports::{NoImmutability, SystemClock};
use tapelib_source_folder::FolderSource;
use tapelib_store::{Archive, Config};

fn open(root: &Path) -> Archive {
    let cfg = Config {
        root: root.to_owned(),
        location: Location {
            id: "nas".into(),
            device: "nas".into(),
            domain: FailureDomain::Home,
            max_age: SignedDuration::from_hours(24 * 7),
        },
        store_kind: "local".into(),
        actor: "test".into(),
        policy: Policy::default(),
    };
    Archive::open(cfg, Box::new(NoImmutability), Arc::new(SystemClock)).unwrap()
}

fn write(dir: &Path, files: &[(&str, &[u8])]) -> FolderSource {
    for (p, b) in files {
        let f = dir.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b).unwrap();
    }
    FolderSource::new(dir, "card").assume_read_only()
}

fn ingest(a: &mut Archive, src: &FolderSource) -> Result<(), tapelib_ingest::Error> {
    tapelib_ingest::ingest(&mut [a], src, &AgentClock::default()).map(|_| ())
}

fn ingest_dirs(a: &Archive) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(a.originals().join("ingests"))
        .map(|r| r.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// Today the seal builds the ingest folder in place, `SEALED` last. A crash before the marker
/// leaves a folder without `SEALED` inside `originals` (exported read-only) until the server
/// starts again and rolls it back or completes it. Readers must treat a folder without
/// `SEALED` as not there (docs/layout-assessment.md, FMEA T16).
#[test]
fn a_crash_before_the_marker_leaves_an_unsealed_folder_until_restart() {
    let t = tempfile::tempdir().unwrap();
    let src = write(
        &t.path().join("card"),
        &[("DCIM/A.MP4", b"a"), ("DCIM/B.MP4", b"b")],
    );
    let root = t.path().join("archive");
    {
        let mut a = open(&root);
        a.failpoints.arm("seal.before_marker");
        assert!(ingest(&mut a, &src).is_err());
        let dirs = ingest_dirs(&a);
        assert_eq!(dirs.len(), 1);
        assert!(
            dirs[0].join("files/DCIM/A.MP4").exists(),
            "bytes are visible"
        );
        assert!(!dirs[0].join("SEALED").exists(), "but not sealed");
    } // the process dies here
    let mut a = open(&root);
    for (id, _) in a.open_ingests() {
        tapelib_ingest::resume(&mut a, id, &src).unwrap();
    }
    for d in ingest_dirs(&a) {
        assert!(
            d.join("SEALED").exists(),
            "{}: restart leaves no unsealed folder",
            d.display()
        );
    }
}

#[derive(serde::Deserialize)]
struct Line {
    path: String,
    content: Option<String>,
    stored: Option<String>,
}

fn manifest(dir: &Path) -> Vec<Line> {
    std::fs::read_to_string(dir.join("manifest.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// A card read three times without a format: every manifest line names the ingest that
/// holds its bytes; that ingest is sealed, holds them itself (never a further reference),
/// and the file is there. So the restore closure of any ingest is its manifest's `stored`
/// set, found from the files alone.
#[test]
fn every_dedup_reference_is_one_level_deep_to_a_sealed_holder() {
    let t = tempfile::tempdir().unwrap();
    let card = t.path().join("card");
    let mut a = open(&t.path().join("archive"));
    ingest(
        &mut a,
        &write(&card, &[("DCIM/C0001.MP4", b"one"), ("INDEX.XML", b"v1")]),
    )
    .unwrap();
    ingest(
        &mut a,
        &write(&card, &[("DCIM/C0002.MP4", b"two"), ("INDEX.XML", b"v2")]),
    )
    .unwrap();
    ingest(
        &mut a,
        &write(&card, &[("DCIM/C0003.MP4", b"three"), ("INDEX.XML", b"v3")]),
    )
    .unwrap();

    let dirs = ingest_dirs(&a);
    assert_eq!(dirs.len(), 3);
    let by_id: BTreeMap<String, PathBuf> = dirs
        .iter()
        .map(|d| {
            let n = d.file_name().unwrap().to_str().unwrap();
            (n.split_once('_').unwrap().1.to_owned(), d.clone())
        })
        .collect();
    let mut referenced = 0;
    for (id, dir) in &by_id {
        for l in manifest(dir) {
            let (Some(c), Some(s)) = (l.content, l.stored) else {
                continue;
            };
            if &s == id {
                assert!(dir.join("files").join(&l.path).is_file(), "{}", l.path);
                continue;
            }
            referenced += 1;
            let holder = by_id
                .get(&s)
                .unwrap_or_else(|| panic!("{s} not in originals"));
            assert!(holder.join("SEALED").exists());
            let held = manifest(holder)
                .into_iter()
                .find(|h| h.content.as_deref() == Some(c.as_str()))
                .unwrap();
            assert_eq!(held.stored.as_deref(), Some(s.as_str()), "one level deep");
            assert!(holder.join("files").join(&held.path).is_file());
        }
    }
    // The third read references C0001 and C0002 in two different earlier ingests.
    assert_eq!(
        referenced,
        1 + 2,
        "C0001 in the 2nd read; C0001 + C0002 in the 3rd"
    );
    let third = manifest(&dirs[2]);
    let holders: std::collections::BTreeSet<_> =
        third.iter().filter_map(|l| l.stored.clone()).collect();
    assert_eq!(
        holders.len(),
        3,
        "closure of the 3rd read = all three ingests"
    );
}
