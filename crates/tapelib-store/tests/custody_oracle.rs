#![allow(clippy::unwrap_used, clippy::similar_names)]

//! Independent physical-reality oracle and executable invariant tests for ADR 0017 (I1–I12).
//!
//! Unlike tests that derive expected answers from Tapelib's own catalog or hash lists, the oracle
//! tracks physical bytes on disk, committed generations, and physical copy incarnations
//! independently and verifies every Tapelib custody decision against ground truth.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use tapelib_core::event::{AgentClock, Method, Verification};
use tapelib_core::id::{ContentId, CopyId, IngestId};
use tapelib_core::protection::{FailureDomain, Level, Location, Policy};
use tapelib_ports::{FakeClock, NoImmutability};
use tapelib_source_folder::FolderSource;
use tapelib_store::custody::{
    ArchiveReader, ArchiveWriter, ReclaimRequest, ReleaseEntry, ReleaseInventory, authorize_reclaim,
};
use tapelib_store::drill::{
    resolve_inventory, restore_drill, validate_inventory_for_tree, validate_resolved_inventory,
};
use tapelib_store::generations::resolve_current;
use tapelib_store::replicate::{DestinationWriter, replicate, salvage};
use tapelib_store::{Archive, Config, Error};

const HOME: &str = "nas";
const REPLICA: &str = "replica";
const TRAVEL_A: &str = "travel-a";
const TRAVEL_B: &str = "travel-b";

fn home_loc() -> Location {
    Location {
        id: HOME.into(),
        device: "nas-dev".into(),
        domain: FailureDomain::Home,
        max_age: SignedDuration::from_hours(24 * 30),
    }
}

fn replica_loc() -> Location {
    Location {
        id: REPLICA.into(),
        device: "replica-dev".into(),
        domain: FailureDomain::Offsite,
        max_age: SignedDuration::from_hours(24 * 30),
    }
}

fn travel_loc(id: &str) -> Location {
    Location {
        id: id.into(),
        device: format!("{id}-dev"),
        domain: FailureDomain::Travel,
        max_age: SignedDuration::from_hours(24 * 30),
    }
}

fn cfg(root: &Path) -> Config {
    Config {
        root: root.to_owned(),
        location: home_loc(),
        store_kind: "local".into(),
        actor: "oracle@nas".into(),
        policy: Policy { numcopies: 2 },
    }
}

fn open_archive(root: &Path, clock: Arc<FakeClock>) -> Archive {
    let mut a = Archive::open(cfg(root), Box::new(NoImmutability), clock).unwrap();
    a.declare(replica_loc(), "replica").unwrap();
    a.declare(travel_loc(TRAVEL_A), "travel").unwrap();
    a.declare(travel_loc(TRAVEL_B), "travel").unwrap();
    a
}

fn make_card(dir: &Path, files: &[(&[u8], &[u8])]) -> FolderSource {
    fs::create_dir_all(dir).unwrap();
    for (name, bytes) in files {
        let p = dir.join(std::ffi::OsStr::from_bytes(name));
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, bytes).unwrap();
    }
    FolderSource::new(dir, "sd-card").assume_read_only()
}

fn ingest_card(a: &mut Archive, src: &FolderSource) -> tapelib_store::Sealed {
    let mut targets: [&mut dyn tapelib_ingest::Target; 1] = [a];
    tapelib_ingest::ingest(&mut targets, src, &AgentClock::default())
        .unwrap()
        .remove(0)
}

fn make_writable(p: &Path) {
    if let Ok(m) = fs::metadata(p) {
        let mut perms = m.permissions();
        perms.set_mode(0o644);
        let _ = fs::set_permissions(p, perms);
    }
}

