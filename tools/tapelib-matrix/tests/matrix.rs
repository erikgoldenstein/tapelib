//! End to end: fixtures made with ffmpeg and exiftool (fixture generators), probed by the
//! binary, checked field by field. Library *bugs* found by the matrix are not asserted here
//! (they may be fixed upstream); only what tapelib relies on.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn run(cmd: &mut Command) {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn ffmpeg(dir: &Path, args: &[&str]) {
    run(Command::new("ffmpeg")
        .current_dir(dir)
        .args(["-loglevel", "error", "-y"])
        .args(args));
}

/// Append an iXML chunk to a WAV file and fix the RIFF size.
fn add_ixml(path: &Path, xml: &str) {
    let mut b = std::fs::read(path).unwrap();
    b.extend_from_slice(b"iXML");
    b.extend_from_slice(&u32::try_from(xml.len()).unwrap().to_le_bytes());
    b.extend_from_slice(xml.as_bytes());
    if xml.len() % 2 == 1 {
        b.push(0);
    }
    let riff = u32::try_from(b.len() - 8).unwrap().to_le_bytes();
    b[4..8].copy_from_slice(&riff);
    std::fs::write(path, b).unwrap();
}

fn fixtures(d: &Path) {
    ffmpeg(
        d,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-g",
            "10",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-timecode",
            "01:02:03:04",
            "-metadata",
            "location=+48.1000+011.5000/",
            "-metadata",
            "creation_time=2024-05-01T10:20:30Z",
            "plain.mp4",
        ],
    );
    // Rotation is container metadata: remux with a display matrix (90° counter-clockwise).
    ffmpeg(
        d,
        &[
            "-display_rotation",
            "90",
            "-i",
            "plain.mp4",
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-c",
            "copy",
            "-metadata",
            "creation_time=2024-05-01T10:20:30Z",
            "rotated.mp4",
        ],
    );
    // 30 frames at 30 fps, then 15 at 15 fps.
    ffmpeg(
        d,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30",
            "-t",
            "2",
            "-vf",
            "setpts=if(lt(N\\,30)\\,N/30\\,1+(N-30)/15)/TB",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
            "vfr.mp4",
        ],
    );
    ffmpeg(
        d,
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=sample_rate=48000",
            "-t",
            "1.5",
            "-ac",
            "2",
            "-c:a",
            "pcm_s24le",
            "-write_bext",
            "1",
            "-metadata",
            "origination_date=2024-05-01",
            "-metadata",
            "origination_time=12:34:56",
            "-metadata",
            "time_reference=2160000",
            "-metadata",
            "originator=TestRec",
            "rec.wav",
        ],
    );
    add_ixml(
        &d.join("rec.wav"),
        "<BWFXML><PROJECT>Doc</PROJECT><SCENE>12A</SCENE><TAKE>3</TAKE></BWFXML>",
    );
    ffmpeg(
        d,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x480",
            "-frames:v",
            "1",
            "photo.jpg",
        ],
    );
    run(Command::new("exiftool").current_dir(d).args([
        "-q",
        "-overwrite_original",
        "-DateTimeOriginal=2024:05:01 12:00:00",
        "-OffsetTimeOriginal=+02:00",
        "-Make=TestCam",
        "-Model=X1",
        "-GPSLatitude=48.1",
        "-GPSLatitudeRef=N",
        "-GPSLongitude=11.5",
        "-GPSLongitudeRef=E",
        "-Orientation#=6",
        "photo.jpg",
    ]));
    // XMP only (no EXIF), and the same packet as a sidecar.
    ffmpeg(
        d,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x480",
            "-frames:v",
            "1",
            "xmp.jpg",
        ],
    );
    run(Command::new("exiftool").current_dir(d).args([
        "-q",
        "-overwrite_original",
        "-XMP-exif:DateTimeOriginal=2024:05:01 12:00:00+02:00",
        "-XMP-tiff:Make=XmpCam",
        "-XMP-tiff:Model=X2",
        "-XMP-exif:GPSLatitude=48.1",
        "-XMP-exif:GPSLongitude=-11.5",
        "xmp.jpg",
    ]));
    let out = Command::new("exiftool")
        .current_dir(d)
        .args(["-b", "-XMP", "xmp.jpg"])
        .output()
        .unwrap();
    assert!(out.status.success());
    std::fs::write(d.join("shot.xmp"), out.stdout).unwrap();
}

