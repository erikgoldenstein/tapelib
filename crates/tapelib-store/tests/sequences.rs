//! PLAN.md §Simulation test suite: "`proptest` sequences: ingest/crash/resume/sync/fixity/delete —
//! no false protection level, ever".
//!
//! Random operation sequences run against a real archive (journal, catalog, files on disk), a
//! file-copy offline disk and a fake clock. After every step:
//! - **No false level:** every content's level is at most what the copies on disk support. A copy
//!   may count only if its bytes are right now, or were damaged after its last check (nothing can
//!   know that until the next check).
//! - **Nothing unsealed counts:** a crashed, unresumed ingest gives its contents no level.
//! - **Journal is truth:** a restart, with or without rebuilding the catalog, changes no level.
//! - **Checks are complete:** right after a full audit (fixity at home, replicate, verify the
//!   disk), the levels are exactly what the bytes on disk support.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use tapelib_core::event::{AgentClock, Method, Verification};
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::protection::{self, Facts, FailureDomain, Level, Location, Policy};
use tapelib_ports::{FakeClock, NoImmutability};
use tapelib_source_folder::FolderSource;
use tapelib_store::{Archive, Config, FAILPOINTS};

const HOME: &str = "nas";
const DISK: &str = "offline-1";

fn home() -> Location {
    Location {
        id: HOME.into(),
        device: "nas".into(),
        domain: FailureDomain::Home,
        max_age: SignedDuration::from_hours(24 * 7),
    }
}

fn disk_location() -> Location {
    Location {
        id: DISK.into(),
        device: "usb-1".into(),
        domain: FailureDomain::Offline,
        max_age: SignedDuration::from_hours(24 * 30),
    }
}

/// Three cards; contents overlap across and within cards (dedup must not inflate copies).
const CARDS: [&[(&str, &[u8])]; 3] = [
    &[
        ("DCIM/100/A.JPG", b"alpha"),
        ("DCIM/100/B.MP4", b"bravo"),
        ("PRIVATE/copy-of-a", b"alpha"),
    ],
    &[("DCIM/101/B.MP4", b"bravo"), ("DCIM/101/C.MP4", b"charlie")],
    &[
        ("M4ROOT/CLIP/D.MP4", b"delta"),
        ("M4ROOT/CLIP/E.WAV", b"echo"),
        ("empty", b""),
    ],
];

fn every_content() -> BTreeSet<ContentId> {
    CARDS
        .iter()
        .flat_map(|c| c.iter().map(|(_, b)| ContentId::of(b)))
        .collect()
}

#[derive(Debug, Clone)]
enum Op {
    Ingest(usize),
    /// Ingest with a failpoint armed; the process dies; restart; optionally resume.
    Crash {
        card: usize,
        failpoint: usize,
        resume: bool,
    },
    Restart {
        rebuild_catalog: bool,
    },
    Replicate,
    VerifyDisk,
    Fixity,
    /// One flipped bit in the k-th sealed content, at home or on the disk.
    Rot {
        on_disk: bool,
        k: usize,
    },
    /// The k-th sealed content's file vanishes from the disk.
    DeleteOnDisk(usize),
    /// Repair the k-th content at home from the disk's copy.
    Repair(usize),
    Age(i64),
    Audit,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..CARDS.len()).prop_map(Op::Ingest),
        2 => (0..CARDS.len(), 0..FAILPOINTS.len(), any::<bool>())
            .prop_map(|(card, failpoint, resume)| Op::Crash { card, failpoint, resume }),
        1 => any::<bool>().prop_map(|rebuild_catalog| Op::Restart { rebuild_catalog }),
        3 => Just(Op::Replicate),
        3 => Just(Op::VerifyDisk),
        2 => Just(Op::Fixity),
        2 => (any::<bool>(), any::<usize>()).prop_map(|(on_disk, k)| Op::Rot { on_disk, k }),
        1 => any::<usize>().prop_map(Op::DeleteOnDisk),
        1 => any::<usize>().prop_map(Op::Repair),
        1 => (1i64..24 * 40).prop_map(Op::Age),
        2 => Just(Op::Audit),
    ]
}

struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    disk: PathBuf,
    cards: Vec<FolderSource>,
    clock: Arc<FakeClock>,
    archive: Option<Archive>,
    /// (location, content) whose bytes changed after the last check of that copy.
    unchecked_damage: BTreeSet<(&'static str, ContentId)>,
    /// Every home file path that was ever rotted (and its expected content ID), including
    /// older ingests superseded as holder by a later re-ingest.
    home_damaged: BTreeMap<PathBuf, ContentId>,
    /// Open (interrupted) ingests and the card each came from.
    pending: BTreeMap<IngestId, usize>,
}

impl World {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let mut cards = Vec::new();
        for (i, files) in CARDS.iter().enumerate() {
            let dir = tmp.path().join(format!("card{i}"));
            for (p, b) in *files {
                let f = dir.join(p);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(f, b).unwrap();
            }
            cards.push(FolderSource::new(&dir, &format!("card{i}")).assume_read_only());
        }
        let mut w = Self {
            root: tmp.path().join("archive"),
            disk: tmp.path().join("offline-1"),
            _tmp: tmp,
            cards,
            clock: Arc::new(FakeClock::new("2025-01-01T00:00:00Z".parse().unwrap())),
            archive: None,
            unchecked_damage: BTreeSet::new(),
            home_damaged: BTreeMap::new(),
            pending: BTreeMap::new(),
        };
        w.open();
        w.a().declare(disk_location(), "file").unwrap();
        w
    }

    fn a(&mut self) -> &mut Archive {
        self.archive.as_mut().expect("archive open")
    }

    fn open(&mut self) {
        let cfg = Config {
            root: self.root.clone(),
            location: home(),
            store_kind: "local".into(),
            actor: "test".into(),
            policy: Policy::default(),
        };
        self.archive =
            Some(Archive::open(cfg, Box::new(NoImmutability), self.clock.clone()).expect("reopen"));
    }

    fn now(&self) -> Timestamp {
        self.clock.now_ts()
    }

    fn sealed(&mut self) -> Vec<ContentId> {
        self.a()
            .catalog()
            .sealed_contents()
            .unwrap()
            .into_iter()
            .map(|(c, _)| c)
            .collect()
    }

    fn home_path(&mut self, c: ContentId) -> PathBuf {
        self.a().content_path(c).unwrap().expect("sealed")
    }

    fn disk_path(&mut self, c: ContentId) -> PathBuf {
        let h = self.home_path(c);
        self.disk.join(h.strip_prefix(&self.root).unwrap())
    }

    fn intact(p: &Path, c: ContentId) -> bool {
        std::fs::read(p).is_ok_and(|b| ContentId::of(&b) == c)
    }

    /// What the archive reports, through the same path the API and metrics use.
    fn claimed(&mut self) -> BTreeMap<ContentId, Level> {
        let now = self.now();
        let facts = self.a().effective_facts(None).unwrap();
        every_content()
            .into_iter()
            .map(|c| (c, facts.level(c, Policy::default(), now)))
            .collect()
    }

    /// Whether any file a location holds for an ingest (below `files/` of an ingest
    /// directory) has the bytes of `c`: an older ingest's copy still protects it.
    fn any_intact(root: &Path, c: ContentId) -> bool {
        fn walk(d: &Path, c: ContentId, in_files: bool) -> bool {
            let Ok(rd) = std::fs::read_dir(d) else {
                return false;
            };
            rd.flatten().any(|e| {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, c, in_files || e.file_name() == "files")
                } else {
                    in_files && World::intact(&p, c)
                }
            })
        }
        walk(&root.join("originals"), c, false)
    }

    /// Whether every path tracked for `c` in the disk's own `fixity/hashlist.ids` is intact
    /// (false when no hash list has been published on disk yet, since `verify_disk()` verifies
    /// nothing without a hash list).
    fn disk_tracked_intact(&mut self, c: ContentId) -> bool {
        let Ok(ids) = std::fs::read_to_string(self.disk.join("fixity/hashlist.ids")) else {
            return false;
        };
        let paths: Vec<_> = tapelib_store::drill::parse_ids(&ids)
            .into_iter()
            .filter_map(|(id, rel)| (id == c).then_some(rel))
            .collect();
        !paths.is_empty()
            && paths
                .iter()
                .all(|rel| Self::intact(&self.disk.join(rel), c))
    }

    /// The highest level the bytes on disk can support (ages ignored: an upper bound). With
    /// `tracked_only`, only the copy each location actually tracks counts.
    fn supported(&mut self, c: ContentId, tracked_only: bool) -> Level {
        let now = self.now();
        let mut f = Facts::new([home(), disk_location()]);
        let h = self.home_path(c);
        let home_good = Self::intact(&h, c) || (!tracked_only && Self::any_intact(&self.root, c));
        let disk_good =
            self.disk_tracked_intact(c) || (!tracked_only && Self::any_intact(&self.disk, c));
        for (loc, good) in [(HOME, home_good), (DISK, disk_good)] {
            if good || self.unchecked_damage.contains(&(loc, c)) {
                f.record(&protection::Verification {
                    location: loc.into(),
                    content: c,
                    at: now,
                    ok: true,
                });
            }
        }
        f.level(c, Policy::default(), now)
    }

    fn damage(&mut self, loc: &'static str, p: &Path, c: ContentId) {
        if !p.exists() {
            return;
        }
        let mtime = std::fs::metadata(p).unwrap().modified().unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut b = std::fs::read(p).unwrap();
        if b.is_empty() {
            b.push(0); // an empty file can only be damaged by growing
        } else {
            b[0] ^= 1;
        }
        std::fs::write(p, &b).unwrap();
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        self.unchecked_damage.insert((loc, c));
        if loc == HOME {
            self.home_damaged.insert(p.to_owned(), c);
        }
    }

    fn fixity(&mut self) {
        let all = tapelib_store::fixity::RunOptions {
            seal_check: true,
            full: true,
            sample: true,
            everything: true,
        };
        self.a()
            .fixity(&tapelib_store::fixity::Policy::default(), &all)
            .unwrap();
        self.unchecked_damage.retain(|(l, _)| *l != HOME);
    }

    fn replicate(&mut self) {
        let every_needed_ok = self.home_damaged.iter().all(|(p, c)| {
            Self::intact(p, *c)
                || p.strip_prefix(&self.root)
                    .is_ok_and(|rel| Self::intact(&self.disk.join(rel), *c))
        });
        let res = tapelib_store::replicate::replicate(&self.root, &self.disk);
        assert_eq!(
            res.is_ok(),
            every_needed_ok,
            "replicate must succeed iff every needed ingest is intact on home or already intact on disk: {res:?}"
        );
        // If replication ran, ensure no damaged copy is ever left unchecked on disk.
        for c in self.sealed() {
            let d = self.disk_path(c);
            if d.exists() && !Self::intact(&d, c) {
                self.unchecked_damage.insert((DISK, c));
            }
        }
    }

    /// What `tapelib-verifier` does at the disk, reported to the archive.
    fn verify_disk(&mut self) {
        let fixity = self.disk.join("fixity");
        let (Ok(list), Ok(ids)) = (
            std::fs::read_to_string(fixity.join("hashlist.b3")),
            std::fs::read_to_string(fixity.join("hashlist.ids")),
        ) else {
            return;
        };
        let r = tapelib_store::drill::verify_tree(&self.disk, &list, 1);
        let failed = tapelib_store::drill::failed_ids(&ids, &r);
        let gen_id = tapelib_store::generations::resolve_current(&self.disk)
            .ok()
            .flatten()
            .map(|g| g.manifest.id);
        self.a()
            .record_verification(&Verification {
                location: DISK.into(),
                method: Method::Full,
                ok: r.ok.clone(),
                failed,
                tool: "test-verifier".into(),
                uncached: true,
                copy_id: None,
                generation: gen_id,
            })
            .unwrap();
        for (c, _) in tapelib_store::drill::parse_ids(&ids) {
            self.unchecked_damage.remove(&(DISK, c));
        }
    }

    fn apply(&mut self, op: &Op) {
        self.clock.advance(SignedDuration::from_secs(1));
        match *op {
            Op::Ingest(i) => {
                let src = &self.cards[i];
                let a = self.archive.as_mut().unwrap();
                tapelib_ingest::ingest(&mut [a], src, &AgentClock::default()).unwrap();
            }
            Op::Crash {
                card,
                failpoint,
                resume,
            } => {
                {
                    let a = self.archive.as_mut().unwrap();
                    a.failpoints.arm(FAILPOINTS[failpoint]);
                    // A card already sealed may finish before reaching the failpoint.
                    let _ =
                        tapelib_ingest::ingest(&mut [a], &self.cards[card], &AgentClock::default());
                }
                self.archive = None; // the process dies
                self.open();
                // Nothing interrupted counts yet (checked by the caller after every op).
                self.check_unsealed_has_no_level();
                let open: Vec<_> = self.a().open_ingests();
                for (id, _) in &open {
                    self.pending.entry(*id).or_insert(card);
                }
                if resume {
                    for (id, _) in open {
                        if self.pending[&id] != card {
                            continue;
                        }
                        let a = self.archive.as_mut().unwrap();
                        tapelib_ingest::resume(a, id, &self.cards[card]).unwrap();
                        self.pending.remove(&id);
                    }
                }
            }
            Op::Restart { rebuild_catalog } => {
                let before = self.claimed();
                self.archive = None;
                if rebuild_catalog {
                    for f in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
                        let _ = std::fs::remove_file(self.root.join("catalog").join(f));
                    }
                }
                self.open();
                assert_eq!(before, self.claimed(), "a restart changed levels");
            }
            Op::Replicate => self.replicate(),
            Op::VerifyDisk => self.verify_disk(),
            Op::Fixity => self.fixity(),
            Op::Rot { on_disk, k } => {
                let s = self.sealed();
                if let Some(&c) = s.get(k % s.len().max(1)) {
                    let (loc, p) = if on_disk {
                        (DISK, self.disk_path(c))
                    } else {
                        (HOME, self.home_path(c))
                    };
                    self.damage(loc, &p, c);
                }
            }
            Op::DeleteOnDisk(k) => {
                let s = self.sealed();
                if let Some(&c) = s.get(k % s.len().max(1)) {
                    let p = self.disk_path(c);
                    if std::fs::remove_file(&p).is_ok() {
                        self.unchecked_damage.insert((DISK, c));
                    }
                }
            }
            Op::Repair(k) => {
                let s = self.sealed();
                if let Some(&c) = s.get(k % s.len().max(1)) {
                    let good = self.disk_path(c);
                    let usable = Self::intact(&good, c);
                    let r = self.a().repair(c, &good);
                    assert_eq!(r.is_ok(), usable, "repair from {}: {r:?}", good.display());
                    if r.is_ok() {
                        self.unchecked_damage.remove(&(HOME, c));
                    }
                }
            }
            Op::Age(h) => self.clock.advance(SignedDuration::from_hours(h)),
            Op::Audit => {
                self.fixity();
                self.replicate();
                self.verify_disk();
                assert!(
                    self.unchecked_damage.is_empty(),
                    "{:?}",
                    self.unchecked_damage
                );
                let claimed = self.claimed();
                for c in self.sealed() {
                    assert_eq!(
                        claimed[&c],
                        self.supported(c, true),
                        "after a full audit, {c} is reported as the disk bytes say"
                    );
                }
            }
        }
    }

    fn check_unsealed_has_no_level(&mut self) {
        let sealed: BTreeSet<_> = self.sealed().into_iter().collect();
        for (c, l) in self.claimed() {
            if !sealed.contains(&c) {
                assert_eq!(l, Level::None, "{c} is not sealed but has a level");
            }
        }
    }

    fn check(&mut self, history: &[Op]) {
        self.check_unsealed_has_no_level();
        let claimed = self.claimed();
        for c in self.sealed() {
            let s = self.supported(c, false);
            assert!(
                claimed[&c] <= s,
                "false level for {c}: reported {:?}, bytes support {s:?}; after {history:?}",
                claimed[&c]
            );
        }
    }
}

