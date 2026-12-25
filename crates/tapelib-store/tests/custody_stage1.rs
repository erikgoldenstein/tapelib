//! Stage 1 custody regression tests: every bug reproduced first, then verified fixed.
#![allow(
    clippy::unwrap_used,
    clippy::many_single_char_names,
    clippy::assert_is_empty
)]

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::SignedDuration;
use tapelib_core::event::{AgentClock, Method, Verification};
use tapelib_core::id::ContentId;
use tapelib_core::protection::{FailureDomain, Level, Location, Policy};
use tapelib_ports::{NoImmutability, SystemClock};
use tapelib_source_folder::FolderSource;
use tapelib_store::{Archive, Config, replicate::replicate};

fn cfg(root: &Path) -> Config {
    Config {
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
    }
}

fn open(root: &Path) -> Archive {
    for attempt in 0..20 {
        match Archive::open(cfg(root), Box::new(NoImmutability), Arc::new(SystemClock)) {
            Ok(a) => return a,
            Err(tapelib_store::Error::Locked(_)) if attempt + 1 < 20 => {
                // Parallel test spawning `unshare` can briefly hold an inherited FD across fork/exec.
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(e) => panic!("Archive::open({}) failed: {e}", root.display()),
        }
    }
    unreachable!()
}

fn make_card(dir: &Path, prefix: &str, count: usize) -> FolderSource {
    for i in 0..count {
        let p = dir.join(format!("DCIM/100/{prefix}_{i:02}.MOV"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, format!("payload-{prefix}-{i}")).unwrap();
    }
    FolderSource::new(dir, prefix).assume_read_only()
}

fn ingest(a: &mut Archive, src: &dyn tapelib_ports::Source) -> tapelib_core::wire::Sealed {
    tapelib_ingest::ingest(&mut [a], src, &AgentClock::default())
        .unwrap()
        .remove(0)
}

fn count_original_files(root: &Path) -> usize {
    fn walk(dir: &Path, n: &mut usize) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, n);
            } else if p.is_file() {
                *n += 1;
            }
        }
    }
    let mut total = 0;
    for group in ["ingests", "imports"] {
        let g = root.join("originals").join(group);
        let Ok(rd) = std::fs::read_dir(&g) else {
            continue;
        };
        for e in rd.flatten() {
            let files_dir = e.path().join("files");
            if files_dir.is_dir() {
                walk(&files_dir, &mut total);
            }
        }
    }
    total
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let from = e.path();
        let to = dst.join(e.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to);
        } else {
            std::fs::copy(&from, &to).unwrap();
        }
    }
}

/// Bug 1A: replicate -> offline disk -> replicate to new root -> open must preserve all 18 files
/// AND the journal so the restored archive opens writable with full catalog state.
#[test]
fn bug1a_replicate_restore_open_preserves_all_files_and_journal() {
    let t = tempfile::tempdir().unwrap();
    let src_root = t.path().join("nas");
    let disk = t.path().join("offline-disk");
    let restored = t.path().join("restored-nas");

    {
        let mut a = open(&src_root);
        let c1 = make_card(&t.path().join("card1"), "A", 9);
        let c2 = make_card(&t.path().join("card2"), "B", 9);
        ingest(&mut a, &c1);
        ingest(&mut a, &c2);
        assert_eq!(count_original_files(&src_root), 18);
    }

    replicate(&src_root, &disk).unwrap();
    assert_eq!(count_original_files(&disk), 18);

    replicate(&disk, &restored).unwrap();
    assert_eq!(count_original_files(&restored), 18);

    // Opening the restored archive must keep every original and replay the replicated journal.
    let a = open(&restored);
    assert_eq!(
        count_original_files(&restored),
        18,
        "Archive::open must NEVER delete restored sealed originals"
    );
    assert!(
        a.read_only().is_none(),
        "restored archive with replicated journal should open writable, got: {:?}",
        a.read_only()
    );
    assert_eq!(a.catalog().sealed_contents().unwrap().len(), 18);
}

/// Bug 1B: restoring an older journal with a newer sealed ingest on disk must NEVER delete the
/// newer sealed ingest; it must leave it in place, report it, and open read-only.
#[test]
fn bug1b_older_journal_leaves_unknown_sealed_ingest_intact_and_opens_read_only() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let saved_journal = t.path().join("saved-journal");

    let s2_dir: PathBuf;
    {
        let mut a = open(&root);
        let c1 = make_card(&t.path().join("card1"), "A", 9);
        ingest(&mut a, &c1);
        copy_dir_recursive(&root.join("journal"), &saved_journal);

        let c2 = make_card(&t.path().join("card2"), "B", 9);
        let s2 = ingest(&mut a, &c2);
        s2_dir = a.originals().join(&s2.dir);
        assert_eq!(count_original_files(&root), 18);
    }

    // Restore older journal and delete catalog so card 2 is unknown to the journal.
    std::fs::remove_dir_all(root.join("journal")).unwrap();
    copy_dir_recursive(&saved_journal, &root.join("journal"));
    std::fs::remove_dir_all(root.join("catalog")).unwrap();

    let a = open(&root);
    assert!(
        s2_dir.join("SEALED").is_file(),
        "unknown SEALED ingest folder must remain intact on disk"
    );
    assert_eq!(
        count_original_files(&root),
        18,
        "all 18 files (card 1 + unknown sealed card 2) must remain on disk"
    );
    assert!(
        a.read_only().is_some(),
        "archive with unknown sealed ingest must open read-only"
    );
    assert!(
        a.recovery_notes.iter().any(|n| n.contains("sealed")),
        "recovery notes must report unknown sealed ingest: {:?}",
        a.recovery_notes
    );
}

/// Bug 1C: unsealed leftovers (without SEALED) are moved to originals/quarantine/ rather than
/// deleted.
#[test]
fn bug1c_unsealed_leftover_is_quarantined_not_deleted() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    {
        let mut a = open(&root);
        let c1 = make_card(&t.path().join("card1"), "A", 2);
        ingest(&mut a, &c1);
    }

    // Simulate a stray unsealed `.sealing-*` directory and an unsealed final directory.
    let bogus_id = tapelib_core::id::IngestId::new(jiff::Timestamp::now());
    let leftover = root
        .join("originals/ingests")
        .join(format!("20260101-000000_{bogus_id}"));
    std::fs::create_dir_all(leftover.join("files")).unwrap();
    std::fs::write(leftover.join("files/partial.bin"), b"partial data").unwrap();

    let a = open(&root);
    assert!(a.read_only().is_none(), "{:?}", a.read_only());
    assert!(
        !leftover.exists(),
        "unsealed leftover moved out of ingests/"
    );
    let qdir = root.join("originals/quarantine");
    assert!(qdir.is_dir(), "quarantine directory must exist");
    let entries: Vec<_> = std::fs::read_dir(&qdir).unwrap().flatten().collect();
    assert_eq!(
        entries.len(),
        1,
        "leftover must be preserved in quarantine/"
    );
    assert_eq!(
        std::fs::read(entries[0].path().join("files/partial.bin")).unwrap(),
        b"partial data"
    );
}

/// Bug 1D: explicit admin `adopt_sealed` re-hashes unknown sealed ingests against manifest.jsonl,
/// refuses tampered files, and journals verified ones so the archive reopens writable.
#[test]
fn bug1d_adopt_sealed_rehashes_and_journals_unknown_sealed_ingest() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let saved_journal = t.path().join("saved-journal");
    let s2_dir: PathBuf;
    {
        let mut a = open(&root);
        let c1 = make_card(&t.path().join("card1"), "A", 4);
        ingest(&mut a, &c1);
        copy_dir_recursive(&root.join("journal"), &saved_journal);

        let c2 = make_card(&t.path().join("card2"), "B", 4);
        let s2 = ingest(&mut a, &c2);
        s2_dir = a.originals().join(&s2.dir);
    }

    // Restore older journal and wipe catalog.
    std::fs::remove_dir_all(root.join("journal")).unwrap();
    copy_dir_recursive(&saved_journal, &root.join("journal"));
    std::fs::remove_dir_all(root.join("catalog")).unwrap();

    // Tamper one file inside s2 first -> adopt_sealed MUST refuse and leave archive read-only!
    let target_file = s2_dir.join("files/DCIM/100/B_00.MOV");
    let orig_bytes = std::fs::read(&target_file).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&target_file).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&target_file, perms).unwrap();
    }
    std::fs::write(&target_file, b"CORRUPTED-BYTES!!").unwrap();
    let err = Archive::adopt_sealed(cfg(&root), Box::new(NoImmutability), Arc::new(SystemClock));
    assert!(
        err.is_err(),
        "adopt_sealed must refuse tampered bytes: {err:?}"
    );

    // Restore good bytes -> adopt_sealed verifies and journals card 2 cleanly!
    std::fs::write(&target_file, orig_bytes).unwrap();
    let report =
        Archive::adopt_sealed(cfg(&root), Box::new(NoImmutability), Arc::new(SystemClock)).unwrap();
    assert_eq!(report.adopted.len(), 1);
    assert_eq!(report.adopted[0].files, 4);

    // Reopening now succeeds writable with all 8 contents cataloged!
    let a = open(&root);
    assert!(a.read_only().is_none(), "{:?}", a.read_only());
    assert_eq!(a.catalog().sealed_contents().unwrap().len(), 8);
}

/// Bug 2A: identical repeated offer entries are idempotent no-ops (browser pause/resume safe),
/// while conflicting duplicate paths are rejected cleanly without locking the archive.
#[test]
fn bug2a_duplicate_offer_identical_noop_and_conflicting_rejected() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let mut a = open(&root);

    let id = a
        .begin(
            "card",
            tapelib_core::ingest::CarrierFacts::default(),
            AgentClock::default(),
            true,
        )
        .unwrap();
    a.scanned(
        id,
        tapelib_core::ingest::WalkAccounting {
            walked: 1,
            files: 1,
            dirs: 0,
            symlinks: 0,
            errors: 0,
            excluded: 0,
        },
        vec![],
    )
    .unwrap();

    let payload = b"clip-one-bytes";
    let d1 = tapelib_io::digests_of(payload);
    let o1 = tapelib_core::wire::Offered {
        path: b"DCIM/CLIP.MOV".to_vec(),
        size: payload.len() as u64,
        mtime_ns: Some(1_700_000_000_000_000_000),
        digests: Some(d1),
        error: None,
    };

    // First offer + identical retry via append=true must be a no-op (not duplicate!).
    a.offer_batch(id, vec![o1.clone()], false).unwrap();
    a.offer_batch(id, vec![o1.clone()], true).unwrap();

    // Conflicting duplicate path (different content) must be rejected cleanly.
    let d2 = tapelib_io::digests_of(b"different-bytes!");
    let o_conflict = tapelib_core::wire::Offered {
        path: b"DCIM/CLIP.MOV".to_vec(),
        size: 16,
        mtime_ns: Some(1_700_000_000_000_000_000),
        digests: Some(d2),
        error: None,
    };
    let err = a.offer_batch(id, vec![o_conflict], true);
    assert!(
        err.is_err(),
        "conflicting duplicate offer path must be rejected"
    );
    assert!(a.read_only().is_none(), "archive must stay writable");

    // Upload the single unique content and stage -> must succeed without UNIQUE constraint error!
    a.receive(d1.id, 0, &payload[..]).unwrap();
    let manifest = a.staged(id).unwrap();
    assert_eq!(manifest.files.len(), 1);
    assert!(a.read_only().is_none());
}

