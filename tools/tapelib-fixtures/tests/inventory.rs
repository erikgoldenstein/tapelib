//! End-to-end checks of `tapelib-fixtures inventory`, judged by the external `b3sum -c`
//! (PLAN.md §Evidence of correctness). Run inside `nix develop`, which provides `b3sum`.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Output};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tapelib-fixtures"))
}

fn inventory(root: &Path, out: &Path, extra: &[&str]) -> Output {
    bin()
        .arg("inventory")
        .arg(root)
        .arg("--out")
        .arg(out)
        .args(["--quiet", "--normal-priority"])
        .args(extra)
        .output()
        .expect("run tapelib-fixtures")
}

fn meta(out: &Output) -> serde_json::Value {
    assert!(
        out.status.success(),
        "inventory failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("meta json")
}

fn sample_tree(root: &Path) {
    fs::create_dir_all(root.join("DCIM/100MSDCF")).unwrap();
    fs::create_dir_all(root.join("PRIVATE/M4ROOT/CLIP")).unwrap();
    fs::create_dir_all(root.join("empty-dir")).unwrap();
    fs::write(root.join("DCIM/100MSDCF/DSC00001.JPG"), b"jpeg bytes").unwrap();
    fs::write(
        root.join("PRIVATE/M4ROOT/CLIP/C0001.MP4"),
        vec![7u8; 3 << 20],
    )
    .unwrap();
    fs::write(root.join("PRIVATE/M4ROOT/CLIP/C0001M01.XML"), b"<xml/>").unwrap();
    fs::write(root.join("empty.bin"), b"").unwrap();
    fs::write(root.join("back\\slash.wav"), b"odd name").unwrap();
    fs::write(root.join("new\nline.wav"), b"odder name").unwrap();
    symlink("DCIM", root.join("link-to-dcim")).unwrap();
}

#[test]
fn listing_is_checked_by_b3sum_and_resumes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("card");
    let out = tmp.path().join("inv");
    sample_tree(&root);

    let m = meta(&inventory(&root, &out, &["--allow-live"]));
    assert_eq!(m["files_hashed_this_run"], 6);
    assert_eq!(m["bytes_hashed_this_run"], (3 << 20) + 10 + 6 + 8 + 10);
    assert_eq!(m["consistent_snapshot"], false);

    // The external oracle checks every listed file against the source.
    let check = Command::new("b3sum")
        .arg("-c")
        .arg(out.join("inventory.b3sum"))
        .current_dir(&root)
        .output()
        .expect("b3sum must be on PATH (run tests inside `nix develop`)");
    assert!(
        check.status.success(),
        "b3sum -c failed:\n{}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let ok_lines = String::from_utf8_lossy(&check.stdout)
        .matches(": OK")
        .count();
    assert_eq!(ok_lines, 6);

    // The symlink is recorded, not followed.
    let jsonl = fs::read_to_string(out.join("inventory.jsonl")).unwrap();
    assert!(jsonl.contains(r#""kind":"symlink""#));
    assert!(jsonl.contains(r#""symlink_target":"DCIM""#));

    // Resume: nothing changed, nothing re-hashed.
    let m = meta(&inventory(&root, &out, &["--allow-live"]));
    assert_eq!(m["files_hashed_this_run"], 0);
    assert_eq!(m["skipped_unchanged"], 6);

    // A crash while appending leaves a torn line; the next run cuts it and carries on.
    let mut torn = fs::read(out.join("inventory.jsonl")).unwrap();
    torn.extend_from_slice(br#"{"v":1,"path":"PRIV"#);
    fs::write(out.join("inventory.jsonl"), torn).unwrap();
    fs::write(root.join("DCIM/100MSDCF/DSC00002.JPG"), b"second").unwrap();
    let m = meta(&inventory(&root, &out, &["--allow-live"]));
    assert_eq!(m["files_hashed_this_run"], 1);

    let runs: serde_json::Value =
        serde_json::from_slice(&fs::read(out.join("meta.json")).unwrap()).unwrap();
    assert_eq!(runs.as_array().unwrap().len(), 3);

    let stats = bin().arg("stats").arg(&out).arg("--json").output().unwrap();
    assert!(stats.status.success());
    let s: serde_json::Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert_eq!(s["files"]["count"], 7);
    assert_eq!(s["symlinks"], 1);
    assert_eq!(s["errors"], 0);
    assert_eq!(s["sources"][0]["sealed_intact"], true);

    // Every walked entry is accounted for, and the run sealed its output.
    let last = &runs.as_array().unwrap()[2];
    assert_eq!(
        last["entries_walked"].as_u64().unwrap(),
        last["records_written"].as_u64().unwrap() + last["skipped_unchanged"].as_u64().unwrap()
    );
    let b3 = Command::new("b3sum")
        .arg("--no-names")
        .arg(out.join("inventory.jsonl"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&b3.stdout).trim(),
        last["jsonl_blake3"].as_str().unwrap()
    );

    // A reference that changed afterwards is refused.
    let mut j = fs::OpenOptions::new()
        .append(true)
        .open(out.join("inventory.jsonl"))
        .unwrap();
    std::io::Write::write_all(&mut j, b"{\"v\":1,\"path\":\"forged\",\"kind\":\"file\",\"size\":1,\"mtime_ns\":0,\"dev\":0,\"ino\":0,\"nlink\":1,\"blake3\":\"00\"}\n").unwrap();
    let stats = bin().arg("stats").arg(&out).output().unwrap();
    assert!(!stats.status.success());
    assert!(String::from_utf8_lossy(&stats.stderr).contains("changed since"));
}

#[test]
fn refuses_live_root_and_output_inside_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("src");
    sample_tree(&root);

    let o = inventory(&root, &tmp.path().join("inv"), &[]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("not inside a ZFS snapshot"));

    let o = inventory(&root, &root.join("inv"), &["--allow-live"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("never write to the source"));
}

#[test]
fn unreadable_file_is_an_error_record_not_skipped() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        eprintln!("running as root: permission test is not meaningful, skipped");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("src");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("ok.bin"), b"ok").unwrap();
    fs::write(root.join("locked.bin"), b"no").unwrap();
    fs::set_permissions(root.join("locked.bin"), fs::Permissions::from_mode(0o000)).unwrap();

    let o = inventory(&root, &tmp.path().join("inv"), &["--allow-live"]);
    assert_eq!(o.status.code(), Some(2), "errors must give a non-zero exit");
    let jsonl = fs::read_to_string(tmp.path().join("inv/inventory.jsonl")).unwrap();
    assert!(jsonl.contains(r#""path":"locked.bin","kind":"error""#));
    let b3 = fs::read_to_string(tmp.path().join("inv/inventory.b3sum")).unwrap();
    assert_eq!(b3.lines().count(), 1);
}

fn running_as_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
}
