//! The archive end to end, in process: seal, re-ingest, crash at every failpoint, rebuild.
#![allow(
    clippy::unwrap_used,
    clippy::many_single_char_names,
    clippy::assert_is_empty
)]

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use jiff::SignedDuration;
use tapelib_core::event::AgentClock;
use tapelib_core::event::{Method, Verification};
use tapelib_core::id::ContentId;
use tapelib_core::protection::{FailureDomain, Level, Location, Policy};
use tapelib_ports::{NoImmutability, SystemClock};
use tapelib_source_folder_shim::FolderSource;
use tapelib_store::{Archive, Config, Error, FAILPOINTS};

mod tapelib_source_folder_shim {
    pub use tapelib_source_folder::FolderSource;
}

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
    Archive::open(cfg(root), Box::new(NoImmutability), Arc::new(SystemClock)).unwrap()
}

fn card(dir: &Path) -> FolderSource {
    let files: [(&str, &[u8]); 5] = [
        ("DCIM/100CANON/IMG_0001.JPG", b"jpeg one"),
        ("DCIM/100CANON/MVI_0002.MP4", b"movie two"),
        ("DCIM/100CANON/MVI_0002.XML", b"<meta/>"),
        ("PRIVATE/dup.bin", b"jpeg one"),
        ("empty.txt", b""),
    ];
    for (p, b) in files {
        let f = dir.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b).unwrap();
    }
    FolderSource::new(dir, "card").assume_read_only()
}

fn ingest(
    a: &mut Archive,
    src: &dyn tapelib_ports::Source,
) -> Result<tapelib_core::wire::Sealed, tapelib_ingest::Error> {
    tapelib_ingest::ingest(&mut [a], src, &AgentClock::default()).map(|mut v| v.remove(0))
}

fn tool(args: &[&str], cwd: &Path) -> Option<std::process::Output> {
    Command::new(args[0])
        .args(&args[1..])
        .current_dir(cwd)
        .output()
        .ok()
}

#[test]
fn seal_writes_an_archive_standard_tools_can_check() {
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let mut a = open(&t.path().join("archive"));
    let s = ingest(&mut a, &src).unwrap();
    assert_eq!(s.level, Level::Ingested, "one copy is not enough to format");
    assert_eq!((s.report.files, s.report.new_files), (5, 5));
    let dir = a.originals().join(&s.dir);
    for f in [
        "SEALED",
        "manifest.jsonl",
        "report.json",
        "report.txt",
        "files/DCIM/100CANON/MVI_0002.XML",
        "files/PRIVATE/dup.bin",
        "files/empty.txt",
    ] {
        assert!(dir.join(f).exists(), "{f}");
    }
    assert_eq!(
        std::fs::read_dir(t.path().join("archive/staging/objects"))
            .unwrap()
            .count(),
        0,
        "staging cleaned"
    );
    if let Some(o) = tool(&["ascmhl-debug", "verify", dir.to_str().unwrap()], t.path()) {
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
        let o = tool(&["ascmhl", "diff", dir.to_str().unwrap()], t.path()).unwrap();
        assert!(
            o.status.success(),
            "ascmhl diff: {}",
            String::from_utf8_lossy(&o.stdout)
        );
    }

    // Re-ingest the same card: nothing new is stored, and the manifest says where bytes are.
    let s2 = ingest(&mut a, &src).unwrap();
    assert_eq!(s2.report.new_files, 0);
    assert_eq!(s2.report.already_archived_files, 5);
    assert!(
        !a.originals()
            .join(&s2.dir)
            .join("files")
            .read_dir()
            .unwrap()
            .any(|_| true)
    );
}