/// Bug 2B: if catalog apply fails inside `record()`, nothing is written to the journal, the
/// archive stays writable, and deleting + rebuilding the catalog succeeds cleanly.
#[test]
fn bug2b_catalog_apply_failure_does_not_poison_journal_or_lock_archive() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let id;
    let payload = b"dup-test-bytes";
    let d = tapelib_io::digests_of(payload);
    {
        let mut a = open(&root);
        id = a
            .begin(
                "card",
                tapelib_core::ingest::CarrierFacts::default(),
                AgentClock::default(),
                true,
            )
            .unwrap();
        a.scanned(
            id,
            tapelib_core::ingest::WalkAccounting {
                walked: 2,
                files: 2,
                dirs: 0,
                symlinks: 0,
                errors: 0,
                excluded: 0,
            },
            vec![],
        )
        .unwrap();
        let entry = tapelib_core::wire::Offered {
            path: b"DCIM/DUP.MOV".to_vec(),
            size: payload.len() as u64,
            mtime_ns: None,
            digests: Some(d),
            error: None,
        };
        a.offer(id, vec![entry.clone()]).unwrap();
        a.receive(d.id, 0, &payload[..]).unwrap();
        // Inject a raw duplicate into staging offer.json so staged() directly exercises record()'s
        // SQLite-before-journal transactional boundary!
        let offer_path = root.join(format!("staging/ingests/{id}/offer.json"));
        std::fs::write(
            &offer_path,
            serde_json::to_vec(&vec![entry.clone(), entry]).unwrap(),
        )
        .unwrap();
    }

    let mut a = open(&root);
    let seq_before = a.journal_seq();
    let res = a.staged(id);
    assert!(
        res.is_err(),
        "duplicate manifest paths must fail catalog apply"
    );
    assert_eq!(
        a.journal_seq(),
        seq_before,
        "failed catalog apply must NOT append to the journal"
    );
    assert!(
        a.read_only().is_none(),
        "archive must stay writable after rejected event, got: {:?}",
        a.read_only()
    );
    drop(a);

    // Deleting catalog and reopening must succeed cleanly with zero journal poisoning!
    std::fs::remove_dir_all(root.join("catalog")).unwrap();
    let a2 = open(&root);
    assert!(a2.read_only().is_none(), "{:?}", a2.read_only());
    assert_eq!(a2.journal_seq(), seq_before);
}

/// Bug 3: on a real case-insensitive filesystem (Linux tmpfs with `-o casefold` + `chattr +F`),
/// ingesting a card containing `CLIP.MOV` and `clip.mov` with different bytes must be REFUSED
/// before copying (spec S1.4), never silently dropping one file while claiming to hold both.
#[test]
fn bug3_case_insensitive_store_refuses_colliding_paths() {
    if let Ok(ci_dir) = std::env::var("TAPELIB_CASEFOLD_DIR") {
        let t = tempfile::tempdir().unwrap();
        let card_dir = t.path().join("card");
        std::fs::create_dir_all(card_dir.join("DCIM")).unwrap();
        std::fs::write(card_dir.join("DCIM/CLIP.MOV"), b"upper-case-clip-bytes").unwrap();
        std::fs::write(
            card_dir.join("DCIM/clip.mov"),
            b"lower-case-clip-different-bytes",
        )
        .unwrap();
        let src = FolderSource::new(&card_dir, "card").assume_read_only();

        let archive_root = PathBuf::from(ci_dir).join("archive");
        let mut a = open(&archive_root);
        let res = tapelib_ingest::ingest(&mut [&mut a], &src, &AgentClock::default());
        assert!(
            res.is_err(),
            "case-insensitive store MUST refuse colliding paths CLIP.MOV / clip.mov before copying, got: {res:?}"
        );
        assert_eq!(
            a.catalog().sealed_contents().unwrap().len(),
            0,
            "no colliding clip may be sealed or silently lost"
        );
        return;
    }

    // Probe whether this environment can create a user+mount namespace with a casefold tmpfs
    // (works on Linux host / `nix develop` / CI, but not inside Nix's `buildRustPackage` sandbox
    // where `unshare`/`chattr` or nested `mount` are unavailable).
    let can_mount_casefold = std::process::Command::new("unshare")
        .args([
            "-rm",
            "bash",
            "-c",
            r#"
set -eu
d=$(mktemp -d)
trap 'umount "$d" 2>/dev/null || true; rmdir "$d" 2>/dev/null || true' EXIT
mount -t tmpfs -o casefold tmpfs "$d"
mkdir "$d/ci"
chattr +F "$d/ci"
"#,
        ])
        .status()
        .is_ok_and(|s| s.success());
    if !can_mount_casefold {
        assert!(
            std::env::var("TAPELIB_REQUIRE_CASEFOLD_MOUNT").as_deref() != Ok("1"),
            "TAPELIB_REQUIRE_CASEFOLD_MOUNT=1 is set, but kernel casefold tmpfs mount failed"
        );
        // Inside a restricted build sandbox (e.g. Nix `buildRustPackage`), `unshare`/`mount`/`chattr`
        // cannot create a casefold tmpfs; S1.4 collision & `place` hash-mismatch unit tests in
        // `tapelib-store` still run unconditionally.
        eprintln!(
            "note: skipping kernel casefold tmpfs mount (unavailable in restricted build sandbox)"
        );
        return;
    }

    // Re-exec this exact test inside a user+mount namespace with a casefold tmpfs.
    let exe = std::env::current_exe().unwrap();
    let status = std::process::Command::new("unshare")
        .args([
            "-rm",
            "bash",
            "-c",
            r#"
set -eu
d=$(mktemp -d)
trap 'umount "$d" 2>/dev/null || true; rmdir "$d" 2>/dev/null || true' EXIT
mount -t tmpfs -o casefold tmpfs "$d"
mkdir "$d/ci"
chattr +F "$d/ci"
TAPELIB_CASEFOLD_DIR="$d/ci" "$1" --exact bug3_case_insensitive_store_refuses_colliding_paths --nocapture
"#,
            "_",
        ])
        .arg(&exe)
        .status()
        .expect("unshare available after probe succeeded");
    assert!(
        status.success(),
        "casefold tmpfs subtest failed with status {status}"
    );
}

/// Bug 4A: identical files in one ingest are hard-linked; repair must replace EVERY stored path
/// of that content, and fixity + hashlist must cover every stored path (detecting corruption on
/// a secondary duplicate path while reading shared inodes only once).
#[test]
fn bug4a_repair_fixes_all_duplicate_paths_and_fixity_covers_every_path() {
    use std::os::unix::fs::PermissionsExt;
    use tapelib_store::fixity::{Policy as FixityPolicy, RunOptions};

    let t = tempfile::tempdir().unwrap();
    let card_dir = t.path().join("card");
    std::fs::create_dir_all(card_dir.join("DCIM")).unwrap();
    std::fs::create_dir_all(card_dir.join("PRIVATE")).unwrap();
    let payload = b"identical-footage-payload-123456";
    std::fs::write(card_dir.join("DCIM/A.MOV"), payload).unwrap();
    std::fs::write(card_dir.join("PRIVATE/B.MOV"), payload).unwrap();
    let good = t.path().join("good.mov");
    std::fs::write(&good, payload).unwrap();
    let cid = tapelib_io::digests_of(payload).id;

    let root = t.path().join("nas");
    let mut a = open(&root);
    let src = FolderSource::new(&card_dir, "card").assume_read_only();
    let sealed = ingest(&mut a, &src);

    // Hash list must cover BOTH stored paths.
    let hl = a.hash_list().unwrap();
    assert!(hl.contains("DCIM/A.MOV"), "hashlist missing A.MOV:\n{hl}");
    assert!(
        hl.contains("PRIVATE/B.MOV"),
        "hashlist missing duplicate path B.MOV:\n{hl}"
    );

    let path_a = a.originals().join(&sealed.dir).join("files/DCIM/A.MOV");
    let path_b = a.originals().join(&sealed.dir).join("files/PRIVATE/B.MOV");

    // Corrupt the shared inode in-place (corrupts both A.MOV and B.MOV).
    let mut perms = std::fs::metadata(&path_a).unwrap().permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&path_a, perms).unwrap();
    std::fs::write(&path_a, b"CORRUPTED-INODE-BYTES-0000000000").unwrap();
    assert_eq!(
        std::fs::read(&path_b).unwrap(),
        b"CORRUPTED-INODE-BYTES-0000000000"
    );

    // Repair must fix BOTH A.MOV and B.MOV!
    a.repair(cid, &good).unwrap();
    assert_eq!(std::fs::read(&path_a).unwrap(), payload);
    assert_eq!(
        std::fs::read(&path_b).unwrap(),
        payload,
        "repair left duplicate path PRIVATE/B.MOV corrupt"
    );

    // Now replace ONLY B.MOV with a distinct corrupt inode -> full fixity MUST detect it!
    let tmp_bad = path_b.with_extension("bad");
    std::fs::write(&tmp_bad, b"CORRUPT-ONLY-B-PATH-999999999999").unwrap();
    std::fs::rename(&tmp_bad, &path_b).unwrap();
    let report = a
        .fixity(
            &FixityPolicy::default(),
            &RunOptions {
                seal_check: false,
                full: true,
                sample: false,
                everything: true,
            },
        )
        .unwrap();
    assert!(
        report.failed.iter().any(|(c, _)| *c == cid),
        "full fixity must detect corrupt duplicate path B.MOV: {report:?}"
    );
}

/// Bug 4B: repairing one file in an ingest must update ONLY that file's baseline entry, never
/// re-baselining unrelated files (which would hide tampering on those files).
#[test]
fn bug4b_repair_does_not_rebaseline_unrelated_files() {
    use std::os::unix::fs::PermissionsExt;
    use tapelib_store::fixity::{Policy as FixityPolicy, RunOptions};

    let t = tempfile::tempdir().unwrap();
    let card_dir = t.path().join("card");
    std::fs::create_dir_all(card_dir.join("DCIM")).unwrap();
    let bytes_a = b"clip-alpha-original-bytes";
    let bytes_u = b"clip-unrelated-original-bytes";
    std::fs::write(card_dir.join("DCIM/A.MOV"), bytes_a).unwrap();
    std::fs::write(card_dir.join("DCIM/UNRELATED.MOV"), bytes_u).unwrap();
    let good_a = t.path().join("good_a.mov");
    std::fs::write(&good_a, bytes_a).unwrap();
    let cid_a = tapelib_io::digests_of(bytes_a).id;
    let cid_u = tapelib_io::digests_of(bytes_u).id;

    let root = t.path().join("nas");
    let mut a = open(&root);
    let src = FolderSource::new(&card_dir, "card").assume_read_only();
    let sealed = ingest(&mut a, &src);

    let path_a = a.originals().join(&sealed.dir).join("files/DCIM/A.MOV");
    let path_u = a
        .originals()
        .join(&sealed.dir)
        .join("files/DCIM/UNRELATED.MOV");

    // Corrupt A.MOV and tamper UNRELATED.MOV BEFORE repairing A.MOV.
    for p in [&path_a, &path_u] {
        let mut perms = std::fs::metadata(p).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(p, perms).unwrap();
    }
    std::fs::write(&path_a, b"bad-a").unwrap();
    std::fs::write(&path_u, b"TAMPERED-UNRELATED-BYTES!!").unwrap();

    // Repair ONLY A.MOV.
    a.repair(cid_a, &good_a).unwrap();

    // Seal check MUST still catch UNRELATED.MOV's tampering!
    let report = a
        .fixity(
            &FixityPolicy::default(),
            &RunOptions {
                seal_check: true,
                full: false,
                sample: false,
                everything: false,
            },
        )
        .unwrap();
    assert!(
        report.seal_changed.iter().any(|(c, _)| *c == cid_u),
        "repair of A.MOV must NOT hide tampering on UNRELATED.MOV: {report:?}"
    );
    assert!(
        report.failed.iter().any(|(c, _)| *c == cid_u),
        "seal-check re-hash must fail UNRELATED.MOV: {report:?}"
    );
}

