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

#[test]
fn mixed_resolution_proxy_switch_and_filmcraft_transform_conform() {
    let dir = tempfile::tempdir().unwrap();
    let fx = dir.path().join("mixed");
    let m = tapelib_roundtrip::fixtures::generate_mixed(&fx, 3).unwrap();
    assert_eq!(m.assets.len(), 3);

    // Clip 0: 1920x1080 edited at 1/4 (480x270)
    // Clip 1: 1280x720 edited at 1/2 (640x360)
    // Clip 2: 640x360 edited at 1/1 (640x360)
    let mut clip0 = clip(
        m.assets[0].proxy.to_str().unwrap(),
        90_005.0,
        15.0,
        90_000.0,
        None,
    );
    clip0["metadata"] = json!({
        "filmcraft": {
            "motion": {
                "anchor": [240.0, 135.0],
                "scale": 140.0,
                "rotation": 8.0,
                "crop_px": {"left": 24.0, "right": 24.0, "top": 13.5, "bottom": 13.5},
                "keyframes": [
                    {"time_s": 0.0, "anchor": [240.0, 135.0], "scale": 100.0},
                    {"time_s": 0.5, "anchor": [200.0, 100.0], "scale": 140.0}
                ]
            },
            "grade": {"saturation": 1.15}
        }
    });
    let mut clip1 = clip(
        m.assets[1].proxy.to_str().unwrap(),
        180_010.0,
        15.0,
        180_000.0,
        Some(1.5),
    );
    clip1["metadata"] = json!({
        "filmcraft": {
            "motion": {
                "anchor": [320.0, 180.0],
                "scale": 120.0
            }
        }
    });
    let mut clip2 = clip(m.assets[2].proxy.to_str().unwrap(), 5.0, 10.0, 0.0, None);
    clip2["metadata"] = json!({
        "filmcraft": {
            "motion": {
                "anchor": [320.0, 180.0]
            }
        }
    });

    let mut timeline = json!({
        "OTIO_SCHEMA": "Timeline.1",
        "name": "mixed-proxies",
        "tracks": {
            "OTIO_SCHEMA": "Stack.1",
            "children": [{
                "OTIO_SCHEMA": "Track.1",
                "kind": "Video",
                "children": [
                    clip0,
                    {"OTIO_SCHEMA": "Gap.1", "source_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(0.0), "duration": rt(5.0)}},
                    clip1,
                    clip2,
                ]
            }]
        }
    });

    // Simulate a mid-edit proxy switch on Clip 0 from quarter (480x270) -> half (960x540)
    // while originals remain offline!
    let rep = tapelib_edit::conform::conform_otio(&mut timeline, &|url| {
        let a = tapelib_roundtrip::otio::resolve(&m, url).map_err(|e| e.to_string())?;
        let (target_w, target_h) = if a.clip == 1 {
            (960, 540)
        } else {
            (a.proxy_width, a.proxy_height)
        };
        Ok(tapelib_edit::conform::MediaTarget {
            id: tapelib_core::id::ContentId::of(a.id.as_bytes()),
            target_url: url.to_owned(),
            original_dims: Some(tapelib_edit::Dimensions::new(
                a.original_width,
                a.original_height,
            )),
            source_dims: Some(tapelib_edit::Dimensions::new(a.proxy_width, a.proxy_height)),
            target_dims: Some(tapelib_edit::Dimensions::new(target_w, target_h)),
        })
    })
    .unwrap();
    assert_eq!(rep.clips_updated, 3);
    assert_eq!(rep.transforms_rescaled, 1);
    assert_eq!(
        timeline["tracks"]["children"][0]["children"][0]["metadata"]["filmcraft"]["motion"]["anchor"],
        json!([480.0, 270.0])
    );

    // Final conform to camera originals via `tapelib-roundtrip::otio::conform`.
    let n = tapelib_roundtrip::otio::conform(&mut timeline, &m).unwrap();
    assert_eq!(n, 3);

    let children = timeline["tracks"]["children"][0]["children"]
        .as_array()
        .unwrap();
    // Clip 0 (1920x1080): 240,135 @480x270 -> 480,270 @960x540 -> 960,540 @1920x1080
    assert_eq!(
        children[0]["metadata"]["filmcraft"]["motion"]["anchor"],
        json!([960.0, 540.0])
    );
    assert_eq!(
        children[0]["metadata"]["filmcraft"]["motion"]["keyframes"][1]["anchor"],
        json!([800.0, 400.0])
    );
    assert_eq!(
        children[0]["metadata"]["filmcraft"]["motion"]["crop_px"]["left"],
        json!(96.0)
    );
    assert_eq!(
        children[0]["metadata"]["filmcraft"]["grade"]["saturation"],
        json!(1.15)
    );
    // Clip 1 (1280x720): 320,180 @640x360 -> 640,360 @1280x720
    assert_eq!(
        children[2]["metadata"]["filmcraft"]["motion"]["anchor"],
        json!([640.0, 360.0])
    );
    // Clip 2 (640x360): 320,180 @640x360 -> unchanged
    assert_eq!(
        children[3]["metadata"]["filmcraft"]["motion"]["anchor"],
        json!([320.0, 180.0])
    );

    // Reference render from conformed originals is still frame-exact across all 3 mixed resolutions.
    let render = dir.path().join("mixed_ref.mp4");
    let items = tapelib_roundtrip::otio::items(&timeline).unwrap();
    tapelib_roundtrip::otio::reference_render(&items, &render).unwrap();
    let exp = tapelib_roundtrip::otio::expected(&items, &m, &|a| {
        tapelib_roundtrip::otio::frame_times(&a.original)
    })
    .unwrap();
    let got = tapelib_roundtrip::strip::decode_video(&render).unwrap();
    let v = tapelib_roundtrip::otio::verify(&exp.frames, &got);
    assert_eq!(v.matching, v.expected, "{:?}", v.first_mismatches);
    assert_eq!(v.expected, 45);
}