/// `FakeClock::now` lives on the `Clock` trait.
trait Now {
    fn now_ts(&self) -> Timestamp;
}

impl Now for FakeClock {
    fn now_ts(&self) -> Timestamp {
        tapelib_ports::Clock::now(self)
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn no_false_protection_level_ever(ops in prop::collection::vec(op(), 1..16)) {
        let mut w = World::new();
        for (i, o) in ops.iter().enumerate() {
            w.apply(o);
            w.check(&ops[..=i]);
        }
        // Every sequence ends with an audit: what the archive says equals the bytes.
        w.apply(&Op::Audit);
    }
}

/// Deterministic replay of the randomized `b1db527` review sequence (crash + rot + replicate + rot + audit).
#[test]
fn review_replay_partial_replicate_preserves_audit_invariant() {
    let ops = [
        Op::Crash {
            card: 0,
            failpoint: 1,
            resume: false,
        },
        Op::Rot {
            on_disk: false,
            k: 0,
        },
        Op::Ingest(1),
        Op::Replicate,
        Op::Rot {
            on_disk: true,
            k: 7_903_516_162_280_114_030,
        },
    ];
    let mut w = World::new();
    for (i, op) in ops.iter().enumerate() {
        w.apply(op);
        w.check(&ops[..=i]);
    }
    w.apply(&Op::Audit);
    w.check(&ops);
}

/// Deterministic shorter sequence without crash: ingest 0, rot home, ingest 1, failed replicate,
/// rot disk, full audit. Verifies I2/I3 transactional replication never leaves unindexed files.
#[test]
fn review_shorter_partial_replicate_preserves_audit_invariant() {
    let ops = [
        Op::Ingest(0),
        Op::Rot {
            on_disk: false,
            k: 0,
        },
        Op::Ingest(1),
        Op::Replicate,
        Op::Rot {
            on_disk: true,
            k: 7_903_516_162_280_114_030,
        },
    ];
    let mut w = World::new();
    for (i, op) in ops.iter().enumerate() {
        w.apply(op);
        w.check(&ops[..=i]);
    }
    w.apply(&Op::Audit);
    w.check(&ops);
}

/// Deterministic regression for the proptest counterexample: an unresumed crash keeps a staged
/// object in `staging/objects/`, a subsequent ingest hardlinks it into `originals/`, the original
/// rots on disk (corrupting the shared inode in staging too), and a fresh re-ingest must evict the
/// corrupt staged object during `offer` and re-upload cleanly instead of failing verification.
#[test]
fn reingest_evicts_corrupt_staged_object_after_unresumed_crash_and_rot() {
    let ops = [
        Op::Crash {
            card: 0,
            failpoint: 0,
            resume: false,
        },
        Op::Ingest(0),
        Op::Rot {
            on_disk: false,
            k: 0,
        },
        Op::Ingest(0),
    ];
    let mut w = World::new();
    for (i, op) in ops.iter().enumerate() {
        w.apply(op);
        w.check(&ops[..=i]);
    }
    w.apply(&Op::Audit);
    w.check(&ops);
}