#[test]
fn a_damaged_copy_is_not_had_and_gets_sent_again() {
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let mut a = open(&t.path().join("archive"));
    ingest(&mut a, &src).unwrap();
    let c = ContentId::of(b"movie two");
    assert!(a.have(c).unwrap().is_some());
    a.record_verification(&Verification {
        location: "nas".into(),
        method: Method::Full,
        ok: vec![],
        failed: vec![c],
        tool: "test".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    assert!(
        a.have(c).unwrap().is_none(),
        "S2.4: a failed check means not had"
    );
    let s = ingest(&mut a, &src).unwrap();
    assert_eq!(
        s.report.new_files, 1,
        "only the damaged content travels again"
    );
}

#[test]
fn source_that_changes_between_reads_fails_verification() {
    struct Flaky(FolderSource);
    impl tapelib_ports::Source for Flaky {
        fn kind(&self) -> &str {
            "card"
        }
        fn facts(&self) -> tapelib_core::ingest::CarrierFacts {
            self.0.facts()
        }
        fn read_only(&self) -> bool {
            true
        }
        fn present(&self) -> bool {
            true
        }
        fn walk(&self) -> std::io::Result<tapelib_ports::Walk> {
            self.0.walk()
        }
        fn open(&self, p: &[u8]) -> std::io::Result<Box<dyn std::io::Read + Send>> {
            self.0.open(p)
        }
        fn reread_uncached(&self, p: &[u8]) -> std::io::Result<tapelib_io::UncachedRead> {
            let mut r = self.0.reread_uncached(p)?;
            if p.ends_with(b".MP4") {
                r.digests = tapelib_io::digests_of(b"bit flipped");
            }
            Ok(r)
        }
    }
    let t = tempfile::tempdir().unwrap();
    let src = Flaky(card(&t.path().join("card")));
    let mut a = open(&t.path().join("archive"));
    let e = ingest(&mut a, &src).unwrap_err();
    let tapelib_ingest::Error::Failed(f) = e else {
        panic!("{e}")
    };
    assert_eq!(f.paths, vec![b"DCIM/100CANON/MVI_0002.MP4".to_vec()]);
    assert_eq!(a.catalog().ingests().unwrap()[0].state, "failed");
}

#[test]
fn writable_sources_are_refused() {
    let t = tempfile::tempdir().unwrap();
    card(&t.path().join("card"));
    let src = FolderSource::new(t.path().join("card"), "card");
    let mut a = open(&t.path().join("archive"));
    assert!(ingest(&mut a, &src).is_err());
}

#[test]
fn torn_and_corrupt_uploads_are_detected_and_resumable() {
    let t = tempfile::tempdir().unwrap();
    let a = open(&t.path().join("archive"));
    let c = ContentId::of(b"0123456789");
    assert_eq!(
        a.receive(c, 0, &b"01234"[..]).unwrap(),
        5,
        "partial upload kept"
    );
    assert!(matches!(
        a.receive(c, 0, &b"0123456789"[..]),
        Err(Error::Offset { have: 5, .. })
    ));
    assert_eq!(a.receive(c, 5, &b"56789"[..]).unwrap(), 10);
    let d = ContentId::of(b"abc");
    assert!(matches!(
        a.receive(d, 0, &b"abd"[..]),
        Err(Error::Mismatch { .. })
    ));
    assert_eq!(a.staged_len(d), 0, "a wrong upload is discarded");
}

#[test]
fn crash_at_every_failpoint_seals_exactly_once_and_rebuild_matches() {
    for fp in FAILPOINTS {
        let t = tempfile::tempdir().unwrap();
        let src = card(&t.path().join("card"));
        let root = t.path().join("archive");
        {
            let mut a = open(&root);
            a.failpoints.arm(fp);
            let r = ingest(&mut a, &src);
            assert!(
                matches!(&r, Err(tapelib_ingest::Error::Target(m)) if m.contains("failpoint")),
                "{fp}: {r:?}"
            );
        } // the process "dies": nothing else runs
        let mut a = open(&root);
        // What the server could not finish alone, the agent continues (S2.3, S2.5).
        for (id, _) in a.open_ingests() {
            tapelib_ingest::resume(&mut a, id, &src).unwrap();
        }
        let rows = a.catalog().ingests().unwrap();
        assert_eq!(rows.len(), 1, "{fp}");
        assert_eq!(
            rows[0].state, "sealed",
            "{fp}: resumed to sealed; notes {:?}",
            a.recovery_notes
        );
        let sealed: Vec<_> = std::fs::read_dir(a.originals().join("ingests"))
            .unwrap()
            .collect();
        assert_eq!(sealed.len(), 1, "{fp}: exactly one ingest directory");
        assert_eq!(a.catalog().sealed_contents().unwrap().len(), 4, "{fp}");
        let live = a.catalog().dump().unwrap();
        drop(a);
        std::fs::remove_file(root.join("catalog/catalog.db")).unwrap();
        let _ = std::fs::remove_file(root.join("catalog/catalog.db-wal"));
        let _ = std::fs::remove_file(root.join("catalog/catalog.db-shm"));
        let rebuilt = open(&root).catalog().dump().unwrap();
        assert_eq!(live, rebuilt, "{fp}: rebuild-catalog = live (S3.5)");
    }
}

#[test]
fn one_writer_at_a_time() {
    let t = tempfile::tempdir().unwrap();
    let _a = open(t.path());
    assert!(matches!(
        Archive::open(
            cfg(t.path()),
            Box::new(NoImmutability),
            Arc::new(SystemClock)
        ),
        Err(Error::Locked(_))
    ));
}

#[test]
fn fixity_finds_a_flipped_bit_and_repair_restores_it() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let mut a = open(&t.path().join("archive"));
    ingest(&mut a, &src).unwrap();
    let policy = tapelib_store::fixity::Policy::default();
    let all = tapelib_store::fixity::RunOptions {
        seal_check: true,
        full: true,
        sample: true,
        everything: true,
    };
    assert!(a.fixity(&policy, &all).unwrap().failed.is_empty());

    // Bit rot in one original (same size, same mtime: only a re-hash sees it).
    let c = ContentId::of(b"movie two");
    let p = a.content_path(c).unwrap().unwrap();
    let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut b = std::fs::read(&p).unwrap();
    b[0] ^= 1;
    std::fs::write(&p, &b).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let r = a.fixity(&policy, &all).unwrap();
    assert_eq!(r.failed.iter().filter(|f| f.0 == c).count(), 1, "{r:?}");
    assert!(a.have(c).unwrap().is_none(), "a failed check is not a copy");

    // Repair from a good copy elsewhere (the replica, an offline disk).
    let good = t.path().join("good.mp4");
    std::fs::write(&good, b"movie two").unwrap();
    a.repair(c, &good).unwrap();
    assert!(a.have(c).unwrap().is_some());
    assert!(a.fixity(&policy, &all).unwrap().failed.is_empty());
}

#[test]
fn restore_drill_from_a_copy_of_the_tree() {
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let root = t.path().join("archive");
    let mut a = open(&root);
    ingest(&mut a, &src).unwrap();
    a.export_hash_list().unwrap();
    let list = std::fs::read_to_string(root.join("fixity/hashlist.b3")).unwrap();
    let r =
        tapelib_store::drill::restore_drill(&root, &list, &t.path().join("scratch"), 1).unwrap();
    assert_eq!((r.restored, r.failed.len()), (5, 0));
    // A damaged copy elsewhere fails the drill.
    let copy = t.path().join("replica");
    let o = Command::new("cp")
        .args(["-a", root.to_str().unwrap(), copy.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(o.status.success());
    let line = list.lines().find(|l| l.contains("MVI_0002.MP4")).unwrap();
    let rel = line.split_once("  ").unwrap().1;
    let f = copy.join(rel);
    let mut perm = std::fs::metadata(&f).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o644);
    std::fs::set_permissions(&f, perm).unwrap();
    std::fs::write(&f, b"movie twO").unwrap();
    let r =
        tapelib_store::drill::restore_drill(&copy, &list, &t.path().join("scratch2"), 1).unwrap();
    assert_eq!(r.failed.len(), 1);
}

#[test]
fn verify_tree_names_failed_contents_exactly() {
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let root = t.path().join("archive");
    let mut a = open(&root);
    ingest(&mut a, &src).unwrap();
    a.export_hash_list().unwrap();
    let list = std::fs::read_to_string(root.join("fixity/hashlist.b3")).unwrap();
    let ids = std::fs::read_to_string(root.join("fixity/hashlist.ids")).unwrap();
    let r = tapelib_store::drill::verify_tree(&root, &list, 1);
    assert_eq!((r.restored, r.failed.len()), (5, 0));
    let c = ContentId::of(b"movie two");
    let p = a.content_path(c).unwrap().unwrap();
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    std::fs::write(&p, b"movie twO").unwrap();
    let r = tapelib_store::drill::verify_tree(&root, &list, 1);
    assert_eq!(tapelib_store::drill::failed_ids(&ids, &r), vec![c]);
}

#[test]
fn probes_are_journaled_and_the_organizer_runs_over_the_catalog() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("archive");
    let mut a = open(&root);
    ingest(&mut a, &card(&t.path().join("card"))).unwrap();
    assert_eq!(a.probe_new().unwrap(), 4);
    assert_eq!(
        a.probe_new().unwrap(),
        0,
        "the same reader does not probe twice"
    );
    // The same card again: the clip is found once.
    ingest(&mut a, &card(&t.path().join("card"))).unwrap();
    a.add_clock_period(&tapelib_store::ClockPeriod {
        device: "carrier:none".into(),
        from: "2000-01-01T00:00".parse().unwrap(),
        to: None,
        offset: jiff::SignedDuration::ZERO,
        tz: "UTC".into(),
        source: "user".into(),
    })
    .unwrap();
    let (clips, shoots) = a.organize(&tapelib_organize::Settings::default()).unwrap();
    let mut primaries: Vec<_> = clips.iter().map(|c| c.primary.as_str()).collect();
    primaries.sort_unstable();
    assert_eq!(
        primaries,
        ["DCIM/100CANON/IMG_0001.JPG", "DCIM/100CANON/MVI_0002.MP4"]
    );
    let mvi = clips.iter().find(|c| c.primary.ends_with("MP4")).unwrap();
    assert_eq!(mvi.sidecars.len(), 1);
    assert_eq!(shoots.len(), 1, "both files have mtimes seconds apart");
    // Probes and clock periods are journal facts: the rebuilt catalog is identical.
    let live = a.catalog().dump().unwrap();
    drop(a);
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(root.join(format!("catalog/catalog.db{ext}")));
    }
    assert_eq!(live, open(&root).catalog().dump().unwrap());
}

