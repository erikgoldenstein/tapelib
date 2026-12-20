//! Editor-free chain: fixtures → an OTIO edit on the proxies (as an editor would export it) →
//! conform to originals → reference render (ffmpeg) → frame-by-frame verify.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::many_single_char_names
)]

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn bin(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tapelib-roundtrip"))
        .args(args)
        .output()
        .unwrap()
}

fn rt(v: f64) -> Value {
    json!({"OTIO_SCHEMA": "RationalTime.1", "rate": 25.0, "value": v})
}

fn clip(proxy: &str, start: f64, dur: f64, avail: f64, speed: Option<f64>) -> Value {
    json!({
        "OTIO_SCHEMA": "Clip.2", "name": Path::new(proxy).file_name().unwrap().to_str(),
        "source_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(start), "duration": rt(dur)},
        "media_references": {"DEFAULT_MEDIA": {"OTIO_SCHEMA": "ExternalReference.1",
            "target_url": format!("file://{proxy}"),
            "available_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(avail), "duration": rt(100.0)}}},
        "active_media_reference_key": "DEFAULT_MEDIA",
        "effects": speed.map_or(json!([]), |s| json!([{"OTIO_SCHEMA": "LinearTimeWarp.1", "time_scalar": s}])),
    })
}

#[test]
fn conform_reference_render_and_verify() {
    let dir = tempfile::tempdir().unwrap();
    let fx = dir.path().join("fx");
    let out = bin(&["fixtures", fx.to_str().unwrap(), "--seconds", "4"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(fx.join("manifest.json")).unwrap()).unwrap();
    let proxy = |i: usize| manifest["assets"][i]["proxy"].as_str().unwrap().to_owned();

    let timeline = json!({"OTIO_SCHEMA": "Timeline.1", "name": "probe", "tracks": {"OTIO_SCHEMA": "Stack.1",
    "children": [{"OTIO_SCHEMA": "Track.1", "kind": "Video", "children": [
        // A001 has timecode 01:00:00:00: the editor states the source start in timecode.
        clip(&proxy(0), 90_010.0, 20.0, 90_000.0, None),
        {"OTIO_SCHEMA": "Gap.1", "source_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(0.0), "duration": rt(5.0)}},
        clip(&proxy(1), 30.0, 20.0, 0.0, Some(0.5)),
        // The VFR phone clip, from its 40th frame.
        clip(&proxy(2), 40.0, 15.0, 0.0, None),
    ]}]}});
    let edit = dir.path().join("edit.otio");
    std::fs::write(&edit, serde_json::to_vec(&timeline).unwrap()).unwrap();
    let (e, m) = (edit.to_str().unwrap(), fx.join("manifest.json"));
    let m = m.to_str().unwrap();

    let conformed = dir.path().join("conformed.otio");
    let c = conformed.to_str().unwrap();
    let out = bin(&["conform", e, "--manifest", m, "--out", c]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(&conformed).unwrap();
    assert!(
        text.contains("/originals/A001.mov") && !text.contains("/proxies/"),
        "{text}"
    );

    let render = dir.path().join("reference.mp4");
    let r = render.to_str().unwrap();
    let out = bin(&["reference", c, "--out", r]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = bin(&["verify", c, "--manifest", m, "--render", r]);
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["result"]["matching"], 60);

    // A render that is one frame late is caught.
    let late = dir.path().join("late.mp4");
    let st = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-i",
            r,
            "-vf",
            "trim=start_frame=1,setpts=PTS-STARTPTS",
            "-c:v",
            "libx264",
        ])
        .arg(&late)
        .status()
        .unwrap();
    assert!(st.success());
    assert!(
        !bin(&[
            "verify",
            c,
            "--manifest",
            m,
            "--render",
            late.to_str().unwrap()
        ])
        .status
        .success()
    );

    // A reference to media outside the manifest is refused, never guessed.
    let mut bad = timeline.clone();
    bad["tracks"]["children"][0]["children"][0]["media_references"]["DEFAULT_MEDIA"]["target_url"] =
        json!("file:///somewhere/A001.mov");
    std::fs::write(&edit, serde_json::to_vec(&bad).unwrap()).unwrap();
    let out = bin(&["conform", e, "--manifest", m, "--out", c]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unresolved"));
}