/// I1: An unsuccessful operation cannot destroy the last known-good copy.
/// Simulates missing home payload + missing replica `SEALED` marker with intact replica bytes.
#[test]
fn i1_unsealed_replacement_preserves_intact_destination_bytes() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let dst = t.path().join("replica");
    let clock = Arc::new(FakeClock::new(
        "2026-12-25T10:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    let mut a = open_archive(&home, clock);
    let payload = b"last-good-payload-bytes";
    let card = make_card(&t.path().join("card"), &[(b"clip.mov", payload)]);
    let sealed = ingest_card(&mut a, &card);
    drop(a);

    let r1 = replicate(&home, &dst).unwrap();
    assert_eq!(r1.generation.as_deref(), Some("000001"));

    // Delete home payload AND remove replica SEALED marker (leaving intact replica payload).
    let home_file = home
        .join("originals")
        .join(&sealed.dir)
        .join("files/clip.mov");
    let dst_file = dst
        .join("originals")
        .join(&sealed.dir)
        .join("files/clip.mov");
    let dst_marker = dst.join("originals").join(&sealed.dir).join("SEALED");
    make_writable(&home_file);
    fs::remove_file(&home_file).unwrap();
    make_writable(&dst_marker);
    fs::remove_file(&dst_marker).unwrap();

    let r2 = replicate(&home, &dst).unwrap();
    assert_eq!(r2.generation.as_deref(), Some("000002"));
    assert_eq!(fs::read(&dst_file).unwrap(), payload);
    assert!(dst_marker.is_file());

    // Generation 000002 must pass a full restore drill independently.
    let inv = resolve_inventory(&dst).unwrap();
    assert_eq!(inv.generation.as_deref(), Some("000002"));
    let list = String::from_utf8(inv.b3_bytes).unwrap();
    let ids = String::from_utf8(inv.ids_bytes).unwrap();
    validate_inventory_for_tree(&dst, &list, &ids).unwrap();
    let drill_dir = tempfile::tempdir().unwrap();
    let dr = restore_drill(&dst, &list, drill_dir.path(), 1).unwrap();
    assert_eq!(dr.restored, 1);
    assert!(dr.failed.is_empty(), "{:?}", dr.failed);
}

/// I2 & I3: Every committed generation is independently restorable, and a failed update
/// preserves the previous committed generation untouched.
#[test]
fn i2_i3_failed_update_preserves_previous_committed_generation() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let dst = t.path().join("replica");
    let clock = Arc::new(FakeClock::new(
        "2026-12-25T10:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    let mut a = open_archive(&home, clock);
    let s1 = ingest_card(
        &mut a,
        &make_card(&t.path().join("c1"), &[(b"one.mov", b"clip-one")]),
    );
    let r1 = replicate(&home, &dst).unwrap();
    assert_eq!(r1.generation.as_deref(), Some("000001"));

    let s2 = ingest_card(
        &mut a,
        &make_card(&t.path().join("c2"), &[(b"two.mov", b"clip-two")]),
    );
    let s3 = ingest_card(
        &mut a,
        &make_card(&t.path().join("c3"), &[(b"three.mov", b"clip-three")]),
    );
    drop(a);

    // Damage card 2 on home; card 3 is healthy.
    let bad = home.join("originals").join(&s2.dir).join("files/two.mov");
    make_writable(&bad);
    fs::remove_file(&bad).unwrap();

    // Update must abort cleanly WITHOUT advancing CURRENT or publishing s3 into originals/.
    assert!(replicate(&home, &dst).is_err());
    let cur = resolve_current(&dst).unwrap().unwrap();
    assert_eq!(cur.manifest.id, "000001");
    assert_eq!(cur.manifest.ingests, vec![s1.dir.clone()]);
    assert!(!dst.join("originals").join(&s3.dir).exists());

    // Previous generation 000001 remains 100% drill-clean.
    let inv = resolve_inventory(&dst).unwrap();
    let list = String::from_utf8(inv.b3_bytes).unwrap();
    let ids = String::from_utf8(inv.ids_bytes).unwrap();
    validate_inventory_for_tree(&dst, &list, &ids).unwrap();
    let drill_dir = tempfile::tempdir().unwrap();
    let dr = restore_drill(&dst, &list, drill_dir.path(), 1).unwrap();
    assert_eq!(dr.restored, 1);
    assert!(dr.failed.is_empty(), "{:?}", dr.failed);
}

/// I4 & I10: Incomplete, empty, or raw-path-colliding release inventories cannot authorize
/// deletion; missing/equal-size-corrupted local payloads block release immediately.
#[test]
fn i4_i10_finalized_inventory_and_equal_size_corruption_block_release() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let src_dir = t.path().join("raw-src");
    fs::create_dir_all(&src_dir).unwrap();
    let f1 = src_dir.join(std::ffi::OsStr::from_bytes(b"clip\xfe.mov"));
    let f2 = src_dir.join(std::ffi::OsStr::from_bytes(b"clip\xff.mov"));
    fs::write(&f1, b"aaa").unwrap();
    fs::write(&f2, b"bbbbbb").unwrap();

    let clock = Arc::new(FakeClock::new(
        "2026-12-25T10:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    let mut a = open_archive(&home, clock.clone());

    // Ingest and verify both copies -> release allowed.
    let src = FolderSource::new(&src_dir, "import").assume_read_only();
    let sealed = ingest_card(&mut a, &src);
    let cids: Vec<ContentId> = a
        .catalog()
        .sealed_contents()
        .unwrap()
        .into_iter()
        .map(|(c, _)| c)
        .collect();
    assert_eq!(cids.len(), 2);
    a.record_verification(&Verification {
        location: REPLICA.into(),
        method: Method::Full,
        ok: cids.clone(),
        failed: vec![],
        tool: "test".into(),
        uncached: true,
        copy_id: None,
        generation: Some("000001".into()),
    })
    .unwrap();

    // Empty inventory must NEVER authorize release (I4).
    let empty_inv = ReleaseInventory {
        inventory_id: "empty-inv".into(),
        digest: "empty".into(),
        entries: vec![],
    };
    assert!(!a.custody().authorize_release(&empty_inv).unwrap().allowed);

    // Duplicate raw path inventory must NEVER authorize release (I4).
    let dup_inv = ReleaseInventory {
        inventory_id: "dup-inv".into(),
        digest: "dup".into(),
        entries: vec![
            ReleaseEntry {
                raw_path: b"clip\xfe.mov".to_vec(),
                display_path: "clip?.mov".into(),
                size: 3,
                content: Some(ContentId::of(b"aaa")),
                excluded: false,
                unreadable: false,
            },
            ReleaseEntry {
                raw_path: b"clip\xfe.mov".to_vec(),
                display_path: "clip?.mov".into(),
                size: 3,
                content: Some(ContentId::of(b"aaa")),
                excluded: false,
                unreadable: false,
            },
        ],
    };
    assert!(!a.custody().authorize_release(&dup_inv).unwrap().allowed);

    let rel_inv = ReleaseInventory {
        inventory_id: "fin-001".into(),
        digest: "digest-001".into(),
        entries: vec![
            ReleaseEntry {
                raw_path: b"clip\xfe.mov".to_vec(),
                display_path: "clip\u{fffd}.mov".into(),
                size: 3,
                content: Some(ContentId::of(b"aaa")),
                excluded: false,
                unreadable: false,
            },
            ReleaseEntry {
                raw_path: b"clip\xff.mov".to_vec(),
                display_path: "clip\u{fffd}.mov".into(),
                size: 6,
                content: Some(ContentId::of(b"bbbbbb")),
                excluded: false,
                unreadable: false,
            },
        ],
    };
    let ok_dec = a.custody().authorize_release(&rel_inv).unwrap();
    assert!(ok_dec.allowed, "healthy 2-copy archive must allow release");

    // Equal-size corruption on home (writable + changed bytes, same 3-byte length) MUST block
    // release immediately without waiting for a scheduled fixity pass!
    let orig_f1 = home
        .join("originals")
        .join(&sealed.dir)
        .join("files")
        .join(std::ffi::OsStr::from_bytes(b"clip\xfe.mov"));
    make_writable(&orig_f1);
    fs::write(&orig_f1, b"zzz").unwrap();

    let blocked = a.custody().authorize_release(&rel_inv).unwrap();
    assert!(!blocked.allowed, "equal-size corruption must block release");
    assert_eq!(blocked.achieved_level, Level::Ingested);

    // Offline ArchiveReader must agree identically (I12).
    let reader = ArchiveReader::open(&home, HOME, Policy { numcopies: 2 }).unwrap();
    let reader_dec = reader
        .custody(clock.now_ts())
        .authorize_release(&rel_inv)
        .unwrap();
    assert_eq!(reader_dec.allowed, blocked.allowed);
    assert_eq!(reader_dec.achieved_level, blocked.achieved_level);
}

/// I5 & I6: A retired CopyId cannot be reactivated by an old verification report; concurrent
/// unsafe reclaim is refused; fresh re-acquisition with a new CopyId + uncached Method::Full works.
#[test]
fn i5_i6_copy_lifecycle_blocks_delayed_reports_and_unsafe_reclaim() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let clock = Arc::new(FakeClock::new(
        "2026-12-25T10:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    let mut a = open_archive(&home, clock.clone());
    let _ = ingest_card(
        &mut a,
        &make_card(&t.path().join("c"), &[(b"a.mov", b"hello")]),
    );
    let cid = a.catalog().sealed_contents().unwrap()[0].0;

    let copy_a1 = CopyId::new(clock.now_ts());
    let copy_b1 = CopyId::new(clock.now_ts());
    a.record_verification(&Verification {
        location: TRAVEL_A.into(),
        method: Method::Copy,
        ok: vec![cid],
        failed: vec![],
        tool: "agent".into(),
        uncached: true,
        copy_id: Some(copy_a1),
        generation: None,
    })
    .unwrap();
    a.record_verification(&Verification {
        location: TRAVEL_B.into(),
        method: Method::Copy,
        ok: vec![cid],
        failed: vec![],
        tool: "agent".into(),
        uncached: true,
        copy_id: Some(copy_b1),
        generation: None,
    })
    .unwrap();

    // Retiring TRAVEL_A leaves nas + TRAVEL_B (2 copies -> SafeToFormat): allowed!
    let d1 = authorize_reclaim(
        &mut a,
        ReclaimRequest {
            location: TRAVEL_A.into(),
            contents: vec![cid],
            authorization_id: None,
            reason: "reclaim".into(),
            tool: "agent".into(),
        },
    )
    .unwrap();
    assert!(!d1.already_retired);
    assert_eq!(d1.retired.len(), 1);
    assert_eq!(d1.retired[0].copy_id, copy_a1);

    // Retrying TRAVEL_A reclaim is idempotent!
    let d1_retry = authorize_reclaim(
        &mut a,
        ReclaimRequest {
            location: TRAVEL_A.into(),
            contents: vec![cid],
            authorization_id: Some(d1.authorization_id),
            reason: "reclaim".into(),
            tool: "agent".into(),
        },
    )
    .unwrap();
    assert!(d1_retry.already_retired);

    // Retiring TRAVEL_B now would drop to 1 copy (Ingested) -> refused (I6)!
    assert!(matches!(
        authorize_reclaim(
            &mut a,
            ReclaimRequest {
                location: TRAVEL_B.into(),
                contents: vec![cid],
                authorization_id: None,
                reason: "reclaim".into(),
                tool: "agent".into(),
            },
        ),
        Err(Error::UnsafeReclaim { .. })
    ));

    // Delayed report carrying the retired `copy_a1` MUST be refused (I5)!
    assert!(matches!(
        a.record_verification(&Verification {
            location: TRAVEL_A.into(),
            method: Method::Full,
            ok: vec![cid],
            failed: vec![],
            tool: "agent".into(),
            uncached: true,
            copy_id: Some(copy_a1),
            generation: None,
        }),
        Err(Error::CopyRetired { .. })
    ));

    // Delayed `Method::Copy` report without a copy_id MUST also be refused (I5)!
    assert!(matches!(
        a.record_verification(&Verification {
            location: TRAVEL_A.into(),
            method: Method::Copy,
            ok: vec![cid],
            failed: vec![],
            tool: "agent".into(),
            uncached: true,
            copy_id: None,
            generation: None,
        }),
        Err(Error::CopyRetired { .. })
    ));

    // Genuine re-acquisition with a brand-new `copy_a2` + uncached `Method::Full` succeeds!
    let copy_a2 = CopyId::new(clock.now_ts());
    a.record_verification(&Verification {
        location: TRAVEL_A.into(),
        method: Method::Full,
        ok: vec![cid],
        failed: vec![],
        tool: "agent".into(),
        uncached: true,
        copy_id: Some(copy_a2),
        generation: None,
    })
    .unwrap();

    // Even AFTER `copy_a2` is active, an ancient delayed report for `copy_a1` is STILL refused!
    assert!(matches!(
        a.record_verification(&Verification {
            location: TRAVEL_A.into(),
            method: Method::Full,
            ok: vec![cid],
            failed: vec![],
            tool: "agent".into(),
            uncached: true,
            copy_id: Some(copy_a1),
            generation: None,
        }),
        Err(Error::CopyRetired { .. })
    ));
}

/// I7: Exclusive writer ownership prevents live journal repair, catalog replacement, and
/// concurrent destination replication from racing.
#[test]
fn i7_exclusive_writer_ownership_blocks_concurrent_maintenance_and_replication() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let dst = t.path().join("replica");
    let clock = Arc::new(FakeClock::new(
        "2026-12-25T10:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    let _live = open_archive(&home, clock);

    // ArchiveWriter must fail while Archive is open!
    assert!(matches!(
        ArchiveWriter::acquire(&home),
        Err(Error::Locked(_))
    ));

    // DestinationWriter must fail while another DestinationWriter holds the lock!
    let _w1 = DestinationWriter::acquire(&dst).unwrap();
    assert!(matches!(
        DestinationWriter::acquire(&dst),
        Err(Error::Locked(_))
    ));
}

/// I11: Explicit `salvage` rescues healthy ingests from a damaged source WITHOUT invalidating
/// an already-committed generation on the target!
#[test]
fn i11_salvage_never_invalidates_committed_generation() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let dst = t.path().join("replica");
    let clock = Arc::new(FakeClock::new(
        "2026-12-25T10:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    let mut a = open_archive(&home, clock);
    let _s1 = ingest_card(
        &mut a,
        &make_card(&t.path().join("c1"), &[(b"one.mov", b"one")]),
    );
    replicate(&home, &dst).unwrap();

    let s2 = ingest_card(
        &mut a,
        &make_card(&t.path().join("c2"), &[(b"two.mov", b"two")]),
    );
    let s3 = ingest_card(
        &mut a,
        &make_card(&t.path().join("c3"), &[(b"three.mov", b"three")]),
    );
    drop(a);

    // Damage card 2 on home.
    let bad = home.join("originals").join(&s2.dir).join("files/two.mov");
    make_writable(&bad);
    fs::write(&bad, b"corrupt").unwrap();

    // Salvage onto `dst` (which already holds committed generation 000001).
    let salv = salvage(&home, &dst).unwrap();
    assert!(salv.salvaged.contains(&s3.dir));
    assert_eq!(salv.skipped.len(), 1);

    // Committed generation 000001 on `dst` MUST STILL be untouched and drill-clean!
    let inv = resolve_inventory(&dst).unwrap();
    assert_eq!(inv.generation.as_deref(), Some("000001"));
    let list = String::from_utf8(inv.b3_bytes).unwrap();
    let ids = String::from_utf8(inv.ids_bytes).unwrap();
    validate_inventory_for_tree(&dst, &list, &ids).unwrap();
    let drill_dir = tempfile::tempdir().unwrap();
    let dr = restore_drill(&dst, &list, drill_dir.path(), 1).unwrap();
    assert_eq!(dr.restored, 1);
    assert!(dr.failed.is_empty(), "{:?}", dr.failed);
}

// ---------------------------------------------------------------------------
// Randomized Independent Physical-Reality Oracle (proptest, ADR 0017 §6)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum OracleOp {
    Ingest(usize),
    Replicate,
    VerifyReplica,
    SalvageToSeparate,
    DamageHome(usize),
    TravelAcquire { loc: bool, card: usize },
    TravelReclaim { loc: bool, card: usize },
    DelayedCopyReport { loc: bool, card: usize },
    Restart { rebuild_catalog: bool },
}

fn oracle_op() -> impl Strategy<Value = OracleOp> {
    prop_oneof![
        3 => (0usize..3).prop_map(OracleOp::Ingest),
        3 => Just(OracleOp::Replicate),
        3 => Just(OracleOp::VerifyReplica),
        1 => Just(OracleOp::SalvageToSeparate),
        1 => (0usize..3).prop_map(OracleOp::DamageHome),
        2 => (any::<bool>(), 0usize..3).prop_map(|(loc, card)| OracleOp::TravelAcquire { loc, card }),
        2 => (any::<bool>(), 0usize..3).prop_map(|(loc, card)| OracleOp::TravelReclaim { loc, card }),
        2 => (any::<bool>(), 0usize..3).prop_map(|(loc, card)| OracleOp::DelayedCopyReport { loc, card }),
        1 => any::<bool>().prop_map(|rebuild_catalog| OracleOp::Restart { rebuild_catalog }),
    ]
}

struct PhysicalOracle {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    replica: PathBuf,
    salvage_dir: PathBuf,
    clock: Arc<FakeClock>,
    archive: Option<Archive>,
    cards: Vec<(PathBuf, ContentId, Vec<u8>)>,
    /// Ground truth: ingests sealed on home (`ingest_id -> (dir, cid, home_file_path)`).
    home_ingests: BTreeMap<IngestId, (String, ContentId, PathBuf)>,
    /// Ground truth: last committed generation on replica (`gen_id -> set of cids`).
    committed_gen: Option<(String, BTreeSet<ContentId>)>,
    /// Ground truth: active & retired travel copy incarnations (`(loc, cid)`).
    travel_active: BTreeMap<(&'static str, ContentId), CopyId>,
    travel_retired: BTreeMap<(&'static str, ContentId), Vec<CopyId>>,
}

impl PhysicalOracle {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let replica = tmp.path().join("replica");
        let salvage_dir = tmp.path().join("salvage");
        let clock = Arc::new(FakeClock::new(
            "2026-12-25T10:00:00Z".parse::<Timestamp>().unwrap(),
        ));
        let mut cards = Vec::new();
        for i in 0..3 {
            let dir = tmp.path().join(format!("card-{i}"));
            let bytes = format!("oracle-card-{i}-unique-payload").into_bytes();
            let cid = ContentId::of(&bytes);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("clip_{i}.mov")), &bytes).unwrap();
            cards.push((dir, cid, bytes));
        }
        let archive = Some(open_archive(&home, clock.clone()));
        Self {
            _tmp: tmp,
            home,
            replica,
            salvage_dir,
            clock,
            archive,
            cards,
            home_ingests: BTreeMap::new(),
            committed_gen: None,
            travel_active: BTreeMap::new(),
            travel_retired: BTreeMap::new(),
        }
    }

    fn a(&mut self) -> &mut Archive {
        self.archive.as_mut().unwrap()
    }

    fn a_ref(&self) -> &Archive {
        self.archive.as_ref().unwrap()
    }

    /// Ground truth check: does `home` physically hold intact bytes for `cid`?
    fn home_physically_intact(&self, cid: ContentId) -> bool {
        let Some((_, _, expected)) = self.cards.iter().find(|(_, c, _)| *c == cid) else {
            return false;
        };
        self.home_ingests
            .values()
            .filter(|(_, c, _)| *c == cid)
            .any(|(_, _, p)| fs::read(p).is_ok_and(|b| b == *expected))
    }

    /// Ground truth check: is every sealed ingest on home either intact on home OR already
    /// physically intact on `replica` (I1 preserves good destination bytes against a damaged source)?
    fn all_needed_ingests_intact(&self) -> bool {
        self.home_ingests.values().all(|(rel, cid, p)| {
            let expected = &self.cards.iter().find(|(_, c, _)| c == cid).unwrap().2;
            let home_ok = fs::read(p).is_ok_and(|b| b == *expected);
            let dst_file = self
                .replica
                .join("originals")
                .join(rel)
                .join("files")
                .join(p.file_name().unwrap());
            let dst_ok = fs::read(&dst_file).is_ok_and(|b| b == *expected);
            home_ok || dst_ok
        })
    }

    /// Ground truth upper bound on how many distinct independent devices hold intact copies of `cid`.
    fn physical_max_level(&self, cid: ContentId) -> Level {
        let mut devices = 0usize;
        let mut has_home = false;
        let mut has_offsite = false;
        if self.home_physically_intact(cid) {
            devices += 1;
            has_home = true;
        }
        if self
            .committed_gen
            .as_ref()
            .is_some_and(|(_, cids)| cids.contains(&cid))
        {
            devices += 1;
            has_offsite = true;
        }
        for loc in [TRAVEL_A, TRAVEL_B] {
            if self.travel_active.contains_key(&(loc, cid)) {
                devices += 1;
            }
        }
        if devices == 0 {
            return Level::None;
        }
        if devices < 2 {
            return Level::Ingested;
        }
        if !has_home {
            return Level::TravelSafe;
        }
        if has_offsite {
            Level::Archived
        } else {
            Level::SafeToFormat
        }
    }

    fn step(&mut self, op: &OracleOp) {
        self.clock.advance(SignedDuration::from_secs(1));
        match *op {
            OracleOp::Ingest(i) => {
                let (dir, cid) = (self.cards[i].0.clone(), self.cards[i].1);
                let src = FolderSource::new(&dir, "sd-card").assume_read_only();
                let sealed = ingest_card(self.a(), &src);
                let orig = self
                    .home
                    .join("originals")
                    .join(&sealed.dir)
                    .join(format!("files/clip_{i}.mov"));
                if orig.is_file() {
                    self.home_ingests
                        .insert(sealed.ingest, (sealed.dir, cid, orig));
                }
            }
            OracleOp::Replicate => {
                let before_gen = self.committed_gen.clone();
                let should_succeed = self.all_needed_ingests_intact();
                let res = replicate(&self.home, &self.replica);
                if should_succeed {
                    let r = res.expect("intact home or preserved replica must replicate cleanly");
                    let gid = r.generation.expect("committed generation id");
                    let cids: BTreeSet<ContentId> =
                        self.home_ingests.values().map(|(_, c, _)| *c).collect();
                    // Verify every committed payload on replica still matches ground-truth bytes!
                    for (rel, cid, p) in self.home_ingests.values() {
                        let expected = &self.cards.iter().find(|(_, c, _)| c == cid).unwrap().2;
                        let dst_file = self
                            .replica
                            .join("originals")
                            .join(rel)
                            .join("files")
                            .join(p.file_name().unwrap());
                        assert_eq!(
                            fs::read(&dst_file).unwrap(),
                            *expected,
                            "I1 violated: replica payload corrupted or lost after replicate"
                        );
                    }
                    self.committed_gen = Some((gid, cids));
                } else {
                    assert!(
                        res.is_err(),
                        "damaged home must abort transactional replicate"
                    );
                    // I3: committed generation MUST NOT change on failed replication!
                    let actual_cur = resolve_current(&self.replica)
                        .unwrap()
                        .map(|g| g.manifest.id);
                    assert_eq!(actual_cur, before_gen.as_ref().map(|(id, _)| id.clone()));
                }
            }
            OracleOp::VerifyReplica => {
                if self.committed_gen.is_none() {
                    return;
                }
                let inv = resolve_inventory(&self.replica).unwrap();
                let list = String::from_utf8(inv.b3_bytes).unwrap();
                let ids = String::from_utf8(inv.ids_bytes).unwrap();
                validate_inventory_for_tree(&self.replica, &list, &ids).unwrap();
                let dr = tapelib_store::drill::verify_tree(&self.replica, &list, 1);
                let failed = tapelib_store::drill::failed_ids(&ids, &dr);
                assert!(
                    failed.is_empty(),
                    "committed generation must verify cleanly"
                );
                self.a()
                    .record_verification(&Verification {
                        location: REPLICA.into(),
                        method: Method::Full,
                        ok: dr.ok,
                        failed,
                        tool: "oracle-verifier".into(),
                        uncached: true,
                        copy_id: None,
                        generation: inv.generation,
                    })
                    .unwrap();
            }
            OracleOp::SalvageToSeparate => {
                let _ = salvage(&self.home, &self.salvage_dir).unwrap();
                // I11: salvaging onto replica too must NEVER affect replica's committed generation!
                let before = resolve_current(&self.replica)
                    .unwrap()
                    .map(|g| g.manifest.id);
                let _ = salvage(&self.home, &self.replica).unwrap();
                let after = resolve_current(&self.replica)
                    .unwrap()
                    .map(|g| g.manifest.id);
                assert_eq!(before, after, "I11: salvage must never alter CURRENT");
            }
            OracleOp::DamageHome(i) => {
                let cid = self.cards[i].1;
                let paths: Vec<PathBuf> = self
                    .home_ingests
                    .values()
                    .filter(|(_, c, _)| *c == cid)
                    .map(|(_, _, p)| p.clone())
                    .collect();
                for p in paths {
                    if p.is_file() {
                        make_writable(&p);
                        let mut b = fs::read(&p).unwrap();
                        b[0] ^= 0xff;
                        fs::write(&p, &b).unwrap();
                    }
                }
            }
            OracleOp::TravelAcquire { loc, card } => {
                let loc_id = if loc { TRAVEL_A } else { TRAVEL_B };
                let cid = self.cards[card].1;
                if !self.home_ingests.values().any(|(_, c, _)| *c == cid) {
                    return;
                }
                let copy_id = CopyId::new(self.clock.now_ts());
                self.a()
                    .record_verification(&Verification {
                        location: loc_id.into(),
                        method: Method::Full,
                        ok: vec![cid],
                        failed: vec![],
                        tool: "oracle-agent".into(),
                        uncached: true,
                        copy_id: Some(copy_id),
                        generation: None,
                    })
                    .unwrap();
                if let Some(old) = self.travel_active.insert((loc_id, cid), copy_id) {
                    self.travel_retired
                        .entry((loc_id, cid))
                        .or_default()
                        .push(old);
                }
            }
            OracleOp::TravelReclaim { loc, card } => {
                let loc_id = if loc { TRAVEL_A } else { TRAVEL_B };
                let cid = self.cards[card].1;
                let res = authorize_reclaim(
                    self.a(),
                    ReclaimRequest {
                        location: loc_id.into(),
                        contents: vec![cid],
                        authorization_id: None,
                        reason: "reclaim".into(),
                        tool: "oracle-agent".into(),
                    },
                );
                if let Ok(dec) = res {
                    if let Some(old) = self.travel_active.remove(&(loc_id, cid)) {
                        self.travel_retired
                            .entry((loc_id, cid))
                            .or_default()
                            .push(old);
                    }
                    // I6: after a fresh retirement, claimed level must remain >= SafeToFormat.
                    if !dec.already_retired {
                        assert!(
                            dec.remaining_level >= Level::SafeToFormat,
                            "I6 violated: reclaimed while remaining level {:?}",
                            dec.remaining_level
                        );
                    }
                }
            }
            OracleOp::DelayedCopyReport { loc, card } => {
                let loc_id = if loc { TRAVEL_A } else { TRAVEL_B };
                let cid = self.cards[card].1;
                if let Some(retired_id) = self
                    .travel_retired
                    .get(&(loc_id, cid))
                    .and_then(|v| v.first())
                    .copied()
                {
                    // I5: ANY delayed report for a retired CopyId MUST be refused!
                    let res = self.a().record_verification(&Verification {
                        location: loc_id.into(),
                        method: Method::Full,
                        ok: vec![cid],
                        failed: vec![],
                        tool: "oracle-delayed".into(),
                        uncached: true,
                        copy_id: Some(retired_id),
                        generation: None,
                    });
                    assert!(
                        matches!(res, Err(Error::CopyRetired { .. })),
                        "I5 violated: retired copy {retired_id} was accepted: {res:?}"
                    );
                }
            }
            OracleOp::Restart { rebuild_catalog } => {
                let before: BTreeMap<ContentId, Level> = self
                    .cards
                    .iter()
                    .map(|(_, c, _)| (*c, self.a_ref().custody().assess_content(*c).unwrap().level))
                    .collect();
                self.archive = None;
                if rebuild_catalog {
                    ArchiveWriter::acquire(&self.home)
                        .unwrap()
                        .rebuild_catalog(true)
                        .unwrap();
                }
                self.archive = Some(open_archive(&self.home, self.clock.clone()));
                let after: BTreeMap<ContentId, Level> = self
                    .cards
                    .iter()
                    .map(|(_, c, _)| (*c, self.a_ref().custody().assess_content(*c).unwrap().level))
                    .collect();
                assert_eq!(before, after, "I8 violated: restart/rebuild changed levels");
            }
        }
    }

    fn verify_invariants(&mut self) {
        let now = self.clock.now_ts();
        let reader = ArchiveReader::open(&self.home, HOME, Policy { numcopies: 2 }).unwrap();
        let mut entries = Vec::new();
        for (i, (_, cid, bytes)) in self.cards.iter().enumerate() {
            let live = self.a_ref().custody().assess_content(*cid).unwrap();
            let offline = reader.custody(now).assess_content(*cid).unwrap();
            // I12: live Archive and offline ArchiveReader MUST agree identically!
            assert_eq!(live.level, offline.level, "I12 mismatch for {cid}");
            assert_eq!(
                live.current_copies, offline.current_copies,
                "I12 copies mismatch for {cid}"
            );
            // Ground truth upper bound: Tapelib MUST NEVER claim a higher level than physical reality!
            let max_supported = self.physical_max_level(*cid);
            assert!(
                live.level <= max_supported,
                "false protection level for {cid}: claimed {:?} > physical reality {max_supported:?}",
                live.level
            );
            if self.home_ingests.values().any(|(_, c, _)| c == cid) {
                entries.push(ReleaseEntry {
                    raw_path: format!("clip_{i}.mov").into_bytes(),
                    display_path: format!("clip_{i}.mov"),
                    size: bytes.len() as u64,
                    content: Some(*cid),
                    excluded: false,
                    unreadable: false,
                });
            }
        }
        if !entries.is_empty() {
            let rel_inv = ReleaseInventory {
                inventory_id: "oracle-inv".into(),
                digest: "oracle-digest".into(),
                entries,
            };
            let live_rel = self.a().custody().authorize_release(&rel_inv).unwrap();
            let off_rel = reader.custody(now).authorize_release(&rel_inv).unwrap();
            assert_eq!(live_rel.allowed, off_rel.allowed, "I12 release mismatch");
            if live_rel.allowed {
                for (_, cid, _) in &self.cards {
                    if self.home_ingests.values().any(|(_, c, _)| c == cid) {
                        assert!(
                            self.physical_max_level(*cid) >= Level::SafeToFormat,
                            "I10 violated: release authorized for {cid} below physical SafeToFormat"
                        );
                    }
                }
            }
        }
    }
}

trait ClockNow {
    fn now_ts(&self) -> Timestamp;
}
impl ClockNow for FakeClock {
    fn now_ts(&self) -> Timestamp {
        tapelib_ports::Clock::now(self)
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 20,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn independent_physical_reality_oracle_holds_all_invariants(
        ops in prop::collection::vec(oracle_op(), 1..18)
    ) {
        let mut oracle = PhysicalOracle::new();
        for op in &ops {
            oracle.step(op);
            oracle.verify_invariants();
        }
    }
}

fn test_clock() -> Arc<FakeClock> {
    Arc::new(FakeClock::new("2026-12-25T12:00:00Z".parse().unwrap()))
}

fn ingest_files(
    a: &mut Archive,
    dir: &Path,
    files: &[(&str, &[u8])],
) -> (tapelib_store::Sealed, Vec<ContentId>) {
    let raw: Vec<(&[u8], &[u8])> = files.iter().map(|(n, b)| (n.as_bytes(), *b)).collect();
    let src = make_card(dir, &raw);
    let s = ingest_card(a, &src);
    let cids = files.iter().map(|(_, b)| ContentId::of(b)).collect();
    (s, cids)
}

/// Review 2 (`restore-continue.sh`) & Review 1 (`r3_restored_nas_backs_up_new_cards`):
/// Opening a generation-restored archive automatically promotes it to a writable primary
/// (retiring `CURRENT` to `generations/PROMOTED_FROM`) so new cards are backed up to later disks.
#[test]
fn restored_archive_promotes_and_backs_up_new_cards() {
    let t = tempfile::tempdir().unwrap();
    let clock = test_clock();
    let home = t.path().join("home");
    let backup = t.path().join("backup");
    let restored = t.path().join("restored");
    let later = t.path().join("later");

    let mut a = open_archive(&home, clock.clone());
    let (s1, _) = ingest_files(&mut a, &t.path().join("card1"), &[("a.mov", b"clip-a")]);
    drop(a);

    replicate(&home, &backup).unwrap();
    replicate(&backup, &restored).unwrap();
    assert!(restored.join("CURRENT").is_file());

    let mut r_arch = open_archive(&restored, clock.clone());
    assert!(
        !restored.join("CURRENT").exists(),
        "CURRENT must be retired on promotion"
    );
    assert!(restored.join("generations/PROMOTED_FROM").is_file());
    let (s2, _) = ingest_files(
        &mut r_arch,
        &t.path().join("card2"),
        &[("b.mov", b"clip-b")],
    );
    drop(r_arch);

    let rep = replicate(&restored, &later).unwrap();
    assert_eq!(rep.ingests, 2);
    assert!(
        later
            .join("originals")
            .join(&s1.dir)
            .join("SEALED")
            .is_file()
    );
    assert!(
        later
            .join("originals")
            .join(&s2.dir)
            .join("SEALED")
            .is_file()
    );

    let inv = resolve_inventory(&later).unwrap();
    let b3 = String::from_utf8(inv.b3_bytes.clone()).unwrap();
    let ids = String::from_utf8(inv.ids_bytes.clone()).unwrap();
    let count = validate_resolved_inventory(&later, &inv, &b3, &ids).unwrap();
    assert_eq!(count, 2);
}

/// Review 2 (`gen-late.sh`): a delayed positive verification from an older generation (`000001`)
/// MUST be refused after a newer generation (`000002`) has been recorded.
#[test]
fn older_generation_verification_refused_after_newer_generation() {
    let t = tempfile::tempdir().unwrap();
    let clock = test_clock();
    let home = t.path().join("home");
    let mut a = open_archive(&home, clock.clone());
    let (_, cids) = ingest_files(&mut a, &t.path().join("card"), &[("clip.mov", b"payload")]);
    let cid = cids[0];

    a.record_verification(&Verification {
        location: REPLICA.into(),
        method: Method::Full,
        ok: vec![cid],
        failed: vec![],
        tool: "tapelib-verifier".into(),
        uncached: true,
        copy_id: None,
        generation: Some("000001".into()),
    })
    .unwrap();
    assert_eq!(
        a.custody().assess_content(cid).unwrap().level,
        Level::Archived
    );

    a.record_verification(&Verification {
        location: REPLICA.into(),
        method: Method::Full,
        ok: vec![],
        failed: vec![cid],
        tool: "tapelib-verifier".into(),
        uncached: true,
        copy_id: None,
        generation: Some("000002".into()),
    })
    .unwrap();
    assert_eq!(
        a.custody().assess_content(cid).unwrap().level,
        Level::Ingested
    );

    let err = a
        .record_verification(&Verification {
            location: REPLICA.into(),
            method: Method::Full,
            ok: vec![cid],
            failed: vec![],
            tool: "tapelib-verifier".into(),
            uncached: true,
            copy_id: None,
            generation: Some("000001".into()),
        })
        .unwrap_err();
    assert!(matches!(err, Error::StaleVerification { .. }), "{err:?}");
    assert_eq!(
        a.custody().assess_content(cid).unwrap().level,
        Level::Ingested
    );
}

/// Review 2 (`retry-full.sh`) & Review 1 (`r3_delayed_sync_report_after_reclaim`):
/// Once a location's copy is retired, even a `Method::Full` positive report with `copy_id: None`
/// MUST be refused; only a brand-new explicit `CopyId` + uncached check can re-acquire.
#[test]
fn delayed_anonymous_full_verification_cannot_resurrect_retired_copy() {
    let t = tempfile::tempdir().unwrap();
    let clock = test_clock();
    let home = t.path().join("home");
    let mut a = open_archive(&home, clock.clone());
    let (_, cids) = ingest_files(&mut a, &t.path().join("card"), &[("clip.mov", b"payload")]);
    let cid = cids[0];

    for loc in [TRAVEL_A, TRAVEL_B] {
        a.record_verification(&Verification {
            location: loc.into(),
            method: Method::Full,
            ok: vec![cid],
            failed: vec![],
            tool: "tapelib-agent".into(),
            uncached: true,
            copy_id: None,
            generation: None,
        })
        .unwrap();
    }
    authorize_reclaim(
        &mut a,
        ReclaimRequest {
            location: TRAVEL_A.into(),
            contents: vec![cid],
            authorization_id: None,
            reason: "reclaim".into(),
            tool: "tapelib-agent".into(),
        },
    )
    .unwrap();

    let err = a
        .record_verification(&Verification {
            location: TRAVEL_A.into(),
            method: Method::Full,
            ok: vec![cid],
            failed: vec![],
            tool: "tapelib-agent".into(),
            uncached: true,
            copy_id: None,
            generation: None,
        })
        .unwrap_err();
    assert!(matches!(err, Error::CopyRetired { .. }), "{err:?}");

    assert!(matches!(
        authorize_reclaim(
            &mut a,
            ReclaimRequest {
                location: TRAVEL_B.into(),
                contents: vec![cid],
                authorization_id: None,
                reason: "reclaim".into(),
                tool: "tapelib-agent".into(),
            }
        ),
        Err(Error::UnsafeReclaim { .. })
    ));
}

/// Review 2 (`checkpoint.sh` & `ro-state.sh`):
/// 1. Truncating a committed generation's journal is rejected by both `resolve_inventory` and `replicate`.
/// 2. A stale SQLite catalog checkpoint or unknown sealed ingest on disk makes `ArchiveReader`
///    refuse release authorization.
#[test]
fn committed_generation_journal_truncation_and_stale_or_unknown_reader_refused() {
    let t = tempfile::tempdir().unwrap();
    let clock = test_clock();
    let home = t.path().join("home");
    let backup = t.path().join("backup");
    let third = t.path().join("third");

    let mut a = open_archive(&home, clock.clone());
    let (_, cids) = ingest_files(&mut a, &t.path().join("card"), &[("clip.mov", b"payload")]);
    let cid = cids[0];
    a.record_verification(&Verification {
        location: REPLICA.into(),
        method: Method::Full,
        ok: vec![cid],
        failed: vec![],
        tool: "tapelib-verifier".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    drop(a);

    let saved_cat = t.path().join("saved_cat");
    copy_dir_all(&home.join("catalog"), &saved_cat);

    let mut a = open_archive(&home, clock.clone());
    a.record_verification(&Verification {
        location: REPLICA.into(),
        method: Method::Full,
        ok: vec![],
        failed: vec![cid],
        tool: "tapelib-verifier".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    drop(a);

    // Part 1: Truncate committed generation's journal -> drill & replicate MUST fail!
    replicate(&home, &backup).unwrap();
    let cg = resolve_current(&backup).unwrap().unwrap();
    let jfile = find_first_jsonl(&cg.journal_dir());
    let raw = std::fs::read_to_string(&jfile).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    let truncated = format!("{}\n", lines[..lines.len() - 1].join("\n"));
    std::fs::write(&jfile, truncated).unwrap();
    assert!(resolve_inventory(&backup).is_err());
    assert!(replicate(&backup, &third).is_err());

    // Part 2: Restore older catalog -> offline ArchiveReader MUST refuse release!
    std::fs::remove_dir_all(home.join("catalog")).unwrap();
    copy_dir_all(&saved_cat, &home.join("catalog"));
    let rel_inv = ReleaseInventory {
        inventory_id: "inv-1".into(),
        digest: "d-1".into(),
        entries: vec![ReleaseEntry {
            raw_path: b"clip.mov".to_vec(),
            display_path: "clip.mov".into(),
            size: 7,
            content: Some(cid),
            excluded: false,
            unreadable: false,
        }],
    };
    let reader = ArchiveReader::open(&home, HOME, Policy { numcopies: 2 }).unwrap();
    let dec = reader
        .custody(clock.now_ts())
        .authorize_release(&rel_inv)
        .unwrap();
    assert!(
        !dec.allowed,
        "stale catalog checkpoint must block release: {dec:?}"
    );
    assert!(
        dec.reasons.iter().any(|r| r.contains("out of sync")),
        "{:?}",
        dec.reasons
    );

    // Part 3: Catch up catalog and plant an unknown sealed ingest -> ArchiveReader MUST refuse!
    ArchiveWriter::acquire(&home)
        .unwrap()
        .rebuild_catalog(true)
        .unwrap();
    let mut a = open_archive(&home, clock.clone());
    a.record_verification(&Verification {
        location: REPLICA.into(),
        method: Method::Full,
        ok: vec![cid],
        failed: vec![],
        tool: "tapelib-verifier".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    drop(a);

    let other_root = t.path().join("other");
    let mut other = open_archive(&other_root, clock.clone());
    let (s_other, _) = ingest_files(&mut other, &t.path().join("other_card"), &[("x.mov", b"x")]);
    drop(other);
    copy_dir_all(
        &other_root.join("originals").join(&s_other.dir),
        &home.join("originals").join(&s_other.dir),
    );
    let reader = ArchiveReader::open(&home, HOME, Policy { numcopies: 2 }).unwrap();
    let dec = reader
        .custody(clock.now_ts())
        .authorize_release(&rel_inv)
        .unwrap();
    assert!(
        !dec.allowed,
        "unknown sealed dir on disk must block offline release: {dec:?}"
    );
    assert!(
        dec.reasons
            .iter()
            .any(|r| r.contains("unknown sealed ingest")),
        "{:?}",
        dec.reasons
    );
}

/// Review 2 (`baseline.sh`) & Review 1 (`r3_level_query_cost_with_damage`):
/// Removing `fixity/baseline` MUST trigger uncached rehash (catching equal-size read-only damage),
/// and repeated queries against a damaged file hit the stat-keyed cache cleanly.
#[test]
fn missing_baseline_triggers_uncached_rehash_and_caches_damaged_queries() {
    let t = tempfile::tempdir().unwrap();
    let clock = test_clock();
    let home = t.path().join("home");
    let mut a = open_archive(&home, clock.clone());
    let (s, cids) = ingest_files(&mut a, &t.path().join("card"), &[("clip.mov", b"payload!")]);
    let cid = cids[0];
    a.record_verification(&Verification {
        location: REPLICA.into(),
        method: Method::Full,
        ok: vec![cid],
        failed: vec![],
        tool: "tapelib-verifier".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    assert_eq!(
        a.custody().assess_content(cid).unwrap().level,
        Level::Archived
    );

    let orig = home.join("originals").join(&s.dir).join("files/clip.mov");
    make_writable(&orig);
    std::fs::write(&orig, b"DAMAGED!").unwrap();
    let mut ro = std::fs::metadata(&orig).unwrap().permissions();
    ro.set_mode(0o444);
    std::fs::set_permissions(&orig, ro).unwrap();
    std::fs::remove_dir_all(home.join("fixity/baseline")).unwrap();

    assert_eq!(
        a.custody().assess_content(cid).unwrap().level,
        Level::Ingested
    );
    for _ in 0..5 {
        assert_eq!(
            a.custody().assess_content(cid).unwrap().level,
            Level::Ingested
        );
    }
}

/// Review 2 (`mirrors.sh`): mirror write failure reports committed generation accurately while
/// `CURRENT` and `rebuild_catalog` remain consistent with the newly committed generation.
#[test]
fn mirror_write_failure_preserves_committed_generation_and_rebuild_reads_current() {
    let t = tempfile::tempdir().unwrap();
    let clock = test_clock();
    let home = t.path().join("home");
    let replica = t.path().join("replica");

    let mut a = open_archive(&home, clock.clone());
    ingest_files(&mut a, &t.path().join("card1"), &[("a.mov", b"clip-a")]);
    drop(a);
    replicate(&home, &replica).unwrap();

    let mut a = open_archive(&home, clock.clone());
    ingest_files(&mut a, &t.path().join("card2"), &[("b.mov", b"clip-b")]);
    drop(a);

    let j_mirror_year = find_first_jsonl(&replica.join("journal"))
        .parent()
        .unwrap()
        .to_path_buf();
    let mut perms = std::fs::metadata(&j_mirror_year).unwrap().permissions();
    perms.set_mode(0o555);
    std::fs::set_permissions(&j_mirror_year, perms).unwrap();

    let err = replicate(&home, &replica).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("committed to CURRENT") && msg.contains("convenience mirror"),
        "error must distinguish committed CURRENT from mirror failure: {msg}"
    );
    let mut rw = std::fs::metadata(&j_mirror_year).unwrap().permissions();
    rw.set_mode(0o755);
    std::fs::set_permissions(&j_mirror_year, rw).unwrap();

    let cg = resolve_current(&replica).unwrap().unwrap();
    assert_eq!(cg.manifest.id, "000002");
    ArchiveWriter::acquire(&replica)
        .unwrap()
        .rebuild_catalog(true)
        .unwrap();
    let cat =
        tapelib_catalog::Catalog::open_read_only(&replica.join("catalog/catalog.db")).unwrap();
    assert_eq!(cat.sealed_contents().unwrap().len(), 2);
}

/// Review 1 (`r3_generations_not_pruned`): repeated zero-change replications are idempotent and
/// distinct generations are pruned to keep disk growth bounded.
#[test]
fn generation_idempotence_and_pruning_bound_growth() {
    let t = tempfile::tempdir().unwrap();
    let clock = test_clock();
    let home = t.path().join("home");
    let dst = t.path().join("dst");

    let mut a = open_archive(&home, clock.clone());
    ingest_files(&mut a, &t.path().join("c1"), &[("a.mov", b"aaa")]);
    drop(a);

    for _ in 0..5 {
        let rep = replicate(&home, &dst).unwrap();
        assert_eq!(rep.generation.as_deref(), Some("000001"));
    }
    let count_gens = |root: &Path| {
        std::fs::read_dir(root.join("generations"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .count()
    };
    assert_eq!(count_gens(&dst), 1);

    for i in 2..=6 {
        let mut a = open_archive(&home, clock.clone());
        let name = format!("f{i}.mov");
        let body = format!("data-{i}");
        ingest_files(
            &mut a,
            &t.path().join(format!("c{i}")),
            &[(name.as_str(), body.as_bytes())],
        );
        drop(a);
        replicate(&home, &dst).unwrap();
    }
    assert!(
        count_gens(&dst) <= 3,
        "generations should be pruned, found {}",
        count_gens(&dst)
    );
}

/// Review 1 High #3 (`r3_salvage_then_adopt`):
/// Per-file salvage preserves intact files from a damaged ingest + verified journal prefix,
/// enabling `adopt_sealed` to recover healthy siblings, cards sharing surviving deduplicated
/// clips, and unrelated healthy cards (skipping only cards whose deduplicated holder was lost).
#[test]
fn per_file_salvage_and_partial_adoption_rescue_healthy_files_and_shared_cards() {
    let t = tempfile::tempdir().unwrap();
    let clock = test_clock();
    let home = t.path().join("home");
    let dst = t.path().join("dst");

    let mut a = open_archive(&home, clock.clone());
    let (s1, _) = ingest_files(
        &mut a,
        &t.path().join("c1"),
        &[
            ("shared_ok.mov", b"shared-surviving-bytes"),
            ("bad.mov", b"corrupt-me-bytes"),
            ("good_only.mov", b"good-sibling-bytes"),
        ],
    );
    let (s2, _) = ingest_files(
        &mut a,
        &t.path().join("c2"),
        &[
            ("shared_ok.mov", b"shared-surviving-bytes"),
            ("s2_own.mov", b"s2-own-bytes"),
        ],
    );
    let (s3, _) = ingest_files(
        &mut a,
        &t.path().join("c3"),
        &[("bad.mov", b"corrupt-me-bytes"), ("s3_own.mov", b"s3-own")],
    );
    let (s4, _) = ingest_files(&mut a, &t.path().join("c4"), &[("s4.mov", b"s4-healthy")]);
    drop(a);

    let bad_path = home.join("originals").join(&s1.dir).join("files/bad.mov");
    make_writable(&bad_path);
    std::fs::write(&bad_path, b"CORRUPTED-DATA!!").unwrap();

    let salv = salvage(&home, &dst).unwrap();
    assert!(salv.journal_entries > 0, "journal prefix must be salvaged");
    assert_eq!(salv.partial_ingests, vec![s1.dir.clone()]);
    assert_eq!(salv.salvaged_partial_files, 2);
    assert_eq!(salv.lost_files.len(), 1);
    assert!(salv.salvaged.contains(&s2.dir));
    assert!(salv.salvaged.contains(&s4.dir));

    let adopted =
        Archive::adopt_sealed(cfg(&dst), Box::new(NoImmutability), clock.clone()).unwrap();
    let adopted_ids: BTreeSet<IngestId> = adopted.adopted.iter().map(|i| i.ingest).collect();
    assert!(adopted_ids.contains(&s1.ingest), "s1 partial must adopt");
    assert!(
        adopted_ids.contains(&s2.ingest),
        "s2 referencing surviving clip in s1 must adopt"
    );
    assert!(adopted_ids.contains(&s4.ingest), "unrelated s4 must adopt");
    assert!(
        !adopted_ids.contains(&s3.ingest),
        "s3 referencing lost clip must be skipped"
    );
    assert_eq!(adopted.skipped.len(), 1);
}

/// Review 1 High #4: `declare_loss` records permanent loss explicitly in the journal, retires the
/// local copy, and lets a fresh backup disk replicate all remaining healthy footage cleanly.
#[test]
fn declare_loss_retires_local_copy_and_unblocks_fresh_backup() {
    let t = tempfile::tempdir().unwrap();
    let clock = test_clock();
    let home = t.path().join("home");
    let fresh_disk = t.path().join("fresh");

    let mut a = open_archive(&home, clock.clone());
    let (s1, c1) = ingest_files(&mut a, &t.path().join("c1"), &[("lost.mov", b"lost-data")]);
    let (s2, c2) = ingest_files(&mut a, &t.path().join("c2"), &[("ok.mov", b"healthy-data")]);
    drop(a);

    let bad = home.join("originals").join(&s1.dir).join("files/lost.mov");
    make_writable(&bad);
    std::fs::write(&bad, b"CORRUPTED").unwrap();
    assert!(replicate(&home, &fresh_disk).is_err());

    let mut a = open_archive(&home, clock.clone());
    a.declare_loss(c1[0], "disk sector unrecoverable; no other copy exists")
        .unwrap();
    assert!(a.catalog().declared_losses().unwrap().contains(&c1[0]));
    assert_eq!(
        a.custody().assess_content(c1[0]).unwrap().level,
        Level::None
    );
    drop(a);

    let rep = replicate(&home, &fresh_disk).unwrap();
    assert_eq!(rep.generation.as_deref(), Some("000001"));
    assert!(
        fresh_disk
            .join("originals")
            .join(&s2.dir)
            .join("files/ok.mov")
            .is_file()
    );
    let inv = resolve_inventory(&fresh_disk).unwrap();
    let b3 = String::from_utf8(inv.b3_bytes.clone()).unwrap();
    let ids = String::from_utf8(inv.ids_bytes.clone()).unwrap();
    let count = validate_resolved_inventory(&fresh_disk, &inv, &b3, &ids).unwrap();
    assert_eq!(count, 1);
    assert!(ids.contains(&c2[0].to_string()));
    assert!(!ids.contains(&c1[0].to_string()));
}

fn copy_dir_all(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap().flatten() {
        let p = e.path();
        let target = dst.join(e.file_name());
        if p.is_dir() {
            copy_dir_all(&p, &target);
        } else {
            std::fs::copy(&p, &target).unwrap();
        }
    }
}

fn find_first_jsonl(jdir: &Path) -> PathBuf {
    for y in std::fs::read_dir(jdir).unwrap().flatten() {
        if y.path().is_dir() {
            for f in std::fs::read_dir(y.path()).unwrap().flatten() {
                if f.path().extension().is_some_and(|e| e == "jsonl") {
                    return f.path();
                }
            }
        }
    }
    panic!("no jsonl found in {}", jdir.display());
}