#[test]
fn hash_lists_are_signed_and_checked_by_minisign() {
    let t = tempfile::tempdir().unwrap();
    let keys = t.path().join("keys");
    let key = tapelib_store::sign::generate(&keys).unwrap();
    assert!(
        tapelib_store::sign::generate(&keys).is_err(),
        "never replaces a key"
    );
    let src = card(&t.path().join("card"));
    let mut a = open(&t.path().join("archive"));
    a.set_signing_key(key).unwrap();
    ingest(&mut a, &src).unwrap();
    let fx = a.config().root.join("fixity");
    let public = std::fs::read_to_string(keys.join("hashlist.pub")).unwrap();
    let comment = tapelib_store::sign::verify_file(&public, &fx.join("hashlist.b3")).unwrap();
    assert!(comment.starts_with("hashlist.b3 journal-seq"), "{comment}");
    tapelib_store::sign::verify_file(&public, &fx.join("hashlist.ids")).unwrap();
    // The stock tool agrees, and a changed list fails.
    let ok = std::process::Command::new("minisign")
        .args(["-Vq", "-p"])
        .arg(keys.join("hashlist.pub"))
        .arg("-m")
        .arg(fx.join("hashlist.b3"))
        .status();
    if let Ok(s) = ok {
        assert!(s.success());
    }
    let mut list = std::fs::read_to_string(fx.join("hashlist.b3")).unwrap();
    list.push_str("0000  originals/forged\n");
    std::fs::write(fx.join("hashlist.b3"), list).unwrap();
    assert!(tapelib_store::sign::verify_file(&public, &fx.join("hashlist.b3")).is_err());
}

