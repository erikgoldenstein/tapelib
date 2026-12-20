//! Fuzz bodies (PLAN.md: "`cargo-fuzz`: MHL, journal, metadata parsers — no panics").
//!
//! Each body takes arbitrary bytes, feeds them to one parser the way tapelib meets that input
//! (as a file on disk where the parser reads files) and checks that nothing panics and that the
//! parser's own guarantees hold. `fuzz/` runs them under libFuzzer (nightly, `cargo fuzz`); the
//! stable property tests in `tests/` run them on random and mutated seed inputs in every CI run.
//!
//! A body panics exactly when it finds a bug: that is how a fuzzer learns of one.
#![allow(clippy::missing_panics_doc)]

use std::fs;
use std::path::Path;

use tempfile::TempDir;

/// Which parser a body exercises (the `fuzz/` target names).
pub const TARGETS: &[(&str, fn(&[u8]))] = &[
    ("mhl_generation", mhl_generation),
    ("mhl_chain", mhl_chain),
    ("journal", journal),
    ("media_probe", media_probe),
    ("xmp_sidecar", xmp_sidecar),
    ("edit_formats", edit_formats),
];

fn scratch() -> TempDir {
    match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => panic!("scratch dir: {e}"),
    }
}

fn put(path: &Path, data: &[u8]) {
    if let Some(parent) = path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        panic!("mkdir {}: {e}", parent.display());
    }
    if let Err(e) = fs::write(path, data) {
        panic!("write {}: {e}", path.display());
    }
}

/// One MHL generation file: an error or entries, never a panic.
pub fn mhl_generation(data: &[u8]) {
    let d = scratch();
    let f = d.path().join("0001_x_2024-01-01_000000Z.mhl");
    put(&f, data);
    let _ = tapelib_mhl::read_generation(&f);
}

/// `ascmhl_chain.xml`: sequence numbers come out as parsed, never a panic.
pub fn mhl_chain(data: &[u8]) {
    let d = scratch();
    put(&d.path().join("ascmhl_chain.xml"), data);
    let _ = tapelib_mhl::read_chain(d.path());
}

/// A journal file with arbitrary content. `replay` never panics; when it accepts the file,
/// `open` accepts it too, sees the same entries, and (unless read-only) appends one more that
/// a second replay verifies.
pub fn journal(data: &[u8]) {
    let d = scratch();
    put(&d.path().join("2024").join("2024-01-01.jsonl"), data);
    let replayed = tapelib_journal::replay(d.path(), |_| Ok(()));
    let Ok((mut j, rec)) = tapelib_journal::Journal::open(d.path()) else {
        assert!(
            replayed.is_err(),
            "replay accepted a journal that open rejected"
        );
        return;
    };
    if let Ok(n) = replayed {
        assert_eq!(
            rec.entries, n,
            "open and replay disagree on the entry count"
        );
        assert!(rec.torn.is_none(), "replay accepted a torn tail");
    }
    if rec.read_only.is_some() {
        return;
    }
    // After recovery the journal must be appendable and verifiable from scratch.
    // An append may be refused (e.g. a recovered last entry dated in the future); a refusal
    // must leave the journal as readable as before.
    if j.append_at(
        jiff::Timestamp::now(),
        "fuzz",
        "fuzz.probe",
        &serde_json::json!({}),
    )
    .is_ok()
    {
        match tapelib_journal::replay(d.path(), |_| Ok(())) {
            Ok(n) => assert_eq!(n, rec.entries + 1, "appended entry not replayed"),
            Err(e) => panic!("journal unreadable after recovery and append: {e}"),
        }
    }
}

/// The metadata probe every import runs (ISO BMFF, BWF/iXML, JPEG XMP, EXIF): readers report
/// errors, never panic.
pub fn media_probe(data: &[u8]) {
    let d = scratch();
    let f = d.path().join("clip");
    put(&f, data);
    let _ = tapelib_media::probe(&f);
}

/// An `.xmp` sidecar.
pub fn xmp_sidecar(data: &[u8]) {
    let d = scratch();
    let f = d.path().join("clip.xmp");
    put(&f, data);
    let _ = tapelib_media::xmp::read(&f);
}

/// Edit decision lists the user sends (OTIO, FCP7 XML, CMX 3600 EDL); the first byte picks the
/// EDL frame rate so odd rates are covered too.
pub fn edit_formats(data: &[u8]) {
    let rate = match data.first() {
        Some(b) => [23.976, 24.0, 25.0, 29.97, 30.0, 50.0, 59.94, 0.0][usize::from(b & 7)],
        None => 25.0,
    };
    for format in ["otio", "xml", "edl"] {
        let _ = tapelib_edit::items(format, data);
    }
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = tapelib_edit::edl::items(text, rate);
        let _ = tapelib_edit::tc::frames(text, rate);
    }
}
