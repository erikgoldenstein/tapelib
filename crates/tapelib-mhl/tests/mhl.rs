//! tapelib's MHL is what the reference tool expects (the external check runs in the flake:
//! `checks.mhl-oracle`); here: round trips, chain growth, C4 against a known value.
#![allow(clippy::unwrap_used)]

use std::process::Command;

use jiff::Timestamp;
use tapelib_mhl::{
    Action, Creator, Entry, b3sum_list, c4_id, read_chain, read_generation, write_generation,
};

fn entry(path: &str, bytes: &[u8], action: Action) -> Entry {
    Entry {
        path: path.into(),
        size: bytes.len() as u64,
        mtime: Some(Timestamp::from_second(1_800_000_000).unwrap()),
        xxh64: tapelib_io::digests_of(bytes).xxh64,
        action,
        hashdate: Timestamp::from_second(1_800_000_100).unwrap(),
    }
}

#[test]
fn c4_matches_the_reference() {
    // c4 of the empty string, from the C4 reference implementation.
    assert_eq!(
        c4_id(b""),
        "c459dsjfscH38cYeXXYogktxf4Cd9ibshE3BHUo6a58hBXmRQdZrAkZzsWcbWtDg5oQstpDuni4Hirj75GEmTc1sFT"
    );
    assert_eq!(c4_id(b"x").len(), 90);
}

#[test]
fn generations_chain_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("20260101-000000_X");
    std::fs::create_dir_all(&root).unwrap();
    let a = [
        entry("DCIM/A & <B>.MP4", b"a", Action::Original),
        entry("x.txt", b"xx", Action::Original),
    ];
    let g1 = write_generation(
        &root,
        &a,
        &["SEALED"],
        &Creator::default(),
        Timestamp::from_second(1_800_000_200).unwrap(),
    )
    .unwrap();
    let b = [entry("DCIM/A & <B>.MP4", b"a", Action::Verified)];
    let g2 = write_generation(
        &root,
        &b,
        &[],
        &Creator::default(),
        Timestamp::from_second(1_800_000_300).unwrap(),
    )
    .unwrap();
    assert_eq!((g1.sequence, g2.sequence), (1, 2));
    assert_eq!(read_generation(&g1.path).unwrap(), a);
    assert_eq!(read_generation(&g2.path).unwrap(), b);
    let chain = read_chain(&root.join("ascmhl")).unwrap();
    assert_eq!(chain.len(), 2);
    assert_eq!(chain[1].c4, c4_id(&std::fs::read(&g2.path).unwrap()));
    assert!(
        !root.join("ascmhl").read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".part"))
    );
}

#[test]
fn b3sum_list_is_accepted_by_b3sum() {
    let dir = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8]); 3] = [
        ("plain.mp4", b"one"),
        ("with space.wav", b"two"),
        ("back\\slash.txt", b"three"),
    ];
    for (p, b) in files {
        std::fs::write(dir.path().join(p), b).unwrap();
    }
    let ids: Vec<_> = files
        .iter()
        .map(|(_, b)| tapelib_core::id::ContentId::of(b))
        .collect();
    let list = b3sum_list(files.iter().map(|(p, _)| *p).zip(ids.iter()));
    std::fs::write(dir.path().join("list.b3"), list).unwrap();
    match Command::new("b3sum")
        .arg("-c")
        .arg("list.b3")
        .current_dir(dir.path())
        .output()
    {
        Ok(out) => assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        ),
        Err(_) => eprintln!("b3sum not on PATH; covered by the flake check"),
    }
}

/// The reference implementation accepts tapelib's history: schema, verify, and a changed byte
/// fails. Skipped when `ascmhl` is not on PATH (the dev shell and the flake check have it).
#[test]
fn ascmhl_accepts_and_checks_tapelib_generations() {
    if Command::new("ascmhl").arg("--help").output().is_err() {
        eprintln!("ascmhl not on PATH; skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ingest");
    let files: [(&str, &[u8]); 4] = [
        ("DCIM/100/C0001.MP4", b"frames"),
        ("M4ROOT/CLIP/C0001M01.XML", b"<x/>"),
        ("a & b.txt", b"x"),
        // Kept byte for byte: the reader must not trim names.
        ("DCIM/ edge .JPG", b"y"),
    ];
    let mut entries = Vec::new();
    for (p, b) in files {
        let f = root.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, b).unwrap();
        let mtime =
            jiff::Timestamp::try_from(std::fs::metadata(&f).unwrap().modified().unwrap()).unwrap();
        let mut e = entry(p, b, Action::Original);
        e.mtime = Some(mtime);
        entries.push(e);
    }
    std::fs::write(root.join("SEALED"), b"").unwrap();
    std::fs::write(root.join("report.txt"), b"r").unwrap();
    write_generation(
        &root,
        &entries,
        &["SEALED", "report.txt"],
        &Creator::default(),
        Timestamp::now(),
    )
    .unwrap();

    let run = |args: &[&str]| Command::new(args[0]).args(&args[1..]).output().unwrap();
    let r = root.to_str().unwrap();
    let ok = run(&["ascmhl-debug", "verify", r]);
    assert!(
        ok.status.success(),
        "ascmhl-debug verify: {}{}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let ok = run(&["ascmhl", "diff", r]);
    assert!(
        ok.status.success(),
        "ascmhl diff (no new or missing files): {}{}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );

    let mhl = std::fs::read_dir(root.join("ascmhl"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "mhl"))
        .unwrap();
    let bin = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("ascmhl-debug"))
        .find(|p| p.exists())
        .unwrap();
    let share = std::fs::canonicalize(&bin)
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("share/ascmhl");
    let ok = Command::new("ascmhl-debug")
        .args(["xsd-schema-check", mhl.to_str().unwrap()])
        .current_dir(share)
        .output()
        .unwrap();
    let out =
        String::from_utf8_lossy(&ok.stdout).into_owned() + &String::from_utf8_lossy(&ok.stderr);
    assert!(ok.status.success() && !out.contains("ERROR"), "xsd: {out}");

    std::fs::write(root.join("DCIM/100/C0001.MP4"), b"frameZ").unwrap();
    let bad = run(&["ascmhl-debug", "verify", r]);
    assert!(
        !bad.status.success(),
        "a changed byte must fail verification"
    );
}
