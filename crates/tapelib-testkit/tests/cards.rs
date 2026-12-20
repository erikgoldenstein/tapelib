//! Every shipped device spec generates, matches its ground truth by independent oracles
//! (b3sum, ffprobe/ffmpeg, exiftool), and is reproducible byte for byte.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::format_collect
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn specs() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("cards");
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    v.retain(|p| p.extension().is_some_and(|e| e == "toml"));
    v.sort();
    assert!(v.len() >= 5);
    v
}

fn generate(out: &Path) -> Vec<PathBuf> {
    specs()
        .iter()
        .flat_map(|s| {
            tapelib_testkit::card::generate(&tapelib_testkit::load(s).unwrap(), out).unwrap()
        })
        .collect()
}

fn truth(snap: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(snap.join("truth.json")).unwrap()).unwrap()
}

fn files(t: &Value) -> BTreeMap<String, Value> {
    t["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap().to_owned(), f.clone()))
        .collect()
}

fn out(cmd: &mut Command) -> (bool, String) {
    let o = cmd.output().unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr),
    )
}

#[test]
fn snapshots_match_truth_by_oracles() {
    let tmp = tempfile::tempdir().unwrap();
    for snap in generate(tmp.path()) {
        let t = truth(&snap);
        let card = snap.join("card");
        let fs = files(&t);
        // Every file on the card is in the truth and vice versa; b3sum agrees on every hash.
        let on_card: Vec<String> = walkdir::WalkDir::new(&card)
            .into_iter()
            .map(Result::unwrap)
            .filter(|e| e.file_type().is_file())
            .map(|e| {
                e.path()
                    .strip_prefix(&card)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(on_card.len(), fs.len(), "{}", snap.display());
        let list: String = fs
            .values()
            .map(|f| {
                format!(
                    "{}  {}\n",
                    f["blake3"].as_str().unwrap(),
                    f["path"].as_str().unwrap()
                )
            })
            .collect();
        std::fs::write(tmp.path().join("check.b3"), list).unwrap();
        let (ok, msg) = out(Command::new("b3sum")
            .current_dir(&card)
            .arg("-c")
            .arg(tmp.path().join("check.b3")));
        assert!(ok, "{}: {msg}", snap.display());

        // Distinct takes never share content (real recordings never do).
        let mut seen = BTreeMap::new();
        for f in fs.values().filter(|f| f["take"].is_u64()) {
            if let Some(other) = seen.insert(f["blake3"].as_str().unwrap(), f["path"].clone()) {
                panic!("{} and {other} have identical bytes", f["path"]);
            }
        }

        for (path, f) in &fs {
            let p = card.join(path);
            let kind = f["kind"].as_str().unwrap_or("");
            let fault = f["fault"].as_str();
            // Media decodes unless damaged; truncated media does not.
            if kind == "video" || kind == "audio" {
                let (ok, msg) = out(Command::new("ffmpeg")
                    .args(["-v", "error", "-i"])
                    .arg(&p)
                    .args([
                        "-fps_mode",
                        "passthrough",
                        "-enc_time_base:v",
                        "demux",
                        "-f",
                        "null",
                        "-",
                    ]));
                match fault {
                    Some("truncate") => assert!(
                        !ok || !msg.is_empty(),
                        "{path}: truncated file decoded cleanly"
                    ),
                    None => assert!(ok && msg.is_empty(), "{path}: {msg}"),
                    _ => {}
                }
            }
            // The embedded time is what an independent reader sees.
            if let (Some(want), None) = (f["embedded_time"].as_str(), fault) {
                let got = match kind {
                    "video" => {
                        out(Command::new("ffprobe")
                            .args([
                                "-v",
                                "error",
                                "-show_entries",
                                "format_tags=creation_time",
                                "-of",
                                "csv=p=0",
                            ])
                            .arg(&p))
                        .1
                    }
                    // EXIF in JPEG; BWF bext origination in WAV.
                    "image" | "audio" => {
                        out(Command::new("exiftool")
                            .args(["-s3", "-DateTimeOriginal"])
                            .arg(&p))
                        .1
                    }
                    _ => continue,
                };
                if kind == "audio" {
                    // exiftool prints BWF origination as "YYYY:MM:DD HH:MM:SS"; compare digits.
                    let digits =
                        |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
                    assert_eq!(digits(&got)[..14], digits(want)[..14], "{path}");
                } else {
                    assert!(
                        got.contains(want.trim_end_matches('Z').split('.').next().unwrap()),
                        "{path}: want {want}, got {got}"
                    );
                }
            }
        }
    }
}

#[test]
fn reproducible_byte_for_byte() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (sa, sb) = (generate(a.path()), generate(b.path()));
    assert_eq!(sa.len(), sb.len());
    for (x, y) in sa.iter().zip(&sb) {
        assert_eq!(
            std::fs::read(x.join("truth.json")).unwrap(),
            std::fs::read(y.join("truth.json")).unwrap(),
            "{}",
            x.display()
        );
    }
}

#[test]
fn behaviours_the_scenarios_promise() {
    let tmp = tempfile::tempdir().unwrap();
    let snaps = generate(tmp.path());
    let get = |name: &str| truth(snaps.iter().find(|s| s.ends_with(name)).unwrap());

    // Reset counter: the same path comes back with different content after a format (C4).
    let (before, after) = (
        files(&get("photo-video-recycled/1-asis")),
        files(&get("photo-video-recycled/3-recorded")),
    );
    let p = "DCIM/100_SYN/SYN_0001.MP4";
    assert_ne!(before[p]["blake3"], after[p]["blake3"]);
    // The catalogue is rewritten between ingests of the same card (C14).
    let appended = files(&get("photo-video-recycled/4-appended"));
    assert_ne!(
        after["MISC/CATALOG.TXT"]["blake3"],
        appended["MISC/CATALOG.TXT"]["blake3"]
    );
    assert_eq!(
        after[p]["blake3"], appended[p]["blake3"],
        "appending leaves earlier files alone"
    );
    // Device clock 37 min fast, local +02:00, written as if UTC.
    assert!(
        before[p]["device_local"]
            .as_str()
            .unwrap()
            .starts_with("2026-06-01T09:37")
    );

    // Continuing counter, no clock, chapters, power cut (C5, C7, C11).
    let first = files(&get("no-clock-chapters/1-asis"));
    let rec = files(&get("no-clock-chapters/3-recorded"));
    assert!(rec.contains_key("DCIM/REC0003_01.MP4") && !rec.contains_key("DCIM/REC0001_01.MP4"));
    assert!(first.values().all(|f| {
        f["device_local"]
            .as_str()
            .unwrap()
            .starts_with("2000-01-01")
    }));
    assert_eq!(first["DCIM/REC0002_03.MP4"]["fault"], "truncate");
    assert_eq!(first["DCIM/REC0002_02.MP4"]["chapter"], 2);

    // Volume serial changes on format; mtimes have the filesystem's resolution.
    assert_ne!(
        get("photo-video-recycled/1-asis")["volume_serial"],
        get("photo-video-recycled/3-recorded")["volume_serial"]
    );
    let snap = snaps
        .iter()
        .find(|s| s.ends_with("no-clock-chapters/1-asis"))
        .unwrap();
    for e in std::fs::read_dir(snap.join("card/DCIM")).unwrap() {
        let m = e.unwrap().metadata().unwrap().modified().unwrap();
        let ns = m.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        assert_eq!(ns % 2_000_000_000, 0, "FAT keeps even seconds");
    }

    // Odd names survive as bytes; case-only differences coexist on the source (T12).
    let edge = files(&get("edge-cases/1-asis"));
    for p in [
        "DCIM/100_SYN/CLIP.MP4",
        "DCIM/100_SYN/clip.mp4",
        "ünïcödé/фото 1.jpg",
        ".hidden/state.bin",
        "zero.MOV",
    ] {
        assert!(edge.contains_key(p), "{p}");
    }
    assert_eq!(edge["zero.MOV"]["size"], 0);

    // VFR really is variable: frame intervals differ.
    let snap = snaps
        .iter()
        .find(|s| s.ends_with("edge-cases/1-asis"))
        .unwrap();
    let pts = out(Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v",
            "-show_entries",
            "packet=pts",
            "-of",
            "csv=p=0",
        ])
        .arg(snap.join("card/containers/vfr.mov")))
    .1;
    let mut pts: Vec<i64> = pts.lines().map(|l| l.trim().parse().unwrap()).collect();
    pts.sort_unstable();
    let gaps: std::collections::BTreeSet<i64> = pts.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps.len() > 1, "constant frame intervals: {gaps:?}");
}