#[test]
fn probe_and_report() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("card");
    std::fs::create_dir(&media).unwrap();
    fixtures(&media);
    let out = dir.path().join("m.jsonl");
    run(Command::new(env!("CARGO_BIN_EXE_tapelib-matrix"))
        .args([
            "probe",
            "--label",
            "fixture",
            "--timeout-s",
            "30",
            "--exiv2",
            "exiv2",
            "--out",
        ])
        .arg(&out)
        .arg(&media));

    let recs: Vec<Value> = std::fs::read_to_string(&out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(recs.len(), 7);
    let rec = |name: &str| {
        recs.iter()
            .find(|r| r["path"].as_str().unwrap().ends_with(name))
            .unwrap()
    };
    let status = |name: &str, field: &str| {
        rec(name)["fields"][field]["status"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_default()
    };
    let expect = |name: &str, fields: &[&str], want: &str| {
        for f in fields {
            assert_eq!(
                status(name, f),
                want,
                "{name} {f}: {}",
                rec(name)["fields"][f]
            );
        }
    };

    expect(
        "plain.mp4",
        &[
            "create_time",
            "width",
            "height",
            "video_codec",
            "frame_count",
            "vfr",
            "audio_sample_rate",
            "audio_channels",
            "rotation_cw",
        ],
        "match",
    );
    // tapelib-mp4: start timecode (tmcd) and location (©xyz).
    expect("plain.mp4", &["timecode", "gps_lat", "gps_lon"], "match");
    assert_eq!(
        rec("plain.mp4")["fields"]["timecode"]["native"]["tapelib-mp4"],
        "01:02:03:04"
    );
    // tapelib-xmp: XMP in a JPEG without EXIF, and in a sidecar.
    for name in ["xmp.jpg", "shot.xmp"] {
        expect(
            name,
            &["create_time", "make", "model", "gps_lat", "gps_lon"],
            "match",
        );
        assert_eq!(
            rec(name)["fields"]["make"]["native"]["tapelib-xmp"],
            "XmpCam"
        );
    }
    // The external exiv2 fallback (run because of `--exiv2`) agrees on the EXIF photo.
    for (f, v) in [("make", "TestCam"), ("model", "X1")] {
        assert_eq!(rec("photo.jpg")["fields"][f]["native"]["exiv2"], v, "{f}");
    }
    assert_eq!(
        rec("photo.jpg")["fields"]["gps_lat"]["native"]["exiv2"],
        48.1
    );
    expect("rotated.mp4", &["rotation_cw"], "match");
    assert_eq!(
        rec("rotated.mp4")["fields"]["rotation_cw"]["oracle"]["ffprobe"],
        270.0
    );
    expect("vfr.mp4", &["vfr", "frame_count"], "match");
    assert_eq!(rec("vfr.mp4")["fields"]["vfr"]["native"]["gstreamer"], true);
    expect(
        "rec.wav",
        &[
            "bwf_origination",
            "bwf_time_reference",
            "bwf_originator",
            "audio_sample_rate",
            "audio_channels",
            "duration_s",
        ],
        "match",
    );
    for (f, v) in [
        ("ixml_project", "Doc"),
        ("ixml_scene", "12A"),
        ("ixml_take", "3"),
    ] {
        assert_eq!(
            rec("rec.wav")["fields"][f]["native"]["tapelib-bwf"],
            v,
            "{f}"
        );
    }
    expect(
        "photo.jpg",
        &[
            "create_time",
            "make",
            "model",
            "width",
            "height",
            "rotation_cw",
            "gps_lat",
            "gps_lon",
        ],
        "match",
    );

    let report = Command::new(env!("CARGO_BIN_EXE_tapelib-matrix"))
        .arg("report")
        .arg(&out)
        .output()
        .unwrap();
    assert!(report.status.success());
    let md = String::from_utf8(report.stdout).unwrap();
    assert!(md.contains("| field | fixture |"), "{md}");
    assert!(md.contains("| `bwf_time_reference` | ✅ 1/1 |"), "{md}");

    // The output file is never overwritten.
    let again = Command::new(env!("CARGO_BIN_EXE_tapelib-matrix"))
        .args(["probe", "--label", "x", "--out"])
        .arg(&out)
        .arg(&media)
        .output()
        .unwrap();
    assert!(!again.status.success());
}