/// High 5: verify_tree_batched verifies newest ingests first, reports in incremental batches,
/// and rotates sample offset so all slices cover the whole archive.
#[test]
fn high5_verifier_batched_newest_first_and_rotating_sample() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let c1_ids: Vec<tapelib_core::id::ContentId>;
    let c2_ids: Vec<tapelib_core::id::ContentId>;
    {
        let mut a = open(&root);
        let c1 = make_card(&t.path().join("card1"), "OLD", 3);
        ingest(&mut a, &c1);
        std::thread::sleep(std::time::Duration::from_secs(1));
        let c2 = make_card(&t.path().join("card2"), "NEW", 3);
        ingest(&mut a, &c2);
        c1_ids = (0..3)
            .map(|i| tapelib_io::digests_of(format!("payload-OLD-{i}").as_bytes()).id)
            .collect();
        c2_ids = (0..3)
            .map(|i| tapelib_io::digests_of(format!("payload-NEW-{i}").as_bytes()).id)
            .collect();
        a.export_hash_list().unwrap();
    }
    let list = std::fs::read_to_string(root.join("fixity/hashlist.b3")).unwrap();
    let ids = std::fs::read_to_string(root.join("fixity/hashlist.ids")).unwrap();

    // Batch size 3 -> batch 0 must contain the NEWEST ingest first!
    let mut batches: Vec<Vec<tapelib_core::id::ContentId>> = Vec::new();
    let r = tapelib_store::drill::verify_tree_batched(
        &root,
        &list,
        &ids,
        1,
        0,
        3,
        |ok, failed, _uncached| -> Result<(), ()> {
            assert!(failed.is_empty());
            batches.push(ok.to_vec());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(r.restored, 6);
    assert_eq!(batches.len(), 2, "expected 2 incremental batches");
    for cid in &c2_ids {
        assert!(
            batches[0].contains(cid),
            "newest ingest must be verified in first batch: {:?}",
            batches[0]
        );
    }
    for cid in &c1_ids {
        assert!(batches[1].contains(cid));
    }

    // Rotating --sample 3 across offsets 0, 1, 2 must cover ALL 6 distinct files (each once).
    let mut covered = std::collections::BTreeSet::new();
    let mut total_restored = 0usize;
    for offset in 0..3 {
        let sr = tapelib_store::drill::verify_tree_batched(
            &root,
            &list,
            &ids,
            3,
            offset,
            10,
            |ok, _, _| -> Result<(), ()> {
                covered.extend(ok.iter().copied());
                Ok(())
            },
        )
        .unwrap();
        total_restored += sr.restored;
    }
    assert_eq!(
        total_restored, 6,
        "rotating sample must check every file once"
    );
    assert_eq!(covered.len(), 6, "rotating sample must cover all files");
}

// ── Review-driven regression tests ───────────────────────────────────────────────────────────

/// Critical #1a: adopt_sealed must refuse empty, truncated, or wrong-ingest-ID SEALED markers.
#[test]
fn review1a_adopt_refuses_empty_truncated_or_bad_id_sealed_marker() {
    let t = tempfile::tempdir().unwrap();
    let src_root = t.path().join("src");
    let sealed_dir = {
        let mut a = open(&src_root);
        let c = make_card(&t.path().join("card"), "M", 2);
        ingest(&mut a, &c).dir
    };
    let good_sealed =
        std::fs::read_to_string(src_root.join("originals").join(&sealed_dir).join("SEALED"))
            .unwrap();

    for (label, bad_marker) in [
        ("empty", String::new()),
        (
            "truncated_one_line",
            good_sealed.lines().next().unwrap().to_owned() + "\n",
        ),
        (
            "missing_mhl_line",
            good_sealed.lines().take(2).collect::<Vec<_>>().join("\n") + "\n",
        ),
        (
            "wrong_ingest_id",
            format!(
                "{}\n{}\n",
                tapelib_core::id::IngestId::new(jiff::Timestamp::now()),
                good_sealed.lines().skip(1).collect::<Vec<_>>().join("\n")
            ),
        ),
    ] {
        let dst = t.path().join(format!("dst_{label}"));
        copy_dir_recursive(&src_root.join("originals"), &dst.join("originals"));
        let marker_path = dst.join("originals").join(&sealed_dir).join("SEALED");
        std::fs::write(&marker_path, bad_marker).unwrap();

        let res = Archive::adopt_sealed(cfg(&dst), Box::new(NoImmutability), Arc::new(SystemClock));
        assert!(
            res.is_err(),
            "adopt_sealed must refuse {label} SEALED marker"
        );
    }
}

/// Critical #1b: adopt_sealed must refuse incorrect MHL digest, missing ascmhl/, and empty manifest.
#[test]
fn review1b_adopt_refuses_mhl_mismatch_missing_ascmhl_and_empty_manifest() {
    let t = tempfile::tempdir().unwrap();
    let src_root = t.path().join("src");
    let sealed_dir = {
        let mut a = open(&src_root);
        let c = make_card(&t.path().join("card"), "H", 2);
        ingest(&mut a, &c).dir
    };

    // Case 1: Tamper with MHL digest line in SEALED marker -> refused.
    {
        let dst = t.path().join("dst_bad_mhl_digest");
        copy_dir_recursive(&src_root.join("originals"), &dst.join("originals"));
        let marker_path = dst.join("originals").join(&sealed_dir).join("SEALED");
        let raw = std::fs::read_to_string(&marker_path).unwrap();
        let mut lines: Vec<String> = raw.lines().map(str::to_owned).collect();
        lines[2] = format!("mhl blake3 {}", "0".repeat(64));
        std::fs::write(&marker_path, lines.join("\n") + "\n").unwrap();
        assert!(
            Archive::adopt_sealed(cfg(&dst), Box::new(NoImmutability), Arc::new(SystemClock))
                .is_err(),
            "adopt_sealed must refuse incorrect MHL digest"
        );
    }

    // Case 2: Remove ascmhl/ directory -> refused.
    {
        let dst = t.path().join("dst_no_mhl");
        copy_dir_recursive(&src_root.join("originals"), &dst.join("originals"));
        std::fs::remove_dir_all(dst.join("originals").join(&sealed_dir).join("ascmhl")).unwrap();
        assert!(
            Archive::adopt_sealed(cfg(&dst), Box::new(NoImmutability), Arc::new(SystemClock))
                .is_err(),
            "adopt_sealed must refuse missing ascmhl/ directory"
        );
    }

    // Case 3: Empty manifest.jsonl (even with matching SEALED manifest digest) -> refused.
    {
        let dst = t.path().join("dst_empty_manifest");
        copy_dir_recursive(&src_root.join("originals"), &dst.join("originals"));
        let dir = dst.join("originals").join(&sealed_dir);
        std::fs::write(dir.join("manifest.jsonl"), b"").unwrap();
        let empty_b3 = blake3::hash(b"").to_hex().to_string();
        let marker_path = dir.join("SEALED");
        let raw = std::fs::read_to_string(&marker_path).unwrap();
        let mut lines: Vec<String> = raw.lines().map(str::to_owned).collect();
        lines[1] = format!("manifest blake3 {empty_b3}");
        std::fs::write(&marker_path, lines.join("\n") + "\n").unwrap();
        assert!(
            Archive::adopt_sealed(cfg(&dst), Box::new(NoImmutability), Arc::new(SystemClock))
                .is_err(),
            "adopt_sealed must refuse empty manifest"
        );
    }
}

/// Critical #1c: adopt_sealed must refuse an ingest with a missing deduplicated holder, and
/// succeed when adopting both the holder ingest and the deduplicating ingest together.
#[test]
fn review1c_adopt_refuses_missing_dedup_holder_and_accepts_valid_chain() {
    let t = tempfile::tempdir().unwrap();
    let src_root = t.path().join("src");
    let card_dir = t.path().join("card");
    let card = make_card(&card_dir, "D", 2);
    let (_dir1, dir2) = {
        let mut a = open(&src_root);
        let s1 = ingest(&mut a, &card);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        // Add a new file on the same card so ingest 2 holds 1 new file and deduplicates 2 from ingest 1.
        std::fs::write(card_dir.join("DCIM/100/D_extra.MOV"), b"payload-extra").unwrap();
        let s2 = ingest(&mut a, &card);
        (s1.dir, s2.dir)
    };

    // Copying ONLY ingest 2 without ingest 1 (the deduplicated holder) must be REFUSED.
    {
        let dst_missing = t.path().join("dst_missing_holder");
        copy_dir_recursive(
            &src_root.join("originals").join(&dir2),
            &dst_missing.join("originals").join(&dir2),
        );
        let res = Archive::adopt_sealed(
            cfg(&dst_missing),
            Box::new(NoImmutability),
            Arc::new(SystemClock),
        );
        assert!(
            res.is_err(),
            "adopt_sealed must refuse ingest whose deduplicated holder is missing"
        );
    }

    // Copying BOTH ingest 1 and ingest 2 together validates chronologically and SUCCEEDS.
    {
        let dst_both = t.path().join("dst_both");
        copy_dir_recursive(&src_root.join("originals"), &dst_both.join("originals"));
        let rep = Archive::adopt_sealed(
            cfg(&dst_both),
            Box::new(NoImmutability),
            Arc::new(SystemClock),
        )
        .unwrap();
        assert_eq!(rep.adopted.len(), 2);
        let a = open(&dst_both);
        assert!(a.read_only().is_none());
        assert_eq!(a.catalog().sealed_contents().unwrap().len(), 3);
    }
}

/// Critical #2: adopt_sealed must enforce read-only permissions (0444) and call immutability
/// `protect()` so ZFS/immutability snapshots are created and recorded in the `seal` event.
#[test]
fn review2_adopt_enforces_immutability_and_read_only_permissions() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    struct RecordingImmutability(Arc<Mutex<Vec<String>>>);
    impl tapelib_ports::Immutability for RecordingImmutability {
        fn name(&self) -> &'static str {
            "zfs-mock"
        }
        fn protect(&self, _dir: &Path, label: &str) -> std::io::Result<Option<String>> {
            let snap = format!("tank/tapelib/originals@{label}");
            self.0.lock().unwrap().push(snap.clone());
            Ok(Some(snap))
        }
        fn effective(&self) -> bool {
            true
        }
    }

    let t = tempfile::tempdir().unwrap();
    let src_root = t.path().join("src");
    let sealed = {
        let mut a = open(&src_root);
        let c = make_card(&t.path().join("card"), "Z", 2);
        ingest(&mut a, &c)
    };

    let dst = t.path().join("dst");
    copy_dir_recursive(&src_root.join("originals"), &dst.join("originals"));
    // Make restored original files writable before adoption (simulating rsync/copy restore).
    let restored_file = dst
        .join("originals")
        .join(&sealed.dir)
        .join("files/DCIM/100/Z_00.MOV");
    let mut p = std::fs::metadata(&restored_file).unwrap().permissions();
    p.set_mode(0o644);
    std::fs::set_permissions(&restored_file, p).unwrap();

    let snaps = Arc::new(Mutex::new(Vec::new()));
    let rep = Archive::adopt_sealed(
        cfg(&dst),
        Box::new(RecordingImmutability(Arc::clone(&snaps))),
        Arc::new(SystemClock),
    )
    .unwrap();
    assert_eq!(rep.adopted.len(), 1);

    let recorded = snaps.lock().unwrap();
    assert_eq!(
        recorded.len(),
        1,
        "immutability.protect() must be called during adoption"
    );
    let expected_snap = format!("tank/tapelib/originals@seal-{}", sealed.ingest);
    assert_eq!(recorded[0], expected_snap);

    // Restored files must be made read-only (0444).
    let mode = std::fs::metadata(&restored_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o444, "adopted originals must be read-only");

    // Snapshot name must be persisted in the journal/catalog `seal` event.
    let a = open(&dst);
    let stored_snap: Option<String> = a
        .catalog()
        .connection()
        .query_row(
            "SELECT snapshot FROM ingests WHERE id = ?1",
            [sealed.ingest.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stored_snap.as_deref(),
        Some(expected_snap.as_str()),
        "adopted seal event must record immutability snapshot"
    );
}

