//! End to end on small fixtures (ffmpeg as the fixture generator): proxies keep the frame
//! count, GOP settings take effect, seeks are frame-accurate, and an encoder that cannot take
//! the size fails with a clear message instead of a link error.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;

use serde_json::Value;

#[test]
fn recipes_on_a_small_clip() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    let st = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=sample_rate=48000", "-t", "2"])
        .args(["-c:v", "libx264", "-g", "25", "-c:a", "aac", "-ac", "2"])
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success());

    let out = Command::new(env!("CARGO_BIN_EXE_tapelib-proxybench"))
        .args(["run", "--play-secs", "1", "--seeks", "8", "--out"])
        .arg(dir.path().join("proxies"))
        .args([
            "--recipes",
            "prores-proxy-quarter,h264-intra-half,h264-gop12-half,dnxhr-lb-half",
        ])
        .arg(&src)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let rows: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let row = |name: &str| rows.iter().find(|r| r["recipe"] == name).unwrap();

    for name in ["prores-proxy-quarter", "h264-intra-half", "h264-gop12-half"] {
        let r = row(name);
        assert_eq!(r["errors"], serde_json::json!([]), "{name}: {r}");
        assert_eq!(r["frame_count_equal"], true, "{name}");
        assert_eq!(r["proxy_scan"]["frames"], 50, "{name}");
        assert_eq!(r["seeks"]["inaccurate"], 0, "{name}");
        assert!(r["playback"]["shown"].as_u64().unwrap() > 0, "{name}");
        assert!(r["encode"]["bytes"].as_u64().unwrap() > 0, "{name}");
    }
    assert_eq!(row("prores-proxy-quarter")["encode"]["width"], 160);
    assert_eq!(row("h264-intra-half")["encode"]["width"], 320);
    // All-intra really is all-intra; GOP 12 is not.
    assert_eq!(row("h264-intra-half")["proxy_scan"]["keyframes"], 50);
    assert!(
        row("h264-gop12-half")["proxy_scan"]["keyframes"]
            .as_u64()
            .unwrap()
            <= 5
    );
    // gst-libav's DNxHD encoder takes only 1920x1080 and 1280x720.
    let dnx = row("dnxhr-lb-half")["errors"][0].as_str().unwrap();
    assert!(dnx.contains("does not accept"), "{dnx}");

    // The report renders, and the proxy directory is never reused.
    let jsonl = dir.path().join("r.jsonl");
    std::fs::write(&jsonl, &text).unwrap();
    let rep = Command::new(env!("CARGO_BIN_EXE_tapelib-proxybench"))
        .arg("report")
        .arg(&jsonl)
        .output()
        .unwrap();
    assert!(rep.status.success());
    assert!(
        String::from_utf8(rep.stdout)
            .unwrap()
            .contains("| h264-intra-half | 320×180 |")
    );
    let again = Command::new(env!("CARGO_BIN_EXE_tapelib-proxybench"))
        .args(["run", "--out"])
        .arg(dir.path().join("proxies"))
        .arg(&src)
        .output()
        .unwrap();
    assert!(!again.status.success());
}
