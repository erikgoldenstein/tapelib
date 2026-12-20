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
