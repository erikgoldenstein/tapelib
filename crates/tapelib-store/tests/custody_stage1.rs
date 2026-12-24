//! Stage 1 custody regression tests: every bug reproduced first, then verified fixed.
#![allow(
    clippy::unwrap_used,
    clippy::many_single_char_names,
    clippy::assert_is_empty
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::SignedDuration;
use tapelib_core::event::AgentClock;
use tapelib_core::protection::{FailureDomain, Location, Policy};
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

    // Rotating --sample 3 across offsets 0, 1, 2 must cover ALL 6 distinct files!
    let mut covered = std::collections::BTreeSet::new();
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
        assert_eq!(sr.restored, 2);
    }
    assert_eq!(covered.len(), 6, "rotating sample must cover all files");
}
