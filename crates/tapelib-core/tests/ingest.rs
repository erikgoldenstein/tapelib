//! Spec §2: transitions only on complete evidence; IDs round-trip.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;

use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::{
    CarrierFacts, Evidence, Ingest, Manifest, ManifestFile, SealRecord, Stored, WalkAccounting,
};
use tapelib_core::protection::ManifestEntry;

fn file(path: &str, bytes: &[u8], stored: Option<Stored>) -> ManifestFile {
    ManifestFile {
        path: path.as_bytes().to_vec(),
        size: bytes.len() as u64,
        mtime_ns: Some(0),
        content: Some(ContentId::of(bytes)),
        xxh64: None,
        stored,
        error: None,
    }
}

fn walk(files: u64, dirs: u64, errors: u64) -> WalkAccounting {
    WalkAccounting {
        walked: files + dirs + errors,
        files,
        dirs,
        symlinks: 0,
        errors,
        excluded: 0,
    }
}

fn id() -> IngestId {
    IngestId::new(jiff::Timestamp::now())
}

fn staged(manifest: Manifest, w: WalkAccounting) -> Ingest<tapelib_core::ingest::Staged> {
    Ingest::detect(id(), CarrierFacts::default(), true)
        .unwrap()
        .scanned(w)
        .unwrap()
        .staged(manifest)
        .unwrap()
}

fn evidence(m: &Manifest) -> Evidence {
    let mut ev = Evidence {
        uncached: true,
        ..Evidence::default()
    };
    for f in &m.files {
        if let Some(c) = f.content {
            ev.source_reread.insert(f.path.clone(), c);
            ev.store_reread.insert(c, c);
        }
    }
    ev
}

#[test]
fn writable_carriers_are_refused() {
    assert!(Ingest::detect(id(), CarrierFacts::default(), false).is_err());
}

#[test]
fn the_walk_must_account_for_every_entry() {
    let d = Ingest::detect(id(), CarrierFacts::default(), true).unwrap();
    let bad = WalkAccounting {
        walked: 5,
        files: 3,
        dirs: 1,
        symlinks: 0,
        errors: 0,
        excluded: 0,
    };
    let e = d.scanned(bad).unwrap_err();
    assert!(e.resumable && e.reason.contains("5 walked"));
}

#[test]
fn every_check_must_pass_before_seal() {
    let known = id();
    let m = Manifest {
        files: vec![
            file("DCIM/A.MP4", b"new", Some(Stored::Here)),
            file("DCIM/B.MP4", b"old", Some(Stored::In(known))),
        ],
    };
    let ok = evidence(&m);

    // All checks pass → verified → sealed.
    let sealed = staged(m.clone(), walk(2, 1, 0))
        .verify(&ok)
        .unwrap()
        .seal(SealRecord {
            manifest_blake3: "m".into(),
            mhl_blake3: "h".into(),
            snapshot: None,
        });
    assert_eq!(sealed.state().manifest, m);
    assert!(sealed.state().reduced_guarantee.is_none());

    // Second read of the carrier differs.
    let mut ev = ok.clone();
    ev.source_reread
        .insert(b"DCIM/B.MP4".to_vec(), ContentId::of(b"flipped"));
    let e = staged(m.clone(), walk(2, 1, 0)).verify(&ev).unwrap_err();
    assert_eq!(e.paths, vec![b"DCIM/B.MP4".to_vec()]);

    // The store's re-read of a sent content differs (or is missing).
    let mut ev = ok.clone();
    ev.store_reread.clear();
    let e = staged(m.clone(), walk(2, 1, 0)).verify(&ev).unwrap_err();
    assert_eq!(
        e.paths,
        vec![b"DCIM/A.MP4".to_vec()],
        "only the content sent here needs a store re-read"
    );

    // A camera checksum mismatch.
    let mut ev = ok.clone();
    ev.camera_checksums.insert(b"DCIM/A.MP4".to_vec(), false);
    assert!(staged(m.clone(), walk(2, 1, 0)).verify(&ev).is_err());

    // Cached reads pass, but as a reduced guarantee (S1.1).
    let mut ev = ok;
    ev.uncached = false;
    let v = staged(m, walk(2, 1, 0)).verify(&ev).unwrap();
    assert!(v.state().reduced_guarantee.is_some());
}

#[test]
fn unreadable_files_are_kept_in_the_manifest_and_block_formatting() {
    let mut broken = file("DCIM/C.MP4", b"", None);
    broken.content = None;
    broken.error = Some("EIO".into());
    let m = Manifest {
        files: vec![file("DCIM/A.MP4", b"a", Some(Stored::Here)), broken],
    };
    let v = staged(m.clone(), walk(1, 1, 1))
        .verify(&evidence(&m))
        .unwrap();
    assert!(
        v.state()
            .manifest
            .protection_entries()
            .contains(&ManifestEntry::Unreadable)
    );
}

#[test]
fn a_manifest_must_match_the_walk_and_say_where_bytes_are() {
    let s = Ingest::detect(id(), CarrierFacts::default(), true)
        .unwrap()
        .scanned(walk(2, 0, 0))
        .unwrap();
    assert!(
        s.staged(Manifest {
            files: vec![file("A", b"a", Some(Stored::Here))]
        })
        .is_err()
    );
    let s = Ingest::detect(id(), CarrierFacts::default(), true)
        .unwrap()
        .scanned(walk(1, 0, 0))
        .unwrap();
    assert!(
        s.staged(Manifest {
            files: vec![file("A", b"a", None)]
        })
        .is_err()
    );
}

#[test]
fn ids_round_trip_and_sort_by_time() {
    let c = ContentId::of(b"hello");
    let s = c.to_string();
    assert!(s.starts_with("blake3-s5-"));
    assert_eq!(s.parse::<ContentId>().unwrap(), c);
    for bad in [
        "blake3-s05-00",
        "sha256-s5-ab",
        &s.replace("blake3-s5", "blake3-s6x"),
        &s[..s.len() - 1],
    ] {
        assert!(bad.parse::<ContentId>().is_err(), "{bad}");
    }
    assert_eq!(serde_json::to_string(&c).unwrap(), format!("\"{s}\""));
    assert_eq!(
        serde_json::from_str::<ContentId>(&format!("\"{s}\"")).unwrap(),
        c
    );
    assert!(serde_json::from_str::<ContentId>("\"blake3-s1-zz\"").is_err());

    let early = IngestId::new(jiff::Timestamp::from_second(1_800_000_000).unwrap());
    let late = IngestId::new(jiff::Timestamp::from_second(1_800_000_001).unwrap());
    assert!(early < late && early.to_string() < late.to_string());
    assert_eq!(early.to_string().parse::<IngestId>().unwrap(), early);
    assert_eq!(early.millis(), 1_800_000_000_000);
    let set: BTreeSet<String> = (0..100).map(|_| id().to_string()).collect();
    assert_eq!(set.len(), 100, "random part makes IDs unique");
}