#[test]
fn interrupted_file_copy_completes_on_the_next_run() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let mut a = open(&t.path().join("archive"));
    ingest(&mut a, &src).unwrap();
    let root = a.config().root.clone();
    let disk = t.path().join("offline-1");
    tapelib_store::replicate::replicate(&root, &disk).unwrap();
    // Pulled mid-file: the file never got its name, a short `.part` is left over, read-only as
    // an earlier copier left it (a Samba share refuses to overwrite that).
    let c = ContentId::of(b"movie two");
    let rel = a.content_path(c).unwrap().unwrap();
    let rel = rel.strip_prefix(&root).unwrap();
    let copy = disk.join(rel);
    std::fs::remove_file(&copy).unwrap();
    let part = copy.with_file_name(format!(
        ".{}.part",
        copy.file_name().unwrap().to_str().unwrap()
    ));
    std::fs::write(&part, b"mov").unwrap();
    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o444)).unwrap();

    let r = tapelib_store::replicate::replicate(&root, &disk).unwrap();
    assert!(r.copied_files >= 1, "{r:?}");
    assert!(!part.exists());
    let list = std::fs::read_to_string(disk.join("fixity/hashlist.b3")).unwrap();
    let v = tapelib_store::drill::verify_tree(&disk, &list, 1);
    assert!(v.failed.is_empty() && v.restored == 5, "{:?}", v.failed);
}

#[test]
fn file_copy_replica_verifies_and_repairs_home() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let mut a = open(&t.path().join("archive"));
    ingest(&mut a, &src).unwrap();
    let root = a.config().root.clone();
    let disk = t.path().join("offline-1");
    let r = tapelib_store::replicate::replicate(&root, &disk).unwrap();
    assert_eq!(r.ingests, 1);
    let again = tapelib_store::replicate::replicate(&root, &disk).unwrap();
    assert_eq!(
        (again.ingests, again.present),
        (1, r.copied_files - 2),
        "only hash lists recopied"
    );
    // The copy verifies against the hash list it carries, with b3sum too.
    let list = std::fs::read_to_string(disk.join("fixity/hashlist.b3")).unwrap();
    let v = tapelib_store::drill::verify_tree(&disk, &list, 1);
    assert!(v.failed.is_empty() && v.restored == 5, "{:?}", v.failed);
    if let Some(o) = tool(&["b3sum", "-c", "fixity/hashlist.b3"], &disk) {
        assert!(o.status.success());
    }
    // Bit rot at home is repaired from the offline disk.
    let c = ContentId::of(b"movie two");
    let home = a.content_path(c).unwrap().unwrap();
    let rel = home.strip_prefix(&root).unwrap().to_owned();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(&home, b"movie twO").unwrap();
    assert!(
        a.repair(c, &home).is_err(),
        "a damaged copy is never used as the source"
    );
    a.repair(c, &disk.join(&rel)).unwrap();
    assert_eq!(std::fs::read(&home).unwrap(), b"movie two");
}