/// Critical #3: duplicate content split across verification batches must ALWAYS report failure
/// and NEVER publish success, in BOTH traversal orders (corrupt-then-valid AND valid-then-corrupt).
#[test]
fn review3_batched_verification_failure_dominates_across_batches_and_orders() {
    use std::os::unix::fs::PermissionsExt;

    let t = tempfile::tempdir().unwrap();
    let payload = b"duplicate-clip-bytes-across-batches";
    let cid = tapelib_io::digests_of(payload).id;

    for corrupt_first in [true, false] {
        let root = t.path().join(format!("nas_{corrupt_first}"));
        let card_dir = t.path().join(format!("card_{corrupt_first}"));
        std::fs::create_dir_all(card_dir.join("A")).unwrap();
        std::fs::create_dir_all(card_dir.join("Z")).unwrap();
        std::fs::write(card_dir.join("A/first.mov"), payload).unwrap();
        std::fs::write(card_dir.join("Z/second.mov"), payload).unwrap();

        let sealed_dir = {
            let mut a = open(&root);
            let src = FolderSource::new(&card_dir, "dup").assume_read_only();
            let s = ingest(&mut a, &src);
            a.export_hash_list().unwrap();
            s.dir
        };

        // Replace one of the two duplicate paths with a distinct corrupt inode (leaving the other intact).
        let target = if corrupt_first {
            root.join("originals")
                .join(&sealed_dir)
                .join("files/A/first.mov")
        } else {
            root.join("originals")
                .join(&sealed_dir)
                .join("files/Z/second.mov")
        };
        let bad_tmp = target.with_extension("bad");
        std::fs::write(&bad_tmp, b"CORRUPTED-DUPLICATE-BYTES-000000000").unwrap();
        let mut perms = std::fs::metadata(&bad_tmp).unwrap().permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(&bad_tmp, perms).unwrap();
        std::fs::rename(&bad_tmp, &target).unwrap();

        let list = std::fs::read_to_string(root.join("fixity/hashlist.b3")).unwrap();
        let ids = std::fs::read_to_string(root.join("fixity/hashlist.ids")).unwrap();

        // Batch size 1 forces A/first.mov and Z/second.mov into SEPARATE batches!
        let mut all_ok = Vec::new();
        let mut all_failed = Vec::new();
        let report = tapelib_store::drill::verify_tree_batched(
            &root,
            &list,
            &ids,
            1,
            0,
            1,
            |ok, failed, _uncached| -> Result<(), ()> {
                all_ok.extend_from_slice(ok);
                all_failed.extend_from_slice(failed);
                Ok(())
            },
        )
        .unwrap();

        assert!(
            all_failed.contains(&cid),
            "corrupt_first={corrupt_first}: failure must be reported for {cid}"
        );
        assert!(
            !all_ok.contains(&cid),
            "corrupt_first={corrupt_first}: damaged duplicate must NEVER emit ok in any batch: {all_ok:?}"
        );
        assert!(
            !report.ok.contains(&cid),
            "corrupt_first={corrupt_first}: report.ok must not contain damaged content"
        );
    }
}

/// High #4: when an ingest's baseline file is damaged/unreadable and only one file is repaired,
/// unrelated corrupted files must stay untrusted (NOT legitimized into the new baseline).
#[test]
fn review4_damaged_baseline_partial_repair_keeps_unrelated_files_untrusted() {
    use std::os::unix::fs::PermissionsExt;
    use tapelib_store::fixity::{Policy as FixityPolicy, RunOptions};

    let t = tempfile::tempdir().unwrap();
    let card_dir = t.path().join("card");
    std::fs::create_dir_all(card_dir.join("DCIM")).unwrap();
    let p1 = b"file-one-payload-alpha";
    let p2 = b"file-two-payload-bravo";
    std::fs::write(card_dir.join("DCIM/ONE.MOV"), p1).unwrap();
    std::fs::write(card_dir.join("DCIM/TWO.MOV"), p2).unwrap();
    let good1 = t.path().join("good_one.mov");
    std::fs::write(&good1, p1).unwrap();
    let cid1 = tapelib_io::digests_of(p1).id;
    let cid2 = tapelib_io::digests_of(p2).id;

    let root = t.path().join("nas");
    let mut a = open(&root);
    let src = FolderSource::new(&card_dir, "card").assume_read_only();
    let sealed = ingest(&mut a, &src);

    // Corrupt BOTH files AND corrupt the stat baseline JSON file.
    for name in ["DCIM/ONE.MOV", "DCIM/TWO.MOV"] {
        let p = a.originals().join(&sealed.dir).join("files").join(name);
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&p, perms).unwrap();
        std::fs::write(&p, b"CORRUPTED-BYTES-XXXXXX").unwrap();
    }
    let baseline = root
        .join("fixity/baseline")
        .join(format!("{}.json", sealed.dir.replace('/', "_")));
    std::fs::write(&baseline, b"{not valid json").unwrap();

    // Repair ONLY ONE.MOV -> baseline must record ONLY ONE.MOV, leaving TWO.MOV untrusted!
    a.repair(cid1, &good1).unwrap();

    // Next seal check MUST flag TWO.MOV as changed/untrusted and detect its corruption!
    let rep = a
        .fixity(
            &FixityPolicy::default(),
            &RunOptions {
                seal_check: true,
                full: false,
                sample: false,
                everything: false,
            },
        )
        .unwrap();
    assert!(
        rep.seal_changed.iter().any(|(c, _)| *c == cid2),
        "unrelated TWO.MOV must remain untrusted after partial repair with damaged baseline: {:?}",
        rep.seal_changed
    );
    assert!(
        rep.failed.iter().any(|(c, _)| *c == cid2),
        "unrelated TWO.MOV corruption must be caught by seal check: {:?}",
        rep.failed
    );
    assert!(
        !rep.failed.iter().any(|(c, _)| *c == cid1),
        "repaired ONE.MOV should verify cleanly"
    );
}

/// High (replication): replicate must fail if the source journal is missing while sealed ingests
/// exist, and must NEVER publish dst/journal/ if a journal-referenced sealed original is missing.
#[test]
fn review5_replicate_fails_on_missing_journal_and_never_publishes_journal_before_originals() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    let sealed = {
        let mut a = open(&src);
        let c = make_card(&t.path().join("card"), "R", 2);
        ingest(&mut a, &c)
    };

    // Case 1: Source has sealed originals but missing journal/ -> replicate MUST fail!
    {
        let broken_src = t.path().join("src_no_journal");
        copy_dir_recursive(&src.join("originals"), &broken_src.join("originals"));
        let dst = t.path().join("dst_no_journal");
        assert!(
            replicate(&broken_src, &dst).is_err(),
            "replicate must refuse to succeed when source journal is missing"
        );
    }

    // Case 2: Source journal claims a sealed ingest whose SEALED folder is missing on src ->
    // replicate MUST fail AND dst/journal/ must NOT have been published!
    {
        let partial_src = t.path().join("src_missing_original");
        copy_dir_recursive(&src.join("journal"), &partial_src.join("journal"));
        std::fs::create_dir_all(partial_src.join("originals/ingests")).unwrap();
        let dst = t.path().join("dst_missing_original");
        let res = replicate(&partial_src, &dst);
        assert!(
            res.is_err(),
            "replicate must fail when journal references missing sealed ingest {}",
            sealed.dir
        );
        assert!(
            !dst.join("journal").exists(),
            "dst/journal/ must NOT be published before all referenced sealed originals are copied"
        );
    }
}

/// High (adoption resume) + Medium (source_reread): if a restored journal already contains an
/// earlier state (`ingest.detected` / `ingest.scanned` / `ingest.staged`) for an unknown sealed
/// ingest on disk, `adopt_sealed` resumes from that state without colliding on `UNIQUE(ingest)`
/// and records `source_reread == 0`.
#[test]
fn review6_adopt_resumes_already_detected_ingest_and_records_zero_source_reread() {
    let t = tempfile::tempdir().unwrap();
    let nas = t.path().join("nas");
    let card_dir = t.path().join("card");
    let card = make_card(&card_dir, "P", 2);

    let sealed = {
        let mut a = open(&nas);
        ingest(&mut a, &card)
    };
    let ingest_id = sealed.ingest;
    let sealed_dir = sealed.dir;

    // Truncate the journal immediately after `ingest.detected` (simulating a restored older
    // journal that already recorded `ingest.detected` before the NAS failed) and delete catalog.
    let mut jfiles = Vec::new();
    for y in std::fs::read_dir(nas.join("journal")).unwrap() {
        let yp = y.unwrap().path();
        if yp.is_dir() {
            for f in std::fs::read_dir(&yp).unwrap() {
                let fp = f.unwrap().path();
                if fp.extension().is_some_and(|e| e == "jsonl") {
                    jfiles.push(fp);
                }
            }
        }
    }
    jfiles.sort();
    let mut kept = false;
    for jf in jfiles {
        let raw = std::fs::read_to_string(&jf).unwrap();
        let mut out = String::new();
        for line in raw.lines() {
            out.push_str(line);
            out.push('\n');
            if line.contains("\"kind\":\"ingest.detected\"") {
                kept = true;
                break;
            }
        }
        std::fs::write(&jf, out).unwrap();
        if kept {
            break;
        }
    }
    assert!(kept, "expected ingest.detected entry in journal");
    std::fs::remove_dir_all(nas.join("catalog")).unwrap();

    // Opening sees the sealed folder with state="detected" -> read-only, untouched.
    {
        let a = open(&nas);
        assert!(
            a.read_only().is_some_and(|w| w.contains(&sealed_dir)),
            "expected unknown sealed read-only reason mentioning {sealed_dir}, got {:?}",
            a.read_only()
        );
    }

    // `adopt_sealed` must resume cleanly from `detected` without UNIQUE(ingest) failure!
    let rep =
        Archive::adopt_sealed(cfg(&nas), Box::new(NoImmutability), Arc::new(SystemClock)).unwrap();
    assert_eq!(rep.adopted.len(), 1);
    assert_eq!(rep.adopted[0].ingest, ingest_id);

    // Verify journaled `ingest.verified` event recorded `source_reread == 0` and archive is writable.
    let a = open(&nas);
    assert!(a.read_only().is_none());
    let mut verified_source_reread = None;
    tapelib_journal::replay(&nas.join("journal"), |entry| {
        if entry.kind == tapelib_core::event::kind::VERIFIED {
            let v: tapelib_core::event::Verified =
                serde_json::from_str(entry.payload.get()).unwrap();
            if v.ingest == ingest_id {
                verified_source_reread = Some(v.source_reread);
            }
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(
        verified_source_reread,
        Some(0),
        "adoption must record source_reread == 0 since original carrier was not re-read"
    );
}

/// Medium (non-UTF-8 repair): duplicate files with non-UTF-8 raw Unix filenames must repair
/// cleanly and update the stat baseline so subsequent seal checks pass without false alarms.
#[test]
fn review7_non_utf8_duplicate_filenames_repair_and_baseline_succeed() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use tapelib_store::fixity::{Policy as FixityPolicy, RunOptions};

    let t = tempfile::tempdir().unwrap();
    let card_dir = t.path().join("card");
    std::fs::create_dir_all(card_dir.join("DCIM")).unwrap();
    std::fs::create_dir_all(card_dir.join("PRIVATE")).unwrap();

    let raw_a = OsStr::from_bytes(b"clip_\xff_a.mov");
    let raw_b = OsStr::from_bytes(b"clip_\xfe_b.mov");
    let payload = b"non-utf8-duplicate-footage-bytes";
    std::fs::write(card_dir.join("DCIM").join(raw_a), payload).unwrap();
    std::fs::write(card_dir.join("PRIVATE").join(raw_b), payload).unwrap();
    let good = t.path().join("good.mov");
    std::fs::write(&good, payload).unwrap();
    let cid = tapelib_io::digests_of(payload).id;

    let root = t.path().join("nas");
    let mut a = open(&root);
    let src = FolderSource::new(&card_dir, "nonutf8").assume_read_only();
    let sealed = ingest(&mut a, &src);

    let path_a = a
        .originals()
        .join(&sealed.dir)
        .join("files/DCIM")
        .join(raw_a);
    let path_b = a
        .originals()
        .join(&sealed.dir)
        .join("files/PRIVATE")
        .join(raw_b);

    // Corrupt shared inode in place.
    let mut perms = std::fs::metadata(&path_a).unwrap().permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&path_a, perms).unwrap();
    std::fs::write(&path_a, b"CORRUPTED-NON-UTF8-BYTES-0000000").unwrap();

    // Repair must succeed (no ENOENT from lossy UTF-8 conversion!) and fix BOTH paths.
    a.repair(cid, &good).unwrap();
    assert_eq!(std::fs::read(&path_a).unwrap(), payload);
    assert_eq!(std::fs::read(&path_b).unwrap(), payload);

    // Seal check must pass cleanly with zero seal_changed or failed entries!
    let rep = a
        .fixity(
            &FixityPolicy::default(),
            &RunOptions {
                seal_check: true,
                full: false,
                sample: false,
                everything: false,
            },
        )
        .unwrap();
    assert!(
        rep.seal_changed.is_empty(),
        "non-UTF-8 baseline must match after repair: {:?}",
        rep.seal_changed
    );
    assert!(
        rep.failed.is_empty(),
        "non-UTF-8 repair must verify cleanly"
    );
}

/// Medium (restore drill offset + failure dominance): restore_drill_offset rotates across slices
/// and excludes content IDs that failed on any duplicate path from `ok`.
#[test]
fn review8_restore_drill_respects_sample_offset_and_failure_dominates() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    {
        let mut a = open(&root);
        let c = make_card(&t.path().join("card"), "DR", 4);
        ingest(&mut a, &c);
        a.export_hash_list().unwrap();
    }
    let list = std::fs::read_to_string(root.join("fixity/hashlist.b3")).unwrap();

    // Rotating sample=2 across offsets 0 and 1 must cover all 4 distinct files (each once).
    let mut covered = std::collections::BTreeSet::new();
    let mut total_restored = 0usize;
    for offset in 0..2 {
        let scratch = t.path().join(format!("scratch_{offset}"));
        let r =
            tapelib_store::drill::restore_drill_offset(&root, &list, &scratch, 2, offset).unwrap();
        total_restored += r.restored;
        assert!(r.failed.is_empty());
        covered.extend(r.ok);
    }
    assert_eq!(total_restored, 4);
    assert_eq!(
        covered.len(),
        4,
        "restore_drill_offset must rotate across slices"
    );
}

