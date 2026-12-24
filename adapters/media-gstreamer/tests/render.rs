//! Frame-accurate conform (PLAN Phase 4): frame-numbered originals, an OTIO with trims, a
//! timecode start, a speed change and a gap; the native render shows, frame by frame, exactly
//! the frames the OTIO states, and so does the independent ffmpeg reference render.
#![allow(clippy::unwrap_used, clippy::many_single_char_names)]

use serde_json::{Value, json};
use tapelib_media_gstreamer::proxy::Recipe;
use tapelib_media_gstreamer::render::{Step, render};
use tapelib_roundtrip::{fixtures, otio, strip};

fn rt(v: f64) -> Value {
    json!({"OTIO_SCHEMA": "RationalTime.1", "rate": 25.0, "value": v})
}

fn clip(url: &str, start: f64, dur: f64, avail: f64, speed: Option<f64>) -> Value {
    let effects = speed.map_or(
        json!([]),
        |s| json!([{"OTIO_SCHEMA": "LinearTimeWarp.1", "effect_name": "", "time_scalar": s}]),
    );
    json!({
        "OTIO_SCHEMA": "Clip.2", "name": url,
        "source_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(start), "duration": rt(dur)},
        "media_references": {"DEFAULT_MEDIA": {"OTIO_SCHEMA": "ExternalReference.1", "target_url": url,
            "available_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(avail), "duration": rt(100.0)}}},
        "active_media_reference_key": "DEFAULT_MEDIA",
        "effects": effects
    })
}

#[test]
fn native_render_matches_the_otio_frame_by_frame() {
    tapelib_media_gstreamer::init().unwrap();
    let t = tempfile::tempdir().unwrap();
    let m = fixtures::generate(&t.path().join("fx"), 4).unwrap();
    let (a, b) = (&m.assets[0], &m.assets[1]);
    let url = |x: &fixtures::Asset| format!("file://{}", x.proxy.display());
    // A001 starts at 01:00:00:00 (90000 frames at 25), B002 at 02:00:00:00.
    let timeline = json!({"OTIO_SCHEMA": "Timeline.1", "tracks": {"OTIO_SCHEMA": "Stack.1", "children": [
    {"OTIO_SCHEMA": "Track.1", "kind": "Video", "children": [
        clip(&url(a), 90_010.0, 30.0, 90_000.0, None),
        {"OTIO_SCHEMA": "Gap.1", "source_range": {"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(0.0), "duration": rt(5.0)}},
        clip(&url(b), 180_050.0, 20.0, 180_000.0, Some(2.0)),
        clip(&url(a), 90_000.0, 3.0, 90_000.0, None),
    ]}]}});
    let items = otio::items(&timeline).unwrap();
    let expected = otio::expected(&items, &m, &|x| otio::frame_times(&x.original)).unwrap();

    // Conform to originals and render natively.
    let steps: Vec<Step<'_>> = items
        .iter()
        .filter(|i| i.schema.starts_with("Clip") || i.schema.starts_with("Gap"))
        .map(|i| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let frames = i.duration.round() as u64;
            if i.schema.starts_with("Gap") {
                Step::Gap(frames)
            } else {
                let x = otio::resolve(&m, i.target_url.as_deref().unwrap()).unwrap();
                Step::Clip {
                    path: &x.original,
                    start_s: otio::source_seconds(i),
                    frames,
                    speed: otio::time_scalar(i),
                    transform: i.transform.clone(),
                    lut_path: None,
                }
            }
        })
        .collect();
    let out = t.path().join("render.mov");
    let n = render(
        &steps,
        25.0,
        640,
        360,
        &Recipe::find("h264-intra-half").unwrap(),
        &out,
    )
    .unwrap();
    assert_eq!(n, 58);
    let ours = strip::decode_video(&out).unwrap();
    let v = otio::verify(&expected.frames, &ours);
    assert_eq!(v.matching, v.expected, "{:?}", v.first_mismatches);

    // The independent reference (ffmpeg, from the conformed OTIO) agrees.
    let mut conformed = timeline.clone();
    otio::conform(&mut conformed, &m).unwrap();
    let reference = t.path().join("reference.mov");
    otio::reference_render(&otio::items(&conformed).unwrap(), &reference).unwrap();
    let theirs = strip::decode_video(&reference).unwrap();
    assert_eq!(
        otio::verify(&theirs, &ours).matching,
        ours.len(),
        "native and reference renders differ"
    );
}

#[test]
fn native_render_preserves_framing_between_proxy_and_original_with_transforms() {
    use tapelib_edit::{ClipTransform, Crop, TransformKeyframe};

    tapelib_media_gstreamer::init().unwrap();
    let t = tempfile::tempdir().unwrap();
    let m = fixtures::generate_mixed(&t.path().join("mixed"), 2).unwrap();
    // Asset 0: 1920x1080 original, 480x270 quarter proxy.
    let a = &m.assets[0];
    let tf = ClipTransform {
        position: (0.06, -0.04),
        anchor: (0.45, 0.52),
        scale: (1.4, 1.4),
        rotation_deg: 7.5,
        crop: Crop {
            left: 0.05,
            right: 0.05,
            top: 0.05,
            bottom: 0.05,
        },
        keyframes: vec![
            TransformKeyframe {
                time_s: 0.0,
                position: Some((0.0, 0.0)),
                anchor: Some((0.5, 0.5)),
                scale: Some((1.2, 1.2)),
                rotation_deg: Some(0.0),
                crop: None,
            },
            TransformKeyframe {
                time_s: 0.4,
                position: Some((0.08, -0.05)),
                anchor: Some((0.45, 0.55)),
                scale: Some((1.6, 1.6)),
                rotation_deg: Some(12.0),
                crop: None,
            },
        ],
    };

    let out_proxy = t.path().join("from_proxy.mov");
    let out_orig = t.path().join("from_orig.mov");
    let recipe = Recipe::find("h264-intra-half").unwrap();
    let n_p = render(
        &[Step::Clip {
            path: &a.proxy,
            start_s: 0.0,
            frames: 10,
            speed: 1.0,
            transform: Some(tf.clone()),
            lut_path: None,
        }],
        25.0,
        320,
        180,
        &recipe,
        &out_proxy,
    )
    .unwrap();
    let n_o = render(
        &[Step::Clip {
            path: &a.original,
            start_s: 0.0,
            frames: 10,
            speed: 1.0,
            transform: Some(tf),
            lut_path: None,
        }],
        25.0,
        320,
        180,
        &recipe,
        &out_orig,
    )
    .unwrap();
    assert_eq!(n_p, 10);
    assert_eq!(n_o, 10);

    // Compare decoded luma frames: framing from 1/4 proxy vs full original must match closely.
    let fp = tapelib_media_gstreamer::gray_frames(&out_proxy, 1, 10).unwrap();
    let fo = tapelib_media_gstreamer::gray_frames(&out_orig, 1, 10).unwrap();
    assert_eq!(fp.len(), fo.len());
    for ((_, _, _, gp), (_, _, _, go)) in fp.iter().zip(&fo) {
        assert_eq!(gp.len(), go.len());
        let sum: u64 = gp
            .iter()
            .zip(go)
            .map(|(&x, &y)| u64::from(x.abs_diff(y)))
            .sum();
        #[allow(clippy::cast_precision_loss)]
        let mae = sum as f64 / gp.len() as f64;
        assert!(
            mae < 14.0,
            "proxy vs original framed output diverged: MAE={mae:.2}"
        );
    }
}
