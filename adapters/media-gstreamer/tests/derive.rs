//! Sprite, waveform and HLS derivatives on generated media (ffmpeg makes the fixtures and
//! checks the HLS output; tests only).
#![allow(clippy::unwrap_used)]

use std::process::Command;

use tapelib_media_gstreamer::derive::{self, Hls, Recipe, Sprite, Waveform};

fn ffmpeg(args: &[&str]) -> bool {
    Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args)
        .status()
        .is_ok_and(|s| s.success())
}

fn clip(dir: &std::path::Path) -> std::path::PathBuf {
    let src = dir.join("src.mov");
    // 12 s at 25 fps, 640×360, with a 440 Hz tone that starts after 6 s of silence.
    assert!(
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25:duration=12",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=48000:cl=mono:d=6",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=6",
            "-filter_complex",
            "[1:a][2:a]concat=n=2:v=0:a=1[a]",
            "-map",
            "0:v",
            "-map",
            "[a]",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-c:a",
            "pcm_s16le",
            src.to_str().unwrap(),
        ]),
        "ffmpeg missing?"
    );
    src
}

#[test]
fn sprite_waveform_and_hls() {
    tapelib_media_gstreamer::init().unwrap();
    let t = tempfile::tempdir().unwrap();
    let src = clip(t.path());

    let out = t.path().join("sprite.jpg");
    let s: Sprite = serde_json::from_value(
        Recipe::find("sprite-160")
            .unwrap()
            .make(&src, &out)
            .unwrap(),
    )
    .unwrap();
    assert_eq!((s.count, s.interval_s, s.columns, s.rows), (12, 1.0, 10, 2));
    assert_eq!((s.tile_width, s.tile_height), (160, 90));
    let dims = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&dims.stdout).trim(), "1600,180");

    let out = t.path().join("wave.json");
    let w: Waveform =
        serde_json::from_value(Recipe::find("waveform").unwrap().make(&src, &out).unwrap())
            .unwrap();
    assert_eq!((w.version, w.channels, w.bits), (2, 1, 8));
    assert_eq!(w.data.len(), 2 * w.length as usize);
    // 100 peaks per second: silence first, then the tone (ffmpeg's sine is at 1/8 of full scale).
    assert!((1150..=1250).contains(&w.length), "{}", w.length);
    let (first, last) = w.data.split_at(w.data.len() / 2);
    assert!(
        first[..first.len() - 20]
            .iter()
            .all(|v| v.unsigned_abs() <= 1),
        "silence"
    );
    assert!(
        last[20..].chunks(2).all(|p| p[0] < -10 && p[1] > 10),
        "tone"
    );
    let file: Waveform = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(file, w);

    let out = t.path().join("hls.ts");
    let h: Hls =
        serde_json::from_value(Recipe::find("hls-720").unwrap().make(&src, &out).unwrap()).unwrap();
    assert_eq!((h.width, h.height), (640, 360));
    assert!(h.segments.len() >= 3, "{h:?}");
    let total: f64 = h.segments.iter().map(|s| s.duration_s).sum();
    assert!((total - 12.0).abs() < 0.5, "{total}");
    assert_eq!(
        h.segments.iter().map(|s| s.length).sum::<u64>(),
        std::fs::metadata(&out).unwrap().len()
    );
    // Every segment starts a valid transport stream on its own (byte-range playback).
    let bytes = std::fs::read(&out).unwrap();
    for s in &h.segments {
        assert_eq!(
            bytes[usize::try_from(s.offset).unwrap()],
            0x47,
            "TS sync byte"
        );
    }
    // An independent player accepts the generated playlist and decodes every frame.
    let m3u8 = t.path().join("index.m3u8");
    std::fs::write(&m3u8, derive::playlist(&h, "hls.ts")).unwrap();
    let frames = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "csv=p=0",
            m3u8.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    // ffprobe lists the stream once per HLS program.
    assert_eq!(
        String::from_utf8_lossy(&frames.stdout)
            .split_whitespace()
            .next()
            .unwrap_or(""),
        "300",
        "{}",
        String::from_utf8_lossy(&frames.stderr)
    );
}

#[test]
fn a_clip_without_audio_gets_an_empty_waveform() {
    tapelib_media_gstreamer::init().unwrap();
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("silent.mov");
    assert!(ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=25:duration=2",
        "-c:v",
        "mpeg4",
        src.to_str().unwrap()
    ]));
    let w = derive::waveform(&src, &t.path().join("w.json")).unwrap();
    assert_eq!((w.length, w.data.len()), (0, 0));
}