#[test]
fn views_link_into_originals_and_xmp_carries_the_time() {
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let mut a = open(&t.path().join("archive"));
    ingest(&mut a, &src).unwrap();
    let _ = a.probe_new();
    let s = tapelib_organize::Settings::default();
    let v = tapelib_store::views::ViewSettings {
        sidecars: true,
        ..Default::default()
    };
    let r = a.build_views(&s, &v).unwrap();
    assert_eq!(r.views.len(), 4);
    let r2 = a.build_views(&s, &v).unwrap();
    assert_eq!(r.entries, r2.entries, "rebuild is stable");
    let views = a.config().root.join("views");
    let find = |dir: &Path, name: &str| -> Vec<std::path::PathBuf> {
        let mut out = vec![];
        let mut stack = vec![dir.to_owned()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if std::fs::symlink_metadata(&p).unwrap().is_dir() {
                    stack.push(p);
                } else if p.file_name().unwrap() == name {
                    out.push(p);
                }
            }
        }
        out
    };
    for view in ["by-shoot", "by-date", "by-device", "by-type"] {
        let hits = find(&views.join(view), "MVI_0002.MP4");
        assert_eq!(hits.len(), 1, "{view}");
        assert!(
            std::fs::symlink_metadata(&hits[0])
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(std::fs::read_link(&hits[0]).unwrap().is_relative());
        assert_eq!(
            std::fs::read(&hits[0]).unwrap(),
            b"movie two",
            "{view} resolves into originals"
        );
    }
    let side = find(&views.join("by-shoot"), "MVI_0002.MP4.xmp");
    assert_eq!(side.len(), 1);
    let c = ContentId::of(b"movie two");
    let x = a.config().root.join(format!("derived/xmp/{c}.xmp"));
    let body = std::fs::read_to_string(&x).unwrap();
    assert!(body.contains(&c.to_string()));
    if let Some(o) = tool(
        &[
            "exiftool",
            "-s3",
            "-XMP-exif:DateTimeOriginal",
            x.to_str().unwrap(),
        ],
        t.path(),
    ) {
        let got = String::from_utf8_lossy(&o.stdout);
        assert!(got.trim().len() >= 19, "exiftool read {got:?}");
    }
}

#[test]
fn crash_before_rename_of_the_last_upload_resumes() {
    // A sequence-test find: the crash leaves a complete `.part`; the uploader must still ask the
    // store to finish it instead of taking "all bytes there" for "uploaded".
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("card");
    for (p, b) in [
        ("A.JPG", &b"alpha"[..]),
        ("B.MP4", b"bravo"),
        ("copy-of-a", b"alpha"),
    ] {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(p), b).unwrap();
    }
    let src = FolderSource::new(&dir, "card").assume_read_only();
    let root = t.path().join("archive");
    {
        let mut a = open(&root);
        a.failpoints.arm("receive.before_rename");
        assert!(ingest(&mut a, &src).is_err());
    }
    let mut a = open(&root);
    for (id, _) in a.open_ingests() {
        tapelib_ingest::resume(&mut a, id, &src).unwrap();
    }
    assert_eq!(a.catalog().sealed_contents().unwrap().len(), 2);
}

#[test]
fn a_reingest_replaces_a_copy_that_failed_fixity() {
    // A sequence-test find: the re-ingest stored a good copy, but reads, checks and restores
    // kept going to the damaged first one.
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let root = t.path().join("archive");
    let mut a = open(&root);
    ingest(&mut a, &src).unwrap();
    let c = ContentId::of(b"movie two");
    let first = a.content_path(c).unwrap().unwrap();
    std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(&first, b"movie twO").unwrap();
    let all = tapelib_store::fixity::RunOptions {
        seal_check: true,
        full: true,
        sample: false,
        everything: true,
    };
    let policy = tapelib_store::fixity::Policy::default();
    assert!(!a.fixity(&policy, &all).unwrap().failed.is_empty());
    assert!(a.have(c).unwrap().is_none());

    ingest(&mut a, &src).unwrap();
    let second = a.content_path(c).unwrap().unwrap();
    assert_ne!(first, second, "the new copy is the one tracked");
    assert!(a.have(c).unwrap().is_some());
    let r = a.fixity(&policy, &all).unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    // The journal says the same after a rebuild.
    drop(a);
    for f in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
        let _ = std::fs::remove_file(root.join("catalog").join(f));
    }
    assert_eq!(open(&root).content_path(c).unwrap().unwrap(), second);
}

