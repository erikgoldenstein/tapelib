//! Phase 3 simulation on a synthetic legacy tree: classes, times, interrupted inventory,
//! reconciliation against an external b3sum listing, import into originals/imports, re-import
//! as a no-op, derivatives reported but not merged.
#![allow(
    clippy::unwrap_used,
    clippy::many_single_char_names,
    clippy::format_collect
)]

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use jiff::SignedDuration;
use tapelib_core::event::AgentClock;
use tapelib_core::protection::{FailureDomain, Location, Policy};
use tapelib_import::{Class, Filtered, Rules, classify, inventory, reconcile};
use tapelib_ports::{NoImmutability, SystemClock};
use tapelib_source_folder::FolderSource;
use tapelib_store::{Archive, Config};

fn ffmpeg(args: &[&str]) {
    assert!(
        Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap()
            .success()
    );
}

fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

fn legacy(root: &Path) {
    let w = root.join("2019-07-14 Wedding");
    std::fs::create_dir_all(&w).unwrap();
    std::fs::create_dir_all(root.join("Exports")).unwrap();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=25:duration=2",
        "-c:v",
        "mpeg4",
        w.join("C0001.MOV").to_str().unwrap(),
    ]);
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=25:duration=3",
        "-c:v",
        "mpeg4",
        w.join("C0002.MOV").to_str().unwrap(),
    ]);
    // An export: same name, same duration, smaller, other bytes.
    ffmpeg(&[
        "-i",
        w.join("C0001.MOV").to_str().unwrap(),
        "-vf",
        "scale=160:90",
        "-c:v",
        "mpeg4",
        root.join("Exports/C0001.mp4").to_str().unwrap(),
    ]);
    put(
        root,
        "Backup/2019-07-14 Wedding/C0001.MOV",
        &std::fs::read(w.join("C0001.MOV")).unwrap(),
    );
    put(root, "Phone/IMG_20190715_101500.jpg", b"not really a jpeg");
    put(root, "card-copy/DCIM/MVI_0001.MP4", b"already an asset");
    for i in 0..25 {
        put(
            root,
            &format!("Copied/notes-{i:02}.txt"),
            format!("note {i}").as_bytes(),
        );
        let f = std::fs::File::options()
            .write(true)
            .open(root.join(format!("Copied/notes-{i:02}.txt")))
            .unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
            .unwrap();
    }
    put(root, ".DS_Store", b"x");
    put(root, "2019-07-14 Wedding/._C0001.MOV", b"apple double");
    put(root, ".Trashes/501/old.MOV", b"trash");
    put(root, "locked.bin", b"no permission");
    std::fs::set_permissions(
        root.join("locked.bin"),
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
}

fn archive(root: &Path) -> Archive {
    Archive::open(
        Config {
            root: root.to_owned(),
            location: Location {
                id: "nas".into(),
                device: "nas".into(),
                domain: FailureDomain::Home,
                max_age: SignedDuration::from_hours(168),
            },
            store_kind: "local".into(),
            actor: "test".into(),
            policy: Policy::default(),
        },
        Box::new(NoImmutability),
        Arc::new(SystemClock),
    )
    .unwrap()
}