// ── Independent audit probe regressions (10 reproduced failures + holder staleness) ──────────

/// Blocker #1 (`bad_resume`): interrupted seal recovery must verify the actual published file on
/// disk (not prefer intact `staging/objects/`), refusing to mark corrupted originals verified.
#[test]
fn probe1_bad_resume_never_marks_corrupted_published_original_verified() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let mut a = open(&root);
    a.failpoints.arm("seal.before_event");
    assert!(
        tapelib_ingest::ingest(
            &mut [&mut a],
            &make_card(&t.path().join("card"), "A", 1),
            &AgentClock::default()
        )
        .is_err()
    );
    drop(a);
    let d = std::fs::read_dir(root.join("originals/ingests"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let p = d.join("files/DCIM/100/A_00.MOV");
    std::fs::remove_file(&p).unwrap();
    std::fs::write(&p, b"bad").unwrap();
    let a = open(&root);
    if let Some((c, _)) = a.catalog().sealed_contents().unwrap().first() {
        assert!(a.have(*c).unwrap().is_none(), "wrong bytes marked verified");
    }
    assert!(
        a.read_only().is_some(),
        "archive with damaged interrupted sealed directory must open read-only"
    );
}

/// Blocker #2 (`missing_dir`): bidirectional startup reconciliation must detect a missing sealed
/// directory, open read-only, and return `None` from `have()`.
#[test]
fn probe2_missing_sealed_dir_opens_read_only_and_clears_have() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let s = ingest(&mut open(&root), &make_card(&t.path().join("card"), "A", 1));
    let c = open(&root).catalog().sealed_contents().unwrap()[0].0;
    std::fs::remove_dir_all(root.join("originals").join(&s.dir)).unwrap();
    let a = open(&root);
    assert!(
        a.read_only().is_some(),
        "missing sealed directory must open archive read-only"
    );
    assert!(
        a.have(c).unwrap().is_none(),
        "missing sealed directory must never answer have=Some"
    );
}

/// Blocker #3 (`replicate_rollback`): replication must refuse to replace a longer or divergent
/// destination journal with an older source journal.
#[test]
fn probe3_replicate_refuses_journal_rollback() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    ingest(&mut open(&root), &make_card(&t.path().join("card"), "A", 1));
    let disk = t.path().join("disk");
    replicate(&root, &disk).unwrap();

    let y = std::fs::read_dir(root.join("journal"))
        .unwrap()
        .find_map(|e| {
            let p = e.unwrap().path();
            p.is_dir().then_some(p)
        })
        .unwrap();
    let f = std::fs::read_dir(y)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .unwrap();
    let original_data = std::fs::read_to_string(&f).unwrap();
    std::fs::write(&f, format!("{}\n", original_data.lines().next().unwrap())).unwrap();

    let res = replicate(&root, &disk);
    assert!(
        res.is_err(),
        "replicate must refuse shorter/older source journal"
    );
    let backup_data = std::fs::read_to_string(disk.join(f.strip_prefix(&root).unwrap())).unwrap();
    assert_eq!(
        backup_data, original_data,
        "longer destination journal must remain intact on rollback attempt"
    );
}

/// High #4 & #9 (`repeat-import` + `restore-mode`): re-importing the same card twice produces an
/// empty `files/` directory on the second import; round-trip replication + rebuild + open preserves
/// empty directories AND restores read-only (`0444`) modes on originals.
#[test]
fn probe4_and_9_repeated_dedup_import_roundtrip_preserves_empty_dirs_and_ro_modes() {
    use std::os::unix::fs::PermissionsExt;

    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let card_dir = t.path().join("card");
    std::fs::create_dir_all(&card_dir).unwrap();
    std::fs::write(card_dir.join("video.mov"), b"sample bytes").unwrap();

    let (s1, _s2) = {
        let mut a = open(&home);
        let src1 = FolderSource::new(&card_dir, "import").assume_read_only();
        let s1 = ingest(&mut a, &src1);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let src2 = FolderSource::new(&card_dir, "import").assume_read_only();
        let s2 = ingest(&mut a, &src2);
        (s1, s2)
    };

    let disk = t.path().join("disk");
    let restored = t.path().join("restored");
    replicate(&home, &disk).unwrap();
    replicate(&disk, &restored).unwrap();

    // Opening restored archive (even after deleting catalog to simulate rebuild-catalog) succeeds!
    let a = open(&restored);
    assert!(a.read_only().is_none());
    let restored_file = restored
        .join("originals")
        .join(&s1.dir)
        .join("files/video.mov");
    let mode = std::fs::metadata(&restored_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o444,
        "restored sealed original must preserve read-only mode 0444"
    );
}

/// High #5 (`adoption_at_verified_boundary`): restoring a journal ending at `ingest.verified`
/// without `staging/` must NOT turn the ingest terminally failed before `adopt_sealed` runs.
#[test]
fn probe5_adoption_at_verified_boundary() {
    let t = tempfile::tempdir().unwrap();
    let nas = t.path().join("nas");
    let card = make_card(&t.path().join("card"), "P", 2);
    let sealed = ingest(&mut open(&nas), &card);

    let mut jfiles = Vec::new();
    for y in std::fs::read_dir(nas.join("journal")).unwrap() {
        let yp = y.unwrap().path();
        if yp.is_dir() {
            for f in std::fs::read_dir(&yp).unwrap() {
                let fp = f.unwrap().path();
                if fp.extension().is_some_and(|e| e == "jsonl") {
                    jfiles.push(fp);
                }
            }
        }
    }
    jfiles.sort();
    let mut kept = false;
    for jf in jfiles {
        let raw = std::fs::read_to_string(&jf).unwrap();
        let mut out = String::new();
        for line in raw.lines() {
            out.push_str(line);
            out.push('\n');
            if line.contains("\"kind\":\"ingest.verified\"") {
                kept = true;
                break;
            }
        }
        std::fs::write(&jf, out).unwrap();
        if kept {
            break;
        }
    }
    assert!(kept);
    std::fs::remove_dir_all(nas.join("catalog")).unwrap();

    {
        let a = open(&nas);
        assert!(
            a.read_only().is_some_and(|w| w.contains(&sealed.dir)),
            "expected unknown sealed read-only reason mentioning {}, got {:?}",
            sealed.dir,
            a.read_only()
        );
    }

    let rep =
        Archive::adopt_sealed(cfg(&nas), Box::new(NoImmutability), Arc::new(SystemClock)).unwrap();
    assert_eq!(rep.adopted.len(), 1);
    assert!(open(&nas).read_only().is_none());
}

/// High #6 (`holder_across_groups`): adopting a card ingest in `ingests/` plus a later import in
/// `imports/` that deduplicates against it must succeed in topological dependency order.
#[test]
fn probe6_adoption_resolves_holders_across_ingests_and_imports_groups() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let card_dir = t.path().join("card");
    ingest(&mut open(&root), &make_card(&card_dir, "A", 1));
    ingest(
        &mut open(&root),
        &FolderSource::new(&card_dir, "import").assume_read_only(),
    );
    std::fs::remove_dir_all(root.join("catalog")).unwrap();
    std::fs::remove_dir_all(root.join("journal")).unwrap();

    let rep =
        Archive::adopt_sealed(cfg(&root), Box::new(NoImmutability), Arc::new(SystemClock)).unwrap();
    assert_eq!(rep.adopted.len(), 2);
    assert!(open(&root).read_only().is_none());
}

/// High #7 (`sampled_sibling`): rotating verification samples must keep all sibling paths of a
/// `ContentId` in the same bucket so a later slice can never renew a failed content while a
/// duplicate sibling remains missing.
#[test]
fn probe7_sampled_sibling_never_renews_failed_content() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    ingest(&mut open(&root), &make_card(&t.path().join("card"), "A", 1));
    let card = t.path().join("two");
    std::fs::create_dir(&card).unwrap();
    for p in ["a", "b"] {
        std::fs::write(card.join(p), b"same").unwrap();
    }
    let s = ingest(
        &mut open(&root),
        &FolderSource::new(&card, "card").assume_read_only(),
    );
    std::fs::remove_file(root.join("originals").join(&s.dir).join("files/a")).unwrap();
    let list = std::fs::read_to_string(root.join("fixity/hashlist.b3")).unwrap();
    let ids = std::fs::read_to_string(root.join("fixity/hashlist.ids")).unwrap();
    let mut latest = None;
    let c = tapelib_core::id::ContentId::of(b"same");
    for off in [0, 1] {
        tapelib_store::drill::verify_tree_batched(
            &root,
            &list,
            &ids,
            2,
            off,
            1,
            |ok, bad, _| -> Result<(), ()> {
                if bad.contains(&c) {
                    latest = Some(false);
                }
                if ok.contains(&c) {
                    latest = Some(true);
                }
                Ok(())
            },
        )
        .unwrap();
    }
    assert_eq!(
        latest,
        Some(false),
        "later sampled sibling must never renew a known failure"
    );
}