#[test]
fn seal_check_journals_one_constant_size_sweep_and_rebuilds_identically() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("archive");
    let mut a = open(&root);
    // Many contents: the sweep entry must not list them.
    let dir = t.path().join("card");
    for i in 0..300 {
        let f = dir.join(format!("DCIM/F{i:04}.MP4"));
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, format!("clip {i}")).unwrap();
    }
    ingest(&mut a, &FolderSource::new(&dir, "card").assume_read_only()).unwrap();
    let policy = tapelib_store::fixity::Policy::default();
    let seal_only = tapelib_store::fixity::RunOptions {
        seal_check: true,
        ..Default::default()
    };
    for _ in 0..3 {
        let r = a.fixity(&policy, &seal_only).unwrap();
        assert_eq!((r.seal_checked, r.rehashed), (300, 0), "{r:?}");
    }
    let mut sweeps = Vec::new();
    tapelib_journal::replay(&Archive::journal_dir(&root), |e| {
        if e.kind == tapelib_core::event::kind::SWEEP {
            sweeps.push(e.payload.get().len());
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(sweeps.len(), 3);
    assert!(
        sweeps.iter().all(|&n| n < 512),
        "sweep entries stay small: {sweeps:?}"
    );
    // Every content is current at the store, and the method is reported.
    let c = ContentId::of(b"clip 7");
    let v = a.catalog().verifications_for(c).unwrap();
    assert_eq!(v.len(), 1, "{v:?}");
    assert!(v[0].ok);
    assert_eq!(v[0].method.as_deref(), Some("\"seal-check\""));

    let live = a.catalog().dump().unwrap();
    drop(a);
    std::fs::remove_file(root.join("catalog/catalog.db")).unwrap();
    let _ = std::fs::remove_file(root.join("catalog/catalog.db-wal"));
    let _ = std::fs::remove_file(root.join("catalog/catalog.db-shm"));
    let rebuilt = open(&root).catalog().dump().unwrap();
    assert_eq!(live, rebuilt, "rebuild-catalog = live (S3.5)");
}

#[test]
fn overdue_contents_skip_pacing_but_not_the_hard_budget() {
    let t = tempfile::tempdir().unwrap();
    let mut a = open(&t.path().join("archive"));
    let dir = t.path().join("card");
    for i in 0..10 {
        let f = dir.join(format!("F{i}.MP4"));
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, vec![b'a' + i; 100]).unwrap();
    }
    ingest(&mut a, &FolderSource::new(&dir, "card").assume_read_only()).unwrap();
    // Pacing alone would re-hash half of the archive per run; everything is overdue.
    let mut policy = tapelib_store::fixity::Policy {
        full_period: SignedDuration::from_secs(2),
        interval: SignedDuration::from_secs(1),
        budget_bytes: u64::MAX,
        ..Default::default()
    };
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let full = tapelib_store::fixity::RunOptions {
        full: true,
        ..Default::default()
    };
    let r = a.fixity(&policy, &full).unwrap();
    assert_eq!(r.rehashed, 10, "overdue: not held back by pacing: {r:?}");
    std::thread::sleep(std::time::Duration::from_millis(2100));
    policy.budget_bytes = 300;
    let r = a.fixity(&policy, &full).unwrap();
    assert_eq!(r.rehashed, 3, "the hard budget still holds: {r:?}");
    assert_eq!(r.overdue, 7, "{r:?}");
}

#[test]
fn open_resumes_from_the_checkpoint_and_the_seal_check_verifies_the_whole_chain() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("archive");
    let mut a = open(&root);
    ingest(&mut a, &card(&t.path().join("card"))).unwrap();
    let seq = a.journal_seq();
    drop(a);

    // Damage early in the journal: a reopen from the checkpoint does not read it…
    let jfile = std::fs::read_dir(root.join("journal"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.is_dir() && p.file_name().is_some_and(|n| n.len() == 4))
        .and_then(|y| std::fs::read_dir(y).unwrap().next())
        .unwrap()
        .unwrap()
        .path();
    let text = std::fs::read_to_string(&jfile).unwrap();
    // Same length: the checkpoint offsets later in the file stay valid.
    let damaged = text.replacen("\"actor\":\"test\"", "\"actor\":\"tesT\"", 1);
    assert_ne!(text, damaged);
    std::fs::write(&jfile, &damaged).unwrap();
    let mut a = open(&root);
    assert!(
        a.recovery_notes.iter().all(|n| !n.contains("whole chain")),
        "{:?}",
        a.recovery_notes
    );
    // …the scheduled seal check does, and says so.
    let r = a
        .fixity(
            &tapelib_store::fixity::Policy::default(),
            &tapelib_store::fixity::RunOptions {
                seal_check: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(r.journal_damage.is_some(), "{r:?}");
    drop(a);

    // Repaired journal: verified up to the last entry.
    let now = std::fs::read_to_string(&jfile).unwrap();
    std::fs::write(
        &jfile,
        now.replacen("\"actor\":\"tesT\"", "\"actor\":\"test\"", 1),
    )
    .unwrap();
    let mut a = open(&root);
    let r = a
        .fixity(
            &tapelib_store::fixity::Policy::default(),
            &tapelib_store::fixity::RunOptions {
                seal_check: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(r.journal_damage, None);
    assert!(r.journal_verified.unwrap() >= seq);
}

#[test]
fn a_catalog_from_another_journal_is_refused() {
    let t = tempfile::tempdir().unwrap();
    let (r1, r2) = (t.path().join("one"), t.path().join("two"));
    let mut a = open(&r1);
    ingest(&mut a, &card(&t.path().join("card"))).unwrap();
    drop(a);
    let mut b = open(&r2);
    ingest(&mut b, &card(&t.path().join("card2"))).unwrap();
    drop(b);
    for f in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
        let _ = std::fs::remove_file(r2.join("catalog").join(f));
        if r1.join("catalog").join(f).exists() {
            std::fs::copy(r1.join("catalog").join(f), r2.join("catalog").join(f)).unwrap();
        }
    }
    assert!(
        Archive::open(cfg(&r2), Box::new(NoImmutability), Arc::new(SystemClock)).is_err(),
        "a foreign catalog must not be caught up silently"
    );
}

#[test]
fn ingests_between_fixity_plan_and_finish_are_not_misreported() {
    // The fixity pass reads files without the archive lock (plan → execute → finish), so the
    // archive can change in between. Deterministic stand-in for that race: change it between
    // the steps and check what is journaled.
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let src = card(&t.path().join("card"));
    let root = t.path().join("archive");
    let mut a = open(&root);
    ingest(&mut a, &src).unwrap();
    let c = ContentId::of(b"movie two");
    let first = a.content_path(c).unwrap().unwrap();
    std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(&first, b"movie twO").unwrap();

    let policy = tapelib_store::fixity::Policy::default();
    let all = tapelib_store::fixity::RunOptions {
        seal_check: true,
        full: true,
        sample: false,
        everything: true,
    };
    let plan = a.plan_fixity(&policy, &all).unwrap();
    let out = plan.execute();

    // Meanwhile a new card arrives. (A re-ingest of the damaged card would deduplicate: the
    // damage is not journaled yet, so the holder cannot change before finish.)
    let dir = t.path().join("other");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("NEW.MP4"), b"arrived during the run").unwrap();
    ingest(&mut a, &FolderSource::new(&dir, "other").assume_read_only()).unwrap();
    let new = ContentId::of(b"arrived during the run");

    // The sweep entry is accepted (the catalog re-derives its set), the damage found by the
    // run is still reported, and the content sealed after the plan is not claimed checked.
    let r = a.finish_fixity(out).unwrap();
    assert!(r.failed.iter().any(|(x, _)| *x == c), "{r:?}");
    assert!(
        a.have(c).unwrap().is_none(),
        "the damaged copy no longer counts"
    );
    assert!(
        a.catalog()
            .verifications_for(new)
            .unwrap()
            .iter()
            .all(|v| v.method.as_deref() != Some("\"seal-check\"")),
        "content sealed after the plan is not reported as seal-checked"
    );
    // Re-ingesting now replaces the damaged copy, and the next run is clean.
    ingest(&mut a, &src).unwrap();
    assert_ne!(a.content_path(c).unwrap().unwrap(), first);
    let after = a.fixity(&policy, &all).unwrap();
    assert!(after.failed.is_empty(), "{after:?}");

    let live = a.catalog().dump().unwrap();
    drop(a);
    for f in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
        let _ = std::fs::remove_file(root.join("catalog").join(f));
    }
    assert_eq!(
        open(&root).catalog().dump().unwrap(),
        live,
        "rebuild = live"
    );
}

/// Scale: journal growth per scheduled seal check is constant at a large archive, and the
/// catalog still rebuilds identically. Nightly only (`cargo test -- --ignored`); size from
/// `TAPELIB_SCALE_FILES` (default 20 000).
#[test]
#[ignore = "slow; nightly"]
fn at_scale_seal_checks_do_not_grow_the_journal_with_the_archive() {
    let n: usize = std::env::var("TAPELIB_SCALE_FILES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("archive");
    let dir = t.path().join("card");
    for i in 0..n {
        let f = dir.join(format!("DCIM/{:03}GOPRO/GX{i:06}.MP4", 100 + i / 999));
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, format!("scale clip {i}")).unwrap();
    }
    let mut a = open(&root);
    let started = std::time::Instant::now();
    ingest(&mut a, &FolderSource::new(&dir, "card").assume_read_only()).unwrap();
    eprintln!("ingest of {n} files: {:?}", started.elapsed());

    let journal_bytes = || -> u64 {
        std::fs::read_dir(Archive::journal_dir(&root))
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum()
    };
    let policy = tapelib_store::fixity::Policy::default();
    let seal_only = tapelib_store::fixity::RunOptions {
        seal_check: true,
        ..Default::default()
    };
    let mut growth = Vec::new();
    for _ in 0..5 {
        let before = journal_bytes();
        let started = std::time::Instant::now();
        let r = a.fixity(&policy, &seal_only).unwrap();
        eprintln!("seal check: {:?}", started.elapsed());
        assert_eq!(r.seal_checked, n, "{r:?}");
        growth.push(journal_bytes() - before);
    }
    assert!(
        growth.iter().all(|&g| g < 2048),
        "each seal check adds a small, constant amount, whatever the archive size: {growth:?}"
    );

    let live = a.catalog().dump().unwrap();
    drop(a);
    let started = std::time::Instant::now();
    drop(open(&root));
    eprintln!("reopen from checkpoint: {:?}", started.elapsed());
    for f in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
        let _ = std::fs::remove_file(root.join("catalog").join(f));
    }
    let started = std::time::Instant::now();
    let rebuilt = open(&root).catalog().dump().unwrap();
    eprintln!("rebuild from journal: {:?}", started.elapsed());
    assert_eq!(live, rebuilt, "rebuild = live at scale");
}

#[test]
fn daily_seal_check_never_erases_existing_fixity_failure() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("archive");
    let card = t.path().join("card");
    std::fs::create_dir_all(&card).unwrap();
    let bytes = b"original camera bytes";
    std::fs::write(card.join("CLIP001.MP4"), bytes).unwrap();
    let c = tapelib_io::digests_of(bytes).id;

    let mut a = open(&root);
    let src = FolderSource::new(&card, "card").assume_read_only();
    let _sealed = ingest(&mut a, &src).unwrap();
    let loc = a.config().location.id.clone();

    // Simulate a bit-rot hash failure recorded after seal while file stat stays unchanged.
    a.record_verification(&Verification {
        location: loc.clone(),
        method: Method::Full,
        ok: vec![],
        failed: vec![c],
        tool: "test-bitrot".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    let before = a.catalog().last_verified(&loc).unwrap();
    assert!(
        before.iter().any(|(id, _, ok)| *id == c && !*ok),
        "failure must be recorded before seal_check: {before:?}"
    );

    // Run daily stat-only seal_check: it MUST NOT overwrite ok=0 back to ok=1!
    let policy = tapelib_store::fixity::Policy::default();
    let seal_only = tapelib_store::fixity::RunOptions {
        seal_check: true,
        ..Default::default()
    };
    a.fixity(&policy, &seal_only).unwrap();
    let after = a.catalog().last_verified(&loc).unwrap();
    assert!(
        after.iter().any(|(id, _, ok)| *id == c && !*ok),
        "stat-only seal_check must NEVER erase an existing fixity failure: {after:?}"
    );
}

#[test]
fn reclaim_verification_removes_travel_copy_without_incrementing_failed_metric() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("archive");
    let card = t.path().join("card");
    std::fs::create_dir_all(&card).unwrap();
    let bytes = b"travel footage bytes";
    std::fs::write(card.join("CLIP002.MP4"), bytes).unwrap();
    let c = tapelib_io::digests_of(bytes).id;

    let mut a = open(&root);
    let src = FolderSource::new(&card, "card").assume_read_only();
    let _sealed = ingest(&mut a, &src).unwrap();

    a.declare(
        Location {
            id: "laptop-ssd".into(),
            device: "laptop-ssd".into(),
            domain: FailureDomain::Travel,
            max_age: SignedDuration::from_hours(24 * 7),
        },
        "local",
    )
    .unwrap();
    a.record_verification(&Verification {
        location: "laptop-ssd".into(),
        method: Method::Copy,
        ok: vec![c],
        failed: vec![],
        tool: "tapelib-agent 0.0.0".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    assert_eq!(a.catalog().last_verified("laptop-ssd").unwrap().len(), 1);

    // Reclaim removes the travel copy without recording a red fixity failure.
    a.record_verification(&Verification {
        location: "laptop-ssd".into(),
        method: Method::Copy,
        ok: vec![],
        failed: vec![c],
        tool: "tapelib-agent 0.0.0 reclaim".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    })
    .unwrap();
    assert!(
        a.catalog().last_verified("laptop-ssd").unwrap().is_empty(),
        "reclaimed travel copy must be removed from verification_latest"
    );
    let m = a.metrics().unwrap();
    assert!(
        m.contains("tapelib_location_failed_contents{location=\"laptop-ssd\"} 0"),
        "reclaimed travel copy must not count as a failed verification:\n{m}"
    );
    assert!(
        m.contains("tapelib_staging_bytes "),
        "staging bytes metric must be exported:\n{m}"
    );
}

#[test]
fn concurrent_staging_receives_for_same_content_do_not_corrupt_part_file() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("archive");
    let a = open(&root);
    let staging = a.staging();
    let payload: Vec<u8> = (0..262_144u32).map(|i| (i % 251) as u8).collect();
    let cid = tapelib_io::digests_of(&payload).id;

    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for _ in 0..4 {
            let st = staging.clone();
            let bytes = payload.clone();
            handles.push(s.spawn(move || st.receive(cid, 0, &bytes[..])));
        }
        for h in handles {
            let n = h.join().unwrap().expect("serialized concurrent receive");
            assert_eq!(n, cid.size);
        }
    });
    assert_eq!(staging.staged_len(cid), cid.size);
}