#[test]
fn inventory_classify_reconcile_import() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("legacy");
    legacy(&src);
    let state = t.path().join("state");
    let rules = Rules::default();

    // An existing asset: a card ingested before.
    let mut a = archive(&t.path().join("nas"));
    let card = t.path().join("card");
    put(&card, "DCIM/MVI_0001.MP4", b"already an asset");
    tapelib_ingest::ingest(
        &mut [&mut a as &mut dyn tapelib_ingest::Target],
        &FolderSource::new(&card, "card").assume_read_only(),
        &AgentClock::default(),
    )
    .unwrap();

    // Interrupted inventory: half the records and a torn line, then resume.
    let full = inventory(&src, &state, &rules).unwrap();
    let jl = std::fs::read_to_string(state.join(tapelib_import::RECORDS)).unwrap();
    let half: String = jl
        .lines()
        .take(jl.lines().count() / 2)
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(
        state.join(tapelib_import::RECORDS),
        format!("{half}{{\"path\":\"torn"),
    )
    .unwrap();
    let resumed = inventory(&src, &state, &rules).unwrap();
    assert_eq!(full, resumed, "resume gives the same inventory");

    let have = |c| a.have(c).unwrap().is_some();
    let items = classify(&resumed, &have, &rules);
    // Root reads anything: the unreadable case only exists for ordinary users.
    let root_user = std::fs::read(src.join("locked.bin")).is_ok();
    if !root_user {
        assert!(matches!(
            items.iter().find(|i| i.path == "locked.bin").unwrap().class,
            Class::Unreadable { .. }
        ));
    }
    let class_of = |p: &str| {
        items
            .iter()
            .find(|i| i.path == p)
            .unwrap_or_else(|| panic!("{p}"))
            .class
            .clone()
    };
    assert_eq!(class_of("2019-07-14 Wedding/C0001.MOV"), Class::New);
    assert_eq!(
        class_of("Backup/2019-07-14 Wedding/C0001.MOV"),
        Class::DuplicateInSource {
            of: "2019-07-14 Wedding/C0001.MOV".into()
        }
    );
    assert_eq!(
        class_of("Exports/C0001.mp4"),
        Class::ProbableDerivative {
            of: "2019-07-14 Wedding/C0001.MOV".into()
        }
    );
    assert_eq!(
        class_of("card-copy/DCIM/MVI_0001.MP4"),
        Class::DuplicateOfArchive
    );
    assert!(matches!(class_of(".DS_Store"), Class::Excluded { .. }));
    assert!(matches!(
        class_of("2019-07-14 Wedding/._C0001.MOV"),
        Class::Excluded { .. }
    ));
    assert!(matches!(
        class_of(".Trashes/501/old.MOV"),
        Class::Excluded { .. }
    ));
    let it = |p: &str| items.iter().find(|i| i.path == p).unwrap().clone();
    assert_eq!(
        it("Phone/IMG_20190715_101500.jpg").time_source.as_deref(),
        Some("filename")
    );
    assert!(it("Copied/notes-03.txt").mtime_rewritten);
    assert_eq!(
        it("Copied/notes-03.txt").time_source.as_deref(),
        Some("mtime-rewritten")
    );

    // Reconciliation: classes sum to the whole; the external listing (b3sum, not tapelib) matches.
    let listing = Command::new("bash").args(["-c", "find . -type f ! -path './.Trashes/*' ! -name .DS_Store ! -name '._*' ! -name locked.bin -print0 | sort -z | xargs -0 b3sum"]).current_dir(&src).output().unwrap();
    assert!(listing.status.success(), "b3sum missing?");
    let r = reconcile(&items, Some(&String::from_utf8_lossy(&listing.stdout)));
    assert!(r.sums_up(), "{}", r.text());
    let x = r.external.clone().unwrap();
    assert_eq!(
        (
            x.matched,
            x.differing.len(),
            x.missing.len(),
            x.unlisted.len()
        ),
        (x.listed, 0, 0, usize::from(!root_user)),
        "{}",
        r.text()
    );
    println!("{}", r.text());

    // Import: excluded entries are counted, not copied; everything lands in originals/imports.
    let source = Filtered {
        inner: FolderSource::new(&src, "import").assume_read_only(),
        rules: rules.clone(),
    };
    let s = tapelib_ingest::ingest(
        &mut [&mut a as &mut dyn tapelib_ingest::Target],
        &source,
        &AgentClock::default(),
    )
    .unwrap()
    .remove(0);
    assert!(s.dir.starts_with("imports/"), "{}", s.dir);
    let m = a.catalog().manifest(s.ingest).unwrap();
    assert!(
        m.files
            .iter()
            .all(|f| !String::from_utf8_lossy(&f.path).contains(".DS_Store"))
    );
    // Duplicates are provenance of the existing asset (stored elsewhere), not new bytes.
    let dup = m
        .files
        .iter()
        .find(|f| f.path == b"card-copy/DCIM/MVI_0001.MP4")
        .unwrap();
    assert!(
        matches!(dup.stored, Some(tapelib_core::ingest::Stored::In(_))),
        "{dup:?}"
    );
    // The derivative is its own asset (reported, not merged).
    assert!(
        m.files.iter().any(|f| f.path == b"Exports/C0001.mp4"
            && f.stored == Some(tapelib_core::ingest::Stored::Here))
    );

    if !root_user {
        let locked = m.files.iter().find(|f| f.path == b"locked.bin").unwrap();
        assert!(
            locked.content.is_none() && locked.error.is_some(),
            "recorded, not skipped: {locked:?}"
        );
    }
    // Re-import: nothing new.
    let again = tapelib_ingest::ingest(
        &mut [&mut a as &mut dyn tapelib_ingest::Target],
        &source,
        &AgentClock::default(),
    )
    .unwrap()
    .remove(0);
    assert_eq!(again.report.new_files, 0);
}

