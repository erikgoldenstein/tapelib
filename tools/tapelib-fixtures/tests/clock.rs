//! End-to-end check of the clock evidence tools: QR frames come from the running clock server,
//! a video and a photo are built from them with a device time that is off by a known amount
//! (ffmpeg and exiftool as fixture generators), and `clock measure` must recover that offset.
//! Run inside `nix develop` (ffmpeg, ffprobe, exiftool).
#![allow(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

/// 2026-12-05T12:00:00Z: the true time of the first frame.
const T0_MS: i64 = 1_796_472_000_000;
const FPS: i64 = 25;
const FRAMES: i64 = 75;
const SCALE: usize = 8;
const W: usize = 640;
const H: usize = 480;

struct Server(Child, u16);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_server() -> Server {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_tapelib-fixtures"))
        .args(["clock", "serve", "--listen", &format!("127.0.0.1:{port}")])
        .spawn()
        .unwrap();
    let server = Server(child, port);
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return server;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("clock server did not start");
}

fn get(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    let (head, body) = resp.split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with("HTTP/1.") && head.contains(" 200 "),
        "{head}"
    );
    body.to_owned()
}

/// Rasterize one `{t, w, d}` QR from the server (path of `M x y h1v1h-1z` squares) into a
/// white W×H greyscale frame.
fn rasterize(q: &serde_json::Value) -> Vec<u8> {
    let mut px = vec![255u8; W * H];
    let d = q["d"].as_str().unwrap();
    for cell in d.split('M').filter(|c| !c.is_empty()) {
        let coords = cell.split('h').next().unwrap();
        let (x, y) = coords.split_once(' ').unwrap();
        let (x, y): (usize, usize) = (x.parse().unwrap(), y.parse().unwrap());
        for dy in 0..SCALE {
            for dx in 0..SCALE {
                px[(40 + y * SCALE + dy) * W + 100 + x * SCALE + dx] = 0;
            }
        }
    }
    px
}

fn write_pgm(path: &Path, px: &[u8]) {
    let mut f = std::fs::File::create(path).unwrap();
    write!(f, "P5\n{W} {H}\n255\n").unwrap();
    f.write_all(px).unwrap();
}

fn run(cmd: &mut Command) {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn measure(files: &[&Path], extra: &[&str]) -> Vec<serde_json::Value> {
    let out = Command::new(env!("CARGO_BIN_EXE_tapelib-fixtures"))
        .args(["clock", "measure"])
        .args(extra)
        .args(files)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "measure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn measure_recovers_known_offsets_from_server_qr_codes() {
    let server = start_server();
    let tmp = tempfile::tempdir().unwrap();

    let now: serde_json::Value = serde_json::from_str(&get(server.1, "/now")).unwrap();
    let host_ms = now["unix_ms"].as_i64().unwrap();
    let local_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    assert!((host_ms - local_ms).abs() < 2_000);
    assert!(get(server.1, "/").contains("tapelib clock"));

    let batch: Vec<serde_json::Value> =
        serde_json::from_str(&get(server.1, &format!("/qr-batch?from={T0_MS}&n=40"))).unwrap();
    let slot = |t: i64| &batch[usize::try_from((t - T0_MS) / 100).unwrap()];

    // Video: frame k is exposed at T0 + k/FPS and shows the QR of that 100 ms slot.
    for k in 0..FRAMES {
        let t = T0_MS + k * 1000 / FPS;
        write_pgm(
            &tmp.path().join(format!("f{k:04}.pgm")),
            &rasterize(slot(t)),
        );
    }
    // The camera clock is 7 s ahead and writes the start time in UTC (QuickTime convention).
    let video = tmp.path().join("C0001.MP4");
    run(Command::new("ffmpeg")
        .args(["-v", "error", "-framerate", &FPS.to_string(), "-i"])
        .arg(tmp.path().join("f%04d.pgm"))
        .args(["-c:v", "libx264", "-crf", "12", "-pix_fmt", "yuv420p"])
        .args(["-metadata", "creation_time=2026-12-05T12:00:07.000000Z"])
        .arg(&video));

    // Photo exposed at T0 + 1.23 s; camera set to Europe/Berlin (+01:00), 2.5 s behind.
    let photo = tmp.path().join("DSC00001.JPG");
    run(Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(tmp.path().join("f0030.pgm")) // 30 frames = 1.2 s → slot 12:00:01.200
        .args(["-q:v", "2"])
        .arg(&photo));
    run(Command::new("exiftool")
        .args([
            "-q",
            "-overwrite_original",
            "-DateTimeOriginal=2026:12:05 12:59:58",
            "-SubSecTimeOriginal=75",
            "-OffsetTimeOriginal=+01:00",
        ])
        .arg(&photo));

    let results = measure(&[&video, &photo], &["--tz", "Europe/Berlin"]);
    assert_eq!(results.len(), 2);

    let v = &results[0];
    assert_eq!(v["qr"]["frames_examined"], FRAMES);
    assert!(v["qr"]["decoded"].as_u64().unwrap() >= u64::try_from(FRAMES).unwrap() * 9 / 10);
    let off = v["offset_s"]["as_utc"].as_f64().unwrap();
    assert!((off - 7.0).abs() <= 0.06, "video offset {off}, record {v}");
    assert!(v["qr"]["spread_ms"].as_i64().unwrap() <= 100);

    // True exposure ≈ 12:00:01.25 (slot centre); device wrote 12:59:58.75 +01:00 = 11:59:58.75Z.
    let p = &results[1];
    assert_eq!(p["device_time"]["written_offset"], "+01:00");
    let off = p["offset_s"]["using_written_offset"].as_f64().unwrap();
    assert!((off + 2.5).abs() <= 0.06, "photo offset {off}, record {p}");
    let zoned = p["offset_s"]["as_device_zone"].as_f64().unwrap();
    assert!((zoned - off).abs() < 1e-9, "Berlin in December is +01:00");
}