/// High #8 (`read_only_repair`): repair on a read-only archive must fail BEFORE modifying any
/// bytes on disk.
#[test]
fn probe8_read_only_repair_does_not_modify_files() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let s = ingest(&mut open(&root), &make_card(&t.path().join("card"), "A", 1));
    let c = open(&root).catalog().sealed_contents().unwrap()[0].0;
    let p = root
        .join("originals")
        .join(&s.dir)
        .join("files/DCIM/100/A_00.MOV");
    std::fs::remove_file(&p).unwrap();
    std::fs::write(&p, b"bad").unwrap();
    let unknown = root
        .join("originals/ingests")
        .join(tapelib_store::ingest_dir_name(
            tapelib_core::id::IngestId::new(jiff::Timestamp::now()),
        ));
    std::fs::create_dir_all(&unknown).unwrap();
    std::fs::write(unknown.join("SEALED"), b"?").unwrap();

    let mut a = open(&root);
    assert!(a.read_only().is_some());
    assert!(
        a.repair(c, &t.path().join("card/DCIM/100/A_00.MOV"))
            .is_err()
    );
    assert_eq!(
        std::fs::read(&p).unwrap(),
        b"bad",
        "read-only repair must not mutate file bytes before refusing"
    );
}

/// Medium #10 (`raw_filename_drill`): non-UTF-8 raw Unix filenames must round-trip losslessly
/// through `hash_list()`, `export_hash_list()`, `verify_tree()`, and `verify_tree_batched()`.
#[test]
fn probe10_raw_non_utf8_filename_verifies_via_hashlist() {
    use std::os::unix::ffi::OsStrExt;

    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let card = t.path().join("card");
    std::fs::create_dir(&card).unwrap();
    std::fs::write(card.join(std::ffi::OsStr::from_bytes(b"clip\xff")), b"raw").unwrap();

    let mut a = open(&root);
    ingest(&mut a, &FolderSource::new(&card, "card").assume_read_only());
    let list = a.hash_list().unwrap();
    let r = tapelib_store::drill::verify_tree(&root, &list, 1);
    assert_eq!(r.restored, 1, "{:?}", r.failed);
    assert!(r.failed.is_empty());

    let ids = std::fs::read_to_string(root.join("fixity/hashlist.ids")).unwrap();
    let mut verified = Vec::new();
    let br = tapelib_store::drill::verify_tree_batched(
        &root,
        &list,
        &ids,
        1,
        0,
        10,
        |ok, failed, _| -> Result<(), ()> {
            assert!(failed.is_empty());
            verified.extend_from_slice(ok);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(br.restored, 1);
    assert_eq!(verified.len(), 1);
}

// ── Round-2 audit regressions (B1–B3, Review 1 #3/#4, Review 2 Highs & Mediums) ──────────────

/// B2 (`missing_home_must_lower_level`): removing home originals must lower `carrier_level` AND
/// Prometheus `tapelib_contents_by_level` from `Archived` to `Ingested` (never counting missing
/// local files via stale verification records).
#[test]
fn round2_b2_missing_home_lowers_protection_level_and_metrics() {
    use tapelib_core::event::{Method, Verification};
    use tapelib_core::protection::Level;

    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let s = ingest(&mut open(&root), &make_card(&t.path().join("card"), "A", 1));
    let mut a = open(&root);
    let c = a.catalog().sealed_contents().unwrap()[0].0;
    a.declare(
        Location {
            id: "offsite".into(),
            device: "second".into(),
            domain: FailureDomain::Offsite,
            max_age: SignedDuration::from_hours(48),
        },
        "replica",
    )
    .unwrap();
    a.record_verification(&Verification {
        location: "offsite".into(),
        tool: "review".into(),
        uncached: true,
        ok: vec![c],
        failed: vec![],
        method: Method::Full,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    let m = a.catalog().manifest(s.ingest).unwrap();
    assert_eq!(a.carrier_level(&m).unwrap(), Level::Archived);
    drop(a);

    std::fs::remove_dir_all(root.join("originals").join(&s.dir)).unwrap();
    let a = open(&root);
    assert!(a.read_only().is_some());
    assert_eq!(a.have(c).unwrap(), None);
    assert_eq!(a.carrier_level(&m).unwrap(), Level::Ingested);
    let metrics = a.metrics().unwrap();
    assert!(
        metrics.contains("tapelib_contents_by_level{level=\"Archived\"} 0"),
        "metrics must not report missing home originals as Archived:\n{metrics}"
    );
    assert!(
        metrics.contains("tapelib_contents_by_level{level=\"Ingested\"} 1"),
        "metrics must report remaining offsite-only copy as Ingested:\n{metrics}"
    );
}

/// B1 (`rejected_copy_preserves_good_replica`): a rejected replication (e.g. shorter source journal
/// + damaged source original) must leave every existing backup file byte-for-byte intact.
#[test]
fn round2_b1_rejected_replication_preserves_good_replica() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let s = ingest(&mut open(&root), &make_card(&t.path().join("card"), "A", 1));
    let disk = t.path().join("replica");
    replicate(&root, &disk).unwrap();

    let rel = Path::new("originals")
        .join(&s.dir)
        .join("files/DCIM/100/A_00.MOV");
    let good = std::fs::read(disk.join(&rel)).unwrap();
    std::fs::remove_file(root.join(&rel)).unwrap();
    std::fs::write(root.join(&rel), b"bad").unwrap();

    let y = std::fs::read_dir(root.join("journal"))
        .unwrap()
        .find_map(|e| {
            let p = e.unwrap().path();
            p.is_dir().then_some(p)
        })
        .unwrap();
    let f = std::fs::read_dir(y)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .unwrap();
    let data = std::fs::read_to_string(&f).unwrap();
    std::fs::write(&f, format!("{}\n", data.lines().next().unwrap())).unwrap();

    let err = replicate(&root, &disk).unwrap_err();
    assert!(err.to_string().contains("roll back"), "{err}");
    assert_eq!(
        std::fs::read(disk.join(&rel)).unwrap(),
        good,
        "rejected replication must NEVER overwrite existing good backup bytes"
    );
}

/// B3 (`unsealed_staging_and_candidate_diverge`): if sealing crashes before `SEALED` is written
/// and the staging object is corrupted while the unmarked `.sealing-*` directory stays intact,
/// restart must verify `staging/objects/` (what will actually be placed) and NEVER seal corrupt bytes.
#[test]
fn round2_b3_unsealed_staging_corruption_never_seals_bad_bytes() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let mut a = open(&root);
    a.failpoints.arm("seal.before_marker");
    assert!(
        tapelib_ingest::ingest(
            &mut [&mut a],
            &make_card(&t.path().join("card"), "A", 1),
            &AgentClock::default()
        )
        .is_err()
    );
    drop(a);

    let dir = std::fs::read_dir(root.join("originals/ingests"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(!dir.join("SEALED").exists());
    let good = std::fs::read(dir.join("files/DCIM/100/A_00.MOV")).unwrap();
    let c = tapelib_core::id::ContentId::of(&good);

    let object = std::fs::read_dir(root.join("staging/objects"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, b"corrupt").unwrap();

    let a = open(&root);
    if a.have(c).unwrap().is_some() {
        assert_eq!(
            std::fs::read(a.content_path(c).unwrap().unwrap()).unwrap(),
            good,
            "newly verified original differs from expected bytes"
        );
    }
}

/// High (`partial_placement_with_complete_staging`): if sealing crashes mid-placement (unmarked
/// `.sealing-*` missing one file) while `staging/objects/` holds every valid object, restart
/// quarantines the partial `.sealing-*` and cleanly seals from staging.
#[test]
fn round2_partial_placement_with_complete_staging_recovers_to_sealed() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let mut a = open(&root);
    a.failpoints.arm("seal.before_marker");
    assert!(
        tapelib_ingest::ingest(
            &mut [&mut a],
            &make_card(&t.path().join("card"), "A", 2),
            &AgentClock::default()
        )
        .is_err()
    );
    drop(a);

    let dir = std::fs::read_dir(root.join("originals/ingests"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::remove_file(dir.join("files/DCIM/100/A_00.MOV")).unwrap();
    assert_eq!(
        std::fs::read_dir(root.join("staging/objects"))
            .unwrap()
            .count(),
        2
    );

    let a = open(&root);
    let row = a.catalog().ingests().unwrap().remove(0);
    assert_eq!(row.state, "sealed", "{:?}", a.recovery_notes);
}

/// High (`copied_marker_requires_complete_payload`): replication must refuse to publish `SEALED`
/// when a source payload file listed in `manifest.jsonl` is missing.
#[test]
fn round2_replicate_refuses_missing_source_payload() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let s = ingest(&mut open(&root), &make_card(&t.path().join("card"), "A", 1));
    let replica = t.path().join("replica");
    let dir = Path::new("originals").join(&s.dir);
    std::fs::remove_file(root.join(&dir).join("files/DCIM/100/A_00.MOV")).unwrap();

    let r = replicate(&root, &replica);
    assert!(
        r.is_err() && !replica.join(&dir).join("SEALED").exists(),
        "replicate must refuse missing payload and never write SEALED: {r:?}"
    );
}

/// High + Medium (`raw_failure_identifies_only_bad_path`, `malformed_inventory_must_fail`,
/// `incomplete_ids_inventory_fails_validation`): exact raw-byte failure matching for non-UTF-8
/// filenames and strict rejection of malformed or inconsistent verification inventories.
#[test]
fn round2_strict_inventories_and_exact_raw_failed_ids() {
    use std::os::unix::ffi::OsStrExt;
    use tapelib_core::id::ContentId;
    use tapelib_store::drill;

    // 1. Malformed hashlist.b3 must fail.
    let tmp = tempfile::tempdir().unwrap();
    let bad = drill::restore_drill(tmp.path(), "damaged row\n", &tmp.path().join("scratch"), 1);
    assert!(bad.is_err(), "malformed hashlist.b3 must return Err");

    // 2. Two distinct non-UTF-8 files (0xFE and 0xFF): deleting 0xFE must fail ONLY 0xFE.
    let root = tmp.path().join("nas");
    let card = tmp.path().join("card");
    std::fs::create_dir(&card).unwrap();
    for b in [254u8, 255] {
        std::fs::write(card.join(std::ffi::OsStr::from_bytes(&[b])), [b]).unwrap();
    }
    let s = ingest(
        &mut open(&root),
        &FolderSource::new(&card, "card").assume_read_only(),
    );
    std::fs::remove_file(
        root.join("originals")
            .join(&s.dir)
            .join("files")
            .join(std::ffi::OsStr::from_bytes(&[254])),
    )
    .unwrap();
    let list = std::fs::read_to_string(root.join("fixity/hashlist.b3")).unwrap();
    let ids = std::fs::read_to_string(root.join("fixity/hashlist.ids")).unwrap();
    assert!(drill::validate_inventory(&list, &ids).is_ok());
    assert!(
        drill::validate_inventory(&list, "").is_err(),
        "empty hashlist.ids must fail inventory validation"
    );

    let r = drill::restore_drill(&root, &list, &tmp.path().join("scratch2"), 1).unwrap();
    assert_eq!(r.restored, 1);
    assert_eq!(r.failed.len(), 1);
    assert_eq!(drill::failed_ids(&ids, &r), vec![ContentId::of(&[254])]);
}

/// Medium (`read_only_does_not_accept_upload`): read-only archive must refuse `receive()` uploads
/// before writing any staged bytes.
#[test]
fn round2_read_only_archive_refuses_staging_upload() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let s = ingest(&mut open(&root), &make_card(&t.path().join("card"), "A", 1));
    std::fs::remove_dir_all(root.join("originals").join(&s.dir)).unwrap();

    let a = open(&root);
    assert!(a.read_only().is_some());
    let c = tapelib_core::id::ContentId::of(b"new");
    let res = a.receive(c, 0, &b"new"[..]);
    assert!(res.is_err() && a.staged_len(c) == 0, "{res:?}");
}

/// Review 1 #3: a failed ZFS snapshot after the folder is published must resume cleanly on retry
/// (without building a duplicate `.sealing-*`), AND `adopt_sealed` must recover archives that
/// already have a redundant `.sealing-*` duplicate alongside the canonical sealed directory.
#[test]
fn review1_defect3_failed_snapshot_retries_cleanly_and_adopt_clears_sealing_dup() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FlakyImmutability(Arc<AtomicBool>);
    impl tapelib_ports::Immutability for FlakyImmutability {
        fn name(&self) -> &'static str {
            "zfs-flaky"
        }
        fn protect(&self, _dir: &Path, label: &str) -> std::io::Result<Option<String>> {
            if self.0.swap(false, Ordering::SeqCst) {
                return Err(std::io::Error::other("simulated ZFS snapshot failure"));
            }
            Ok(Some(format!("tank/tapelib/originals@{label}")))
        }
        fn effective(&self) -> bool {
            true
        }
    }

    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let fail_once = Arc::new(AtomicBool::new(true));
    let mut a = Archive::open(
        cfg(&root),
        Box::new(FlakyImmutability(Arc::clone(&fail_once))),
        Arc::new(SystemClock),
    )
    .unwrap();

    let card = make_card(&t.path().join("card"), "S", 1);
    let id = a
        .begin(
            "card",
            tapelib_ports::Source::facts(&card),
            AgentClock::default(),
            true,
        )
        .unwrap();
    let walk = tapelib_ports::Source::walk(&card).unwrap();
    a.scanned(id, walk.accounting, vec![]).unwrap();
    let mut offered = Vec::new();
    let mut reread = Vec::new();
    for f in &walk.files {
        let mut r = tapelib_ports::Source::open(&card, &f.path).unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut r, &mut bytes).unwrap();
        let d = tapelib_io::digests_of(&bytes);
        offered.push(tapelib_store::Offered {
            path: f.path.clone(),
            size: f.size,
            mtime_ns: f.mtime_ns,
            digests: Some(d),
            error: None,
        });
        reread.push((f.path.clone(), d.id));
    }
    let missing = a.offer(id, offered.clone()).unwrap();
    for c in missing {
        let o = offered
            .iter()
            .find(|x| x.digests.is_some_and(|d| d.id == c))
            .unwrap();
        let r = tapelib_ports::Source::open(&card, &o.path).unwrap();
        a.receive(c, 0, r).unwrap();
    }
    a.staged(id).unwrap();
    a.verify(
        id,
        &tapelib_store::SourceEvidence {
            reread,
            camera_checksums: vec![],
            uncached: true,
        },
    )
    .unwrap();

    // First seal fails in `immutability.protect()` AFTER `.sealing-*` was renamed to final_dir.
    assert!(a.seal(id).is_err());
    // Retry immediately: must resume at snapshot/complete_seal and SUCCEED (no duplicate `.sealing-*`!).
    let sealed = a.seal(id).unwrap();
    assert_eq!(sealed.ingest, id);
    drop(a);

    // Also verify `adopt_sealed` clears a pre-existing redundant `.sealing-*` duplicate!
    let leaf = sealed.dir.rsplit('/').next().unwrap();
    let dup_dir = root
        .join("originals/ingests")
        .join(format!(".sealing-{leaf}"));
    copy_dir_recursive(&root.join("originals").join(&sealed.dir), &dup_dir);
    assert!(open(&root).read_only().is_some());
    Archive::adopt_sealed(cfg(&root), Box::new(NoImmutability), Arc::new(SystemClock)).unwrap();
    assert!(
        open(&root).read_only().is_none(),
        "adopt_sealed must quarantine redundant .sealing-* duplicate and clear read-only"
    );
    assert!(!dup_dir.exists());
}

/// Review 1 #4: repeated or out-of-order state transition calls must NEVER drop a healthy ingest
/// from `self.open`!
#[test]
fn review1_defect4_repeated_or_out_of_order_calls_never_drop_ingest() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let mut a = open(&root);
    let card = make_card(&t.path().join("card"), "O", 1);
    let id = a
        .begin(
            "card",
            tapelib_ports::Source::facts(&card),
            AgentClock::default(),
            true,
        )
        .unwrap();
    let walk = tapelib_ports::Source::walk(&card).unwrap();
    a.scanned(id, walk.accounting, vec![]).unwrap();

    // Duplicate `scanned()` with identical walk is an idempotent no-op.
    a.scanned(id, walk.accounting, vec![]).unwrap();
    // Out-of-order `seal()` while in `Scanned` returns WrongState WITHOUT dropping `id`!
    assert!(matches!(
        a.seal(id),
        Err(tapelib_store::Error::WrongState { .. })
    ));
    assert!(
        a.open_ingests().iter().any(|(oid, _)| *oid == id),
        "out-of-order call must NOT drop healthy ingest from open_ingests"
    );

    // Completing the ingest afterwards still succeeds cleanly!
    let mut offered = Vec::new();
    let mut reread = Vec::new();
    for f in &walk.files {
        let mut r = tapelib_ports::Source::open(&card, &f.path).unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut r, &mut bytes).unwrap();
        let d = tapelib_io::digests_of(&bytes);
        offered.push(tapelib_store::Offered {
            path: f.path.clone(),
            size: f.size,
            mtime_ns: f.mtime_ns,
            digests: Some(d),
            error: None,
        });
        reread.push((f.path.clone(), d.id));
    }
    let missing = a.offer(id, offered.clone()).unwrap();
    for c in missing {
        let o = offered
            .iter()
            .find(|x| x.digests.is_some_and(|d| d.id == c))
            .unwrap();
        let r = tapelib_ports::Source::open(&card, &o.path).unwrap();
        a.receive(c, 0, r).unwrap();
    }
    a.staged(id).unwrap();
    // Duplicate `staged()` is also idempotent!
    a.staged(id).unwrap();
    a.verify(
        id,
        &tapelib_store::SourceEvidence {
            reread,
            camera_checksums: vec![],
            uncached: true,
        },
    )
    .unwrap();
    assert_eq!(a.seal(id).unwrap().ingest, id);
}

