//! A camera 5 s fast films the QR clock: `tapelib clock measure` reports +5 s. The video is
//! made here (QR frames of the true time; container time = true time + 5 s).
#![allow(clippy::unwrap_used, clippy::many_single_char_names)]

use std::io::Write as _;
use std::process::{Command, Stdio};

#[test]
fn measures_a_fast_camera() {
    let t = tempfile::tempdir().unwrap();
    let out = t.path().join("clock.mp4");
    let (w, h, scale) = (320usize, 320usize, 6usize);
    let t0: i64 = 1_765_000_000_000; // true time of the first frame (ms)
    let creation = jiff::Timestamp::from_millisecond(t0 + 5_000)
        .unwrap()
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let mut ff = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "-s",
            &format!("{w}x{h}"),
            "-r",
            "10",
            "-i",
            "-",
        ])
        .args([
            "-c:v",
            "libx264",
            "-crf",
            "10",
            "-pix_fmt",
            "yuv420p",
            "-metadata",
            &format!("creation_time={creation}"),
        ])
        .arg(&out)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = ff.stdin.take().unwrap();
    for i in 0..30 {
        let f = tapelib_clock::encode(t0 + i * 100).unwrap();
        let mut px = vec![255u8; w * h];
        let off = (w - f.size * scale) / 2;
        for (k, b) in f.bits.bytes().enumerate() {
            if b == b'1' {
                let (mx, my) = (k % f.size, k / f.size);
                for dy in 0..scale {
                    for dx in 0..scale {
                        px[(off + my * scale + dy) * w + off + mx * scale + dx] = 0;
                    }
                }
            }
        }
        stdin.write_all(&px).unwrap();
    }
    drop(stdin);
    assert!(ff.wait().unwrap().success());

    let o = Command::new(env!("CARGO_BIN_EXE_tapelib"))
        .args(["clock", "measure", "--device", "cam-a"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let p: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(p["device"], "cam-a");
    assert_eq!(p["source"], "qr");
    let off: jiff::SignedDuration = serde_json::from_value(p["offset"].clone()).unwrap();
    assert!((off.as_secs_f64() - 5.0).abs() < 0.15, "offset {off}");
}