#[test]
fn finalized_inventory_preserves_raw_paths_and_rejects_truncation() {
    use std::os::unix::ffi::OsStrExt;
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("raw-src");
    let state = t.path().join("state");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join(std::ffi::OsStr::from_bytes(b"clip\xfe.mov")),
        b"aaa",
    )
    .unwrap();
    std::fs::write(
        src.join(std::ffi::OsStr::from_bytes(b"clip\xff.mov")),
        b"bbbbbb",
    )
    .unwrap();

    let rules = Rules::default();
    let records = inventory(&src, &state, &rules).unwrap();
    assert_eq!(
        records.len(),
        2,
        "distinct raw non-UTF-8 paths must not collide"
    );
    let items = classify(&records, &|_| false, &rules);
    assert_eq!(items.len(), 2);

    let mut cls_text = String::new();
    for i in &items {
        cls_text.push_str(&serde_json::to_string(i).unwrap());
        cls_text.push('\n');
    }
    std::fs::write(state.join("classified.jsonl"), cls_text).unwrap();

    let fin = tapelib_import::finalize_inventory(&src, &state, &records, &items).unwrap();
    assert_eq!(fin.file_count, 2);
    assert_eq!(fin.total_bytes, 9);

    // Loading clean finalized state passes.
    let loaded = tapelib_import::load_finalized(&state).unwrap();
    assert_eq!(loaded, fin);

    // Truncating classified.jsonl is caught by load_finalized (I4).
    std::fs::write(state.join("classified.jsonl"), "").unwrap();
    assert!(tapelib_import::load_finalized(&state).is_err());

    // Tampering with finalized.json digest is caught by verify_integrity (I4).
    let mut bad = fin;
    bad.entries.pop();
    assert!(bad.verify_integrity().is_err());
}

/// Review 2 (`stale.sh`) & Review 1 Critical #2:
/// Live source rescan at release time detects files added after inventory, files overwritten
/// in place, and newly unreadable files.
#[test]
fn verify_source_matches_finalized_catches_added_and_modified_files() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let state = dir.path().join("state");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("clip.mov"), b"original-media").unwrap();

    let rules = Rules::default();
    let records = inventory(&src, &state, &rules).unwrap();
    let items = classify(&records, &|_| false, &rules);
    let fin = tapelib_import::finalize_inventory_with_rules(&src, &state, &records, &items, &rules)
        .unwrap();

    // Unchanged source matches cleanly.
    assert_eq!(
        tapelib_import::verify_source_matches_finalized(&fin).unwrap(),
        Vec::<String>::new()
    );

    // Adding a new file after inventory MUST block release!
    std::fs::write(src.join("new.mov"), b"brand-new-clip").unwrap();
    let drift_add = tapelib_import::verify_source_matches_finalized(&fin).unwrap();
    assert!(
        drift_add.iter().any(|r| r.contains("new.mov")),
        "added file must block release: {drift_add:?}"
    );
    std::fs::remove_file(src.join("new.mov")).unwrap();

    // Overwriting an existing file with equal-length bytes MUST block release!
    std::fs::write(src.join("clip.mov"), b"MODIFIED-MEDIA").unwrap();
    let drift_mod = tapelib_import::verify_source_matches_finalized(&fin).unwrap();
    assert!(
        drift_mod.iter().any(|r| r.contains("clip.mov")),
        "modified file must block release: {drift_mod:?}"
    );
}