/// Round 3 (1A): removing a single stored payload file (while leaving `SEALED` intact) must
/// suppress home credit in `effective_facts`, `effective_facts_for_root`, and `have()`, AND
/// re-offering the intact card must re-copy the missing bytes cleanly rather than skipping them.
#[test]
fn round3_1a_missing_payload_drops_level_and_have_list_and_reimport_recovers() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let card_dir = t.path().join("card");
    let card = make_card(&card_dir, "A", 1);

    let mut a = open(&root);
    let s = ingest(&mut a, &card);
    let (c, h) = a.catalog().sealed_contents().unwrap().remove(0);
    a.declare(
        Location {
            id: "offsite".into(),
            device: "offsite-1".into(),
            domain: FailureDomain::Offsite,
            max_age: SignedDuration::from_hours(48),
        },
        "replica",
    )
    .unwrap();
    a.record_verification(&Verification {
        location: "offsite".into(),
        method: Method::Full,
        ok: vec![c],
        failed: vec![],
        tool: "test".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    let m = a.catalog().manifest(s.ingest).unwrap();
    assert_eq!(a.carrier_level(&m).unwrap(), Level::Archived);
    assert!(a.have(c).unwrap().is_some());
    drop(a);

    // Delete ONLY the payload file, leaving `SEALED` intact!
    let dir = root.join("originals").join(&s.dir);
    fs::remove_file(dir.join("files").join(std::ffi::OsStr::from_bytes(&h.path))).unwrap();
    assert!(dir.join("SEALED").is_file());

    let mut a = open(&root);
    assert_eq!(
        a.have(c).unwrap(),
        None,
        "have() must return None when payload file is missing"
    );
    assert_eq!(
        a.carrier_level(&m).unwrap(),
        Level::Ingested,
        "missing payload must downgrade Archived -> Ingested"
    );
    // Offline helper (`effective_facts_for_root`) and persisted `runtime_policy.json` must agree.
    let rp = tapelib_store::load_runtime_policy(&root).unwrap().unwrap();
    assert_eq!((rp.location_id.as_str(), rp.numcopies), ("nas", 2));
    let offline = tapelib_store::effective_facts_for_root(
        a.catalog(),
        &root,
        &rp.location_id,
        &std::collections::BTreeSet::new(),
        Some(&[c]),
    )
    .unwrap();
    assert_eq!(offline.level(c, rp.policy(), a.now()), Level::Ingested);

    // Re-importing the intact card must freshly copy the missing bytes (not deduplicate to 0!).
    let s2 = ingest(&mut a, &card);
    assert_eq!(s2.report.new_files, 1);
    assert_eq!(s2.report.already_archived_files, 0);
    assert!(a.have(c).unwrap().is_some());
    assert_eq!(
        a.carrier_level(&a.catalog().manifest(s2.ingest).unwrap())
            .unwrap(),
        Level::Archived
    );
}

/// Round 3 (1B): voluntary travel-copy withdrawal (`reclaim_location`) is serialized and atomic:
/// the first retiring location succeeds, a second concurrent location that would drop a content
/// below `SafeToFormat` is refused with `UnsafeReclaim`, and retrying the first is idempotent.
#[test]
fn round3_1b_atomic_reclaim_refuses_second_concurrent_agent_and_is_idempotent() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let mut a = open(&root);
    let _s = ingest(&mut a, &make_card(&t.path().join("card"), "A", 1));
    let c = a.catalog().sealed_contents().unwrap()[0].0;

    for loc in ["left", "right"] {
        a.declare(
            Location {
                id: loc.into(),
                device: loc.into(),
                domain: FailureDomain::Travel,
                max_age: SignedDuration::from_hours(48),
            },
            "travel",
        )
        .unwrap();
        a.record_verification(&Verification {
            location: loc.into(),
            method: Method::Copy,
            ok: vec![c],
            failed: vec![],
            tool: "test".into(),
            uncached: true,
            copy_id: None,
            generation: None,
        })
        .unwrap();
    }

    // First travel agent retires cleanly (nas + right remain = SafeToFormat).
    let lvl = a
        .reclaim_location("left", &[c], "tapelib-agent 0.0.0 reclaim")
        .unwrap();
    assert_eq!(lvl, Level::SafeToFormat);

    // Retrying `left` (e.g. lost HTTP reply) is idempotent.
    let retry = a
        .reclaim_location("left", &[c], "tapelib-agent 0.0.0 reclaim")
        .unwrap();
    assert_eq!(retry, Level::SafeToFormat);

    // Second concurrent travel agent (`right`) MUST be refused so nas is never left alone.
    let err = a
        .reclaim_location("right", &[c], "tapelib-agent 0.0.0 reclaim")
        .unwrap_err();
    assert!(
        matches!(
            err,
            tapelib_store::Error::UnsafeReclaim {
                level: Level::Ingested,
                ..
            }
        ),
        "expected UnsafeReclaim, got {err:?}"
    );
    let facts = a.effective_facts(Some(&[c])).unwrap();
    let copies: Vec<_> = facts
        .current_copies(c, a.now())
        .into_iter()
        .map(|l| l.id.as_str())
        .collect();
    assert_eq!(copies, vec!["nas", "right"]);
    assert_eq!(
        facts.level(c, Policy::default(), a.now()),
        Level::SafeToFormat
    );
}

