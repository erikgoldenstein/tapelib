//! Spec §3: chain, recovery, read-only, file rollover.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use proptest::prelude::*;
use serde_json::json;
use tapelib_journal::{Error, Journal, Recovery, replay};

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<_> = walk(dir)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    v.sort();
    v
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn fill(dir: &Path, n: u64) -> Journal {
    let (mut j, _) = Journal::open(dir).unwrap();
    for i in 0..n {
        j.append_at(
            ts("2026-12-06T10:00:00Z"),
            "test",
            "ingest.detected",
            &json!({"i": i, "z": "last", "a": "first"}),
        )
        .unwrap();
    }
    j
}

fn kinds(dir: &Path) -> Vec<u64> {
    let mut seqs = Vec::new();
    replay(dir, |e| {
        seqs.push(e.seq);
        Ok(())
    })
    .unwrap();
    seqs
}

#[derive(serde::Serialize)]
struct Seal {
    z: &'static str,
    a: u32,
}

#[test]
fn appends_chain_and_survive_reopen() {
    let d = tempfile::tempdir().unwrap();
    drop(fill(d.path(), 3));
    let (mut j, rec) = Journal::open(d.path()).unwrap();
    assert_eq!(
        rec,
        Recovery {
            entries: 3,
            torn: None,
            read_only: None
        }
    );
    // A typed payload keeps its field order byte for byte (json! would sort keys itself).
    let a = j
        .append_at(
            ts("2026-12-06T11:00:00Z"),
            "test",
            "seal",
            &Seal { z: "last", a: 1 },
        )
        .unwrap();
    assert_eq!(a.seq, 4);
    assert_eq!(kinds(d.path()), vec![1, 2, 3, 4]);
    let text = fs::read_to_string(&files(d.path())[0]).unwrap();
    assert!(
        text.lines()
            .nth(3)
            .unwrap()
            .contains(r#""payload":{"z":"last","a":1}"#),
        "{text}"
    );
    // Replay hands the payload back exactly as written.
    let mut payloads = Vec::new();
    replay(d.path(), |e| {
        payloads.push(e.payload.get().to_owned());
        Ok(())
    })
    .unwrap();
    assert_eq!(payloads[3], r#"{"z":"last","a":1}"#);
    // The first entry chains to the genesis hash.
    assert!(text.contains(&format!(r#""prev":"{}""#, "0".repeat(64))));
}

#[test]
fn a_changed_payload_breaks_the_chain() {
    let d = tempfile::tempdir().unwrap();
    drop(fill(d.path(), 3));
    let f = &files(d.path())[0];
    let text = fs::read_to_string(f)
        .unwrap()
        .replacen(r#""i":1"#, r#""i":7"#, 1);
    fs::write(f, text).unwrap();
    let err = Journal::open(d.path()).unwrap_err();
    assert!(matches!(err, Error::Damaged { seq: 3, .. }), "{err}");
}

#[test]
fn a_missing_entry_is_refused() {
    let d = tempfile::tempdir().unwrap();
    drop(fill(d.path(), 3));
    let f = &files(d.path())[0];
    let lines: Vec<String> = fs::read_to_string(f)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    fs::write(f, format!("{}\n{}\n", lines[0], lines[2])).unwrap();
    let err = Journal::open(d.path()).unwrap_err();
    assert!(matches!(err, Error::Damaged { seq: 2, .. }), "{err}");
}

#[test]
fn torn_tail_is_moved_aside_and_writing_continues() {
    let d = tempfile::tempdir().unwrap();
    drop(fill(d.path(), 2));
    let f = files(d.path())[0].clone();
    fs::OpenOptions::new()
        .append(true)
        .open(&f)
        .unwrap()
        .write_all(br#"{"v":1,"seq":3,"ts":"20"#)
        .unwrap();
    let (mut j, rec) = Journal::open(d.path()).unwrap();
    assert_eq!(rec.entries, 2);
    let torn = rec.torn.expect("torn tail reported");
    assert_eq!(fs::read(&torn).unwrap(), br#"{"v":1,"seq":3,"ts":"20"#);
    assert_eq!(
        j.append_at(ts("2026-12-06T12:00:00Z"), "t", "seal", &json!({}))
            .unwrap()
            .seq,
        3
    );
    assert_eq!(kinds(d.path()), vec![1, 2, 3]);
}

#[test]
fn zero_filled_tail_is_torn_too() {
    let d = tempfile::tempdir().unwrap();
    drop(fill(d.path(), 2));
    let f = files(d.path())[0].clone();
    fs::OpenOptions::new()
        .append(true)
        .open(&f)
        .unwrap()
        .write_all(&[0u8; 512])
        .unwrap();
    let (_, rec) = Journal::open(d.path()).unwrap();
    assert_eq!(rec.entries, 2);
    assert!(rec.torn.is_some());
}

#[test]
fn damage_before_the_tail_is_refused_not_recovered() {
    let d = tempfile::tempdir().unwrap();
    drop(fill(d.path(), 3));
    let f = &files(d.path())[0];
    let lines: Vec<String> = fs::read_to_string(f)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    fs::write(f, format!("{}\n{{garbage\n{}\n", lines[0], lines[2])).unwrap();
    assert!(matches!(
        Journal::open(d.path()).unwrap_err(),
        Error::Damaged { seq: 2, .. }
    ));
    assert!(
        !d.path().join("torn").exists(),
        "nothing moved when refusing"
    );
}

#[test]
fn replay_does_not_recover() {
    let d = tempfile::tempdir().unwrap();
    drop(fill(d.path(), 1));
    let f = files(d.path())[0].clone();
    fs::OpenOptions::new()
        .append(true)
        .open(&f)
        .unwrap()
        .write_all(b"{\"v\":")
        .unwrap();
    assert!(replay(d.path(), |_| Ok(())).is_err());
    assert_eq!(fs::read(&f).unwrap().last(), Some(&b':'), "file untouched");
}

#[test]
fn newer_schema_makes_it_read_only() {
    let d = tempfile::tempdir().unwrap();
    drop(fill(d.path(), 1));
    let f = files(d.path())[0].clone();
    let first = fs::read_to_string(&f).unwrap();
    let prev = blake3::hash(first.trim_end().as_bytes())
        .to_hex()
        .to_string();
    let future = format!(
        r#"{{"v":2,"seq":2,"ts":"2026-12-06T10:00:01Z","actor":"new","kind":"something.new","payload":{{}},"prev":"{prev}"}}"#
    );
    fs::write(&f, format!("{first}{future}\n")).unwrap();
    let (mut j, rec) = Journal::open(d.path()).unwrap();
    assert!(rec.read_only.is_some());
    assert!(matches!(
        j.append_at(ts("2026-12-06T13:00:00Z"), "t", "seal", &json!({})),
        Err(Error::ReadOnly(_))
    ));
}

#[test]
fn files_roll_over_by_utc_date_and_never_go_back() {
    let d = tempfile::tempdir().unwrap();
    let (mut j, _) = Journal::open(d.path()).unwrap();
    j.append_at(ts("2026-12-31T23:59:59Z"), "t", "a", &json!({}))
        .unwrap();
    j.append_at(ts("2027-01-01T00:00:01Z"), "t", "b", &json!({}))
        .unwrap();
    // Clock steps back: the entry stays in the newest file, so name order = seq order.
    j.append_at(ts("2026-12-31T12:00:00Z"), "t", "c", &json!({}))
        .unwrap();
    let names: Vec<_> = files(d.path())
        .iter()
        .map(|p| p.strip_prefix(d.path()).unwrap().to_owned())
        .collect();
    assert_eq!(
        names,
        [
            PathBuf::from("2026/2026-12-31.jsonl"),
            PathBuf::from("2027/2027-01-01.jsonl")
        ]
    );
    assert_eq!(
        fs::read_to_string(d.path().join("2027/2027-01-01.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    drop(j);
    assert_eq!(kinds(d.path()), vec![1, 2, 3]);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// A crash can leave any prefix of an unacknowledged write; recovery always yields exactly
    /// the acknowledged entries and appends continue the chain.
    #[test]
    fn crash_at_any_byte_keeps_every_acknowledged_entry(n in 1u64..6, cut in 0usize..400) {
        let d = tempfile::tempdir().unwrap();
        drop(fill(d.path(), n));
        // What the next append would have written, cut short at `cut` bytes.
        let scratch = tempfile::tempdir().unwrap();
        for f in files(d.path()) {
            let rel = f.strip_prefix(d.path()).unwrap();
            fs::create_dir_all(scratch.path().join(rel).parent().unwrap()).unwrap();
            fs::copy(&f, scratch.path().join(rel)).unwrap();
        }
        let (mut full, _) = Journal::open(scratch.path()).unwrap();
        full.append_at(ts("2026-12-06T10:00:00Z"), "test", "ingest.detected", &json!({"next": true})).unwrap();
        let f = files(d.path())[0].clone();
        let whole = fs::read(files(scratch.path())[0].clone()).unwrap();
        let acked = fs::read(&f).unwrap().len();
        let next = &whole[acked..];
        let partial = &next[..cut.min(next.len() - 1)]; // never the complete line
        fs::OpenOptions::new().append(true).open(&f).unwrap().write_all(partial).unwrap();

        let (mut j, rec) = Journal::open(d.path()).unwrap();
        prop_assert_eq!(rec.entries, n);
        prop_assert_eq!(rec.torn.is_some(), !partial.is_empty());
        prop_assert_eq!(j.append_at(ts("2026-12-06T10:00:00Z"), "t", "seal", &json!({})).unwrap().seq, n + 1);
        prop_assert_eq!(kinds(d.path()).len() as u64, n + 1);
    }
}

#[test]
fn open_from_a_checkpoint_verifies_only_what_follows() {
    let d = tempfile::tempdir().unwrap();
    let j = fill(d.path(), 5);
    let cp = j.checkpoint().unwrap();
    assert_eq!(cp.seq, 5);
    drop(j);
    // Positions written by append are the ones a walk finds.
    let mut last = None;
    replay(d.path(), |e| {
        last = Some(e.pos.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(last.as_ref(), Some(&cp.pos));

    let (mut j, _) = Journal::open(d.path()).unwrap();
    j.append_at(ts("2026-12-07T10:00:00Z"), "test", "k", &json!({"n": 6}))
        .unwrap();
    drop(j);
    let mut seen = Vec::new();
    let (j, rec) = Journal::open_from(d.path(), Some(&cp), |e| {
        seen.push(e.seq);
        Ok(())
    })
    .unwrap();
    assert_eq!((seen, rec.entries, j.last_seq()), (vec![6], 6, 6));
}

#[test]
fn a_checkpoint_that_does_not_match_is_refused_and_verify_upto_finds_old_damage() {
    let d = tempfile::tempdir().unwrap();
    let j = fill(d.path(), 4);
    let mut cp = j.checkpoint().unwrap();
    drop(j);
    cp.hash = "00".repeat(32);
    assert!(matches!(
        Journal::open_from(d.path(), Some(&cp), |_| Ok(())),
        Err(Error::Checkpoint(_))
    ));

    // Damage in the prefix: opening from a good checkpoint does not read it, verify_upto does.
    let j = fill(d.path(), 0);
    let cp = j.checkpoint().unwrap();
    drop(j);
    let f = &files(d.path())[0];
    let text = fs::read_to_string(f)
        .unwrap()
        .replacen("\"i\":0", "\"i\":9", 1);
    fs::write(f, text).unwrap();
    assert!(Journal::open_from(d.path(), Some(&cp), |_| Ok(())).is_ok());
    assert!(matches!(
        tapelib_journal::verify_upto(d.path(), cp.seq),
        Err(Error::Damaged { .. })
    ));
}

/// Review 1 #2: clock step backward followed by a restart must NEVER write a new entry into an
/// earlier-dated journal file than the last file written (which would break seq ordering on reopen).
#[test]
fn clock_step_back_across_restart_keeps_monotonic_file_order() {
    let d = tempfile::tempdir().unwrap();
    {
        let (mut j, _) = Journal::open(d.path()).unwrap();
        j.append_at(ts("2027-01-02T00:00:01Z"), "t", "k", &json!({"n": 1}))
            .unwrap();
        // Clock steps backward to an earlier date while still running: stays in 2027-01-02.jsonl.
        j.append_at(ts("2027-01-01T12:00:00Z"), "t", "k", &json!({"n": 2}))
            .unwrap();
    }
    // Restart: the reopened journal must remember the last FILE's path (2027-01-02.jsonl),
    // not just entry #2's earlier timestamp (2027-01-01).
    {
        let (mut j, rec) = Journal::open(d.path()).unwrap();
        assert_eq!(rec.entries, 2);
        j.append_at(ts("2027-01-01T12:05:00Z"), "t", "k", &json!({"n": 3}))
            .unwrap();
    }
    // Reopening again must succeed cleanly with seq 1, 2, 3 all in 2027-01-02.jsonl!
    let (j, rec) = Journal::open(d.path()).unwrap();
    assert_eq!((rec.entries, j.last_seq()), (3, 3));
    assert_eq!(kinds(d.path()), vec![1, 2, 3]);
    let names: Vec<_> = files(d.path())
        .iter()
        .map(|p| p.strip_prefix(d.path()).unwrap().to_owned())
        .collect();
    assert_eq!(names, [PathBuf::from("2027/2027-01-02.jsonl")]);
}

#[test]
fn verify_upto_stops_before_a_line_being_written() {
    let d = tempfile::tempdir().unwrap();
    let j = fill(d.path(), 3);
    let h = j.checkpoint().unwrap().hash;
    drop(j);
    let f = &files(d.path())[0];
    fs::OpenOptions::new()
        .append(true)
        .open(f)
        .unwrap()
        .write_all(b"{\"v\":1,\"seq\":4")
        .unwrap();
    assert_eq!(tapelib_journal::verify_upto(d.path(), 3).unwrap(), h);
}

/// Review 1 #2 repair path: if an older build wrote an entry into an earlier-dated file after a
/// backward clock step across a restart, `repair_out_of_order` verifies the full cryptographic
/// chain, backs up the original files, and rewrites them into monotonic date-ordered files.
#[test]
fn repair_out_of_order_recovers_legacy_clock_rollback_journal() {
    let d = tempfile::tempdir().unwrap();
    {
        let (mut j, _) = Journal::open(d.path()).unwrap();
        j.append_at(ts("2027-01-02T12:00:00Z"), "t", "k", &json!({"n": 1}))
            .unwrap();
        j.append_at(ts("2027-01-01T12:00:00Z"), "t", "k", &json!({"n": 2}))
            .unwrap();
        j.append_at(ts("2027-01-01T12:05:00Z"), "t", "k", &json!({"n": 3}))
            .unwrap();
    }
    // Simulate the pre-53c23cc broken layout: move seq 3's line into earlier `2027-01-01.jsonl`.
    let jan2 = d.path().join("2027/2027-01-02.jsonl");
    let jan1 = d.path().join("2027/2027-01-01.jsonl");
    let lines: Vec<String> = fs::read_to_string(&jan2)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(lines.len(), 3);
    fs::write(&jan2, format!("{}\n{}\n", lines[0], lines[1])).unwrap();
    fs::write(&jan1, format!("{}\n", lines[2])).unwrap();

    // Confirm broken layout fails to open with out-of-order seq error.
    let err = Journal::open(d.path()).unwrap_err();
    assert!(err.to_string().contains("out of order"), "{err}");

    // Repair succeeds, backs up originals, and re-opens cleanly with all 3 entries intact.
    let repaired = tapelib_journal::repair_out_of_order(d.path()).unwrap();
    assert_eq!(repaired, 3);
    let (j, rec) = Journal::open(d.path()).unwrap();
    assert_eq!((rec.entries, j.last_seq()), (3, 3));
    assert_eq!(kinds(d.path()), vec![1, 2, 3]);
}
