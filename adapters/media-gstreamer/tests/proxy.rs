//! Proxy contract on generated media (ffmpeg is the fixture generator; tests only).
#![allow(clippy::unwrap_used)]

use std::process::Command;
use std::time::Duration;

use tapelib_media_gstreamer::proxy::{self, Recipe};

fn ffmpeg(args: &[&str]) -> bool {
    Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args)
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn proxy_keeps_every_frame_and_carries_the_asset_id() {
    tapelib_media_gstreamer::init().unwrap();
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src.mov");
    // 2 s at 25 fps with a frame counter burnt in, and audio.
    assert!(
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=2",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
            src.to_str().unwrap()
        ]),
        "ffmpeg missing?"
    );
    let out = std::env::var_os("KEEP")
        .map_or_else(|| t.path().join("proxy.mov"), std::path::PathBuf::from);
    let m = proxy::make(
        &src,
        &Recipe::find(proxy::DEFAULT).unwrap(),
        "blake3-s1-abc",
        &out,
    )
    .unwrap();
    assert_eq!((m.source_frames, m.proxy_frames), (50, 50));
    assert_eq!((m.width, m.height, m.fps), (160, 90, (25, 1)));
    let tags = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format_tags",
            "-of",
            "json",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let tags = String::from_utf8_lossy(&tags.stdout);
    assert!(tags.contains("tapelib:blake3-s1-abc"), "{tags}");
    assert!(tapelib_media_gstreamer::health(&out, Duration::from_secs(60)).ok);
}

#[test]
fn vfr_source_is_conformed_to_a_declared_timebase() {
    tapelib_media_gstreamer::init().unwrap();
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("vfr.mp4");
    // Frame timing jitters: drop every third frame of a 30 fps source, keep timestamps.
    assert!(ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=30:duration=2",
        "-vf",
        "select='not(eq(mod(n\\,3)\\,2))',setpts=N/FRAME_RATE/TB*1.5",
        "-fps_mode",
        "vfr",
        "-c:v",
        "mpeg4",
        src.to_str().unwrap()
    ]));
    let out = t.path().join("p.mov");
    let m = proxy::make(&src, &Recipe::find(proxy::TRAVEL).unwrap(), "x", &out).unwrap();
    let rate = f64::from(m.fps.0) / f64::from(m.fps.1);
    assert!((15.0..=60.0).contains(&rate), "{m:?}");
}

#[test]
fn a_corrupt_file_reports_unhealthy_instead_of_crashing() {
    tapelib_media_gstreamer::init().unwrap();
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("c.mov");
    assert!(ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=25:duration=1",
        "-c:v",
        "mpeg4",
        src.to_str().unwrap()
    ]));
    let mut b = std::fs::read(&src).unwrap();
    let n = b.len();
    b.truncate(n / 3);
    std::fs::write(&src, &b).unwrap();
    let h = tapelib_media_gstreamer::health(&src, Duration::from_secs(30));
    assert!(!h.ok || h.frames < 25, "{h:?}");
}