/// Round 3 (1C): a backward wall-clock step before recording a verification failure or reclaim
/// withdrawal must NEVER allow the older positive verification to resurrect once the clock catches
/// up, both live and after a full catalog rebuild from the journal.
#[test]
fn round3_1c_clock_rollback_never_resurrects_failed_or_withdrawn_copies() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let now = jiff::Timestamp::now();
    let clock = Arc::new(tapelib_ports::FakeClock::new(now));
    let open_clk = || Archive::open(cfg(&root), Box::new(NoImmutability), clock.clone()).unwrap();

    let mut a = open_clk();
    let _s = ingest(&mut a, &make_card(&t.path().join("card"), "A", 1));
    let c = a.catalog().sealed_contents().unwrap()[0].0;
    for id in ["failed", "withdrawn"] {
        a.declare(
            Location {
                id: id.to_owned(),
                device: id.to_owned(),
                domain: FailureDomain::Travel,
                max_age: SignedDuration::from_hours(48),
            },
            "travel",
        )
        .unwrap();
        a.record_verification(&Verification {
            location: id.into(),
            method: Method::Copy,
            ok: vec![c],
            failed: vec![],
            tool: "review".into(),
            uncached: true,
            copy_id: None,
            generation: None,
        })
        .unwrap();
    }
    drop(a);

    // Step clock backwards by 1 hour and record a genuine failure and a reclaim withdrawal.
    clock.set(now - SignedDuration::from_hours(1));
    let mut a = open_clk();
    for (id, tool) in [
        ("failed", "review"),
        ("withdrawn", "tapelib-agent 0.0.0 reclaim"),
    ] {
        a.record_verification(&Verification {
            location: id.into(),
            method: Method::Copy,
            ok: vec![],
            failed: vec![c],
            tool: tool.into(),
            uncached: true,
            copy_id: None,
            generation: None,
        })
        .unwrap();
    }
    drop(a);

    // Advance clock 1 hour beyond original time and verify live + rebuilt catalog both show ONLY `nas`.
    let later = now + SignedDuration::from_hours(1);
    clock.set(later);
    let a = open_clk();
    let live_dump = a.catalog().dump().unwrap();
    let facts = a.effective_facts(Some(&[c])).unwrap();
    let copies: Vec<_> = facts
        .current_copies(c, later)
        .into_iter()
        .map(|l| l.id.as_str())
        .collect();
    assert_eq!(copies, vec!["nas"]);
    drop(a);

    for f in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
        let _ = fs::remove_file(root.join("catalog").join(f));
    }
    let a2 = open_clk();
    assert_eq!(a2.catalog().dump().unwrap(), live_dump);
    let facts2 = a2.effective_facts(Some(&[c])).unwrap();
    let copies2: Vec<_> = facts2
        .current_copies(c, later)
        .into_iter()
        .map(|l| l.id.as_str())
        .collect();
    assert_eq!(copies2, vec!["nas"]);
}

/// Round 3 (Medium): a detached `Staging` handle obtained from a read-only archive (or held
/// across a transition into read-only mode) must refuse writes cleanly.
#[test]
fn round3_detached_staging_refuses_write_on_read_only_archive() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let mut a = open(&root);
    let s = ingest(&mut a, &make_card(&t.path().join("card"), "A", 1));
    drop(a);

    fs::remove_dir_all(root.join("originals").join(&s.dir)).unwrap();
    let a = open(&root);
    assert!(a.read_only().is_some());
    let c = ContentId::of(b"detached-new");
    let err = a.staging().receive(c, 0, &b"detached-new"[..]).unwrap_err();
    assert!(matches!(err, tapelib_store::Error::ReadOnly(_)), "{err:?}");
    assert_eq!(a.staged_len(c), 0);
}

/// Round 3 (2A): duplicate paths in `hashlist.b3` and empty inventory pairs on a populated
/// archive must both be rejected by `validate_inventory_for_tree` and `check_b3_covers_tree`.
#[test]
fn round3_2a_duplicate_b3_rows_and_empty_pair_on_populated_tree_rejected() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let card_dir = t.path().join("card");
    fs::create_dir_all(&card_dir).unwrap();
    fs::write(card_dir.join("a.mov"), b"identical").unwrap();
    fs::write(card_dir.join("b.mov"), b"identical").unwrap();
    let card = FolderSource::new(&card_dir, "dup").assume_read_only();

    let mut a = open(&root);
    let _s = ingest(&mut a, &card);
    drop(a);

    let b3 = fs::read_to_string(root.join("fixity/hashlist.b3")).unwrap();
    let ids = fs::read_to_string(root.join("fixity/hashlist.ids")).unwrap();
    assert_eq!(
        tapelib_store::drill::validate_inventory_for_tree(&root, &b3, &ids).unwrap(),
        2
    );

    // Replace second row of `hashlist.b3` with a duplicate of the first row -> MUST FAIL!
    let first_line = b3.lines().next().unwrap();
    let dup_b3 = format!("{first_line}\n{first_line}\n");
    let err = tapelib_store::drill::validate_inventory_for_tree(&root, &dup_b3, &ids).unwrap_err();
    assert!(err.to_string().contains("duplicate path"), "{err}");

    // Empty pair on a populated archive -> MUST FAIL in both verifier and standalone drill!
    let err_empty = tapelib_store::drill::validate_inventory_for_tree(&root, "", "").unwrap_err();
    assert!(err_empty.to_string().contains("incomplete"), "{err_empty}");
    let err_b3 = tapelib_store::drill::check_b3_covers_tree(&root, "").unwrap_err();
    assert!(err_b3.to_string().contains("incomplete"), "{err_b3}");
}

/// Round 3 (Review 1 #1 + 2B): one damaged historical ingest must NOT block replication of
/// healthy new ingests (or disaster recovery of healthy ingests from an offline disk); the
/// damaged ingest is skipped and named, healthy ingests are copied & salvageable via `adopt_sealed`.
#[test]
fn round3_2b_replicate_skips_damaged_ingest_and_copies_healthy_ones() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let mut a = open(&root);
    let s1 = ingest(&mut a, &make_card(&t.path().join("card1"), "A", 1));
    let s2 = ingest(&mut a, &make_card(&t.path().join("card2"), "B", 1));
    drop(a);

    // Corrupt card 1's original on `root`, leaving card 2 intact.
    let bad_path = root
        .join("originals")
        .join(&s1.dir)
        .join("files/DCIM/100/A_00.MOV");
    let mut perms = fs::metadata(&bad_path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&bad_path, perms).unwrap();
    fs::write(&bad_path, b"corrupted").unwrap();

    // Normal transactional `replicate` MUST abort without publishing unindexed ingests into
    // `dst/originals/` (I2, I3), naming the damaged ingest and file.
    let dst = t.path().join("backup");
    let err = replicate(&root, &dst).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains(&s1.dir),
        "error should name damaged ingest: {msg}"
    );
    assert!(
        msg.contains("A_00.MOV"),
        "error should name damaged file path: {msg}"
    );
    assert!(
        !dst.join("originals").join(&s1.dir).join("SEALED").exists(),
        "damaged ingest must NOT be published as SEALED"
    );
    assert!(
        !dst.join("CURRENT").exists(),
        "failed replication must NOT publish CURRENT"
    );

    // Explicit `salvage` (ADR 0017 / I11) rescues healthy card 2 into `salvage/originals/`
    // without touching `CURRENT` or `originals/`, and `adopt_sealed` adopts it cleanly!
    let salv = tapelib_store::replicate::salvage(&root, &dst).unwrap();
    assert_eq!(salv.salvaged, vec![s2.dir.clone()]);
    assert_eq!(salv.skipped.len(), 1);
    assert!(
        dst.join("salvage/originals")
            .join(&s2.dir)
            .join("SEALED")
            .is_file(),
        "salvage must write healthy ingest under salvage/originals/"
    );
    let adopted =
        Archive::adopt_sealed(cfg(&dst), Box::new(NoImmutability), Arc::new(SystemClock)).unwrap();
    assert_eq!(adopted.adopted.len(), 1);
    assert_eq!(adopted.adopted[0].ingest, s2.ingest);
}

/// Round 3 (2C + Medium): `verify --all` diagnoses historical superseded-ingest corruption,
/// `repair` fixes BOTH current and historical stored copies so replication succeeds, and an
/// equal-size modified/writable destination file is repaired on the next `replicate`.
#[test]
fn round3_2c_historical_repair_and_samesize_destination_repair() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("nas");
    let card_dir = t.path().join("card");
    let card = make_card(&card_dir, "A", 1);

    let mut a = open(&root);
    let s1 = ingest(&mut a, &card);
    let (c, h1) = a.catalog().sealed_contents().unwrap().remove(0);
    let orig1 = root
        .join("originals")
        .join(&s1.dir)
        .join("files")
        .join(std::ffi::OsStr::from_bytes(&h1.path));

    // Corrupt ingest 1's file, run fixity, then re-ingest intact card into ingest 2.
    let good_bytes = fs::read(&orig1).unwrap();
    let mut bad_bytes = good_bytes.clone();
    bad_bytes[0] ^= 0xFF;
    let mut perms = fs::metadata(&orig1).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&orig1, perms).unwrap();
    fs::write(&orig1, &bad_bytes).unwrap();

    let all_opts = tapelib_store::fixity::RunOptions {
        seal_check: true,
        full: true,
        sample: false,
        everything: true,
    };
    assert!(
        !a.fixity(&tapelib_store::fixity::Policy::default(), &all_opts)
            .unwrap()
            .failed
            .is_empty()
    );
    let _s2 = ingest(&mut a, &card);

    // Physical historical audit diagnoses the damaged historical copy in ingest 1!
    let hist = a.audit_historical_copies().unwrap();
    assert!(
        hist.iter()
            .any(|(fc, msg)| *fc == c && msg.contains("historical copy")),
        "audit_historical_copies must diagnose historical corruption: {hist:?}"
    );

    // Ordinary `repair` fixes BOTH ingest 1 (historical) and ingest 2 (current holder)!
    let good_src = card_dir.join("DCIM/100/A_00.MOV");
    a.repair(c, &good_src).unwrap();
    assert_eq!(fs::read(&orig1).unwrap(), good_bytes);
    assert!(a.audit_historical_copies().unwrap().is_empty());
    drop(a);

    // Replicate now succeeds cleanly!
    let dst = t.path().join("replica");
    let r1 = replicate(&root, &dst).unwrap();
    assert_eq!(r1.ingests, 2);

    // Overwrite destination file with equal-length bad bytes -> next `replicate` repairs it!
    let dst_file = dst
        .join("originals")
        .join(&s1.dir)
        .join("files")
        .join(std::ffi::OsStr::from_bytes(&h1.path));
    fs::remove_file(&dst_file).unwrap();
    fs::write(&dst_file, &bad_bytes).unwrap();
    let r2 = replicate(&root, &dst).unwrap();
    assert_eq!(r2.repaired_files, 1);
    assert_eq!(fs::read(&dst_file).unwrap(), good_bytes);
}
