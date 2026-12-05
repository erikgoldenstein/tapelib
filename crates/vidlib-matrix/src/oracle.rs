//! Oracles: exiftool, ffprobe and `MediaInfo`, mapped onto the same fields as the native readers.
//! External tools are allowed here because this is an evidence tool (PLAN.md Invariant 14).

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::field::{
    Fields, Val, codec_family, exif_orientation, frame_stats, iso6709, parse_time, text,
};

fn run_json(cmd: &mut Command) -> Result<Value> {
    let out = cmd.output().with_context(|| format!("running {cmd:?}"))?;
    if !out.status.success() {
        bail!(
            "{cmd:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    serde_json::from_slice(&out.stdout).with_context(|| format!("parsing output of {cmd:?}"))
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn put_num(out: &mut Fields, field: &str, v: Option<&Value>) {
    if let Some(n) = v.and_then(num) {
        out.insert(field.into(), Val::Num(n));
    }
}

fn put_text(out: &mut Fields, field: &str, v: Option<&Value>) {
    if let Some(t) = v.and_then(Value::as_str).and_then(text) {
        out.insert(field.into(), t);
    }
}

/// exiftool's view, plus the file's MIME type (used to tell images from media).
#[allow(clippy::too_many_lines)] // one linear mapping table per oracle
pub fn exiftool(path: &Path) -> Result<(Fields, Option<String>)> {
    let j = run_json(
        Command::new("exiftool")
            .args(["-j", "-n", "-G1", "-a"])
            .arg(path),
    )?;
    let j = j.get(0).cloned().unwrap_or_default();
    let g = |k: &str| j.get(k);
    let mime = g("File:MIMEType")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let is_image = mime.as_deref().is_some_and(|m| m.starts_with("image/"));
    let mut out = Fields::new();

    // Times: EXIF for images (with OffsetTimeOriginal), QuickTime CreateDate (UTC by spec).
    if let Some(s) = g("ExifIFD:DateTimeOriginal").and_then(Value::as_str) {
        let off = g("ExifIFD:OffsetTimeOriginal")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(t) = parse_time(&format!("{s}{off}"), false) {
            out.insert("create_time".into(), Val::Time(t));
        }
    } else if let Some(t) = g("QuickTime:CreateDate")
        .and_then(Value::as_str)
        .and_then(|s| parse_time(s, true))
    {
        out.insert("create_time".into(), Val::Time(t));
    } else if let Some(t) = [
        "XMP-exif:DateTimeOriginal",
        "XMP-photoshop:DateCreated",
        "XMP-xmp:CreateDate",
    ]
    .iter()
    .find_map(|k| parse_time(g(k)?.as_str()?, false))
    {
        out.insert("create_time".into(), Val::Time(t));
    }
    let first =
        |suffix: &str, groups: &[&str]| groups.iter().find_map(|gr| g(&format!("{gr}:{suffix}")));
    put_text(
        &mut out,
        "make",
        first(
            "Make",
            &[
                "IFD0",
                "Keys",
                "UserData",
                "ItemList",
                "QuickTime",
                "XMP-tiff",
            ],
        ),
    );
    put_text(
        &mut out,
        "model",
        first(
            "Model",
            &[
                "IFD0",
                "Keys",
                "UserData",
                "ItemList",
                "QuickTime",
                "XMP-tiff",
            ],
        ),
    );

    // QuickTime tracks: find the video and the sound track by handler type.
    let track = |handler: &str| {
        (1..=32)
            .map(|n| format!("Track{n}"))
            .find(|t| g(&format!("{t}:HandlerType")).and_then(Value::as_str) == Some(handler))
    };
    if is_image {
        put_num(
            &mut out,
            "width",
            first("ImageWidth", &["File", "QuickTime", "PNG"]),
        );
        put_num(
            &mut out,
            "height",
            first("ImageHeight", &["File", "QuickTime", "PNG"]),
        );
        if let Some(v) = g("IFD0:Orientation")
            .or_else(|| g("XMP-tiff:Orientation"))
            .and_then(Value::as_u64)
            .and_then(exif_orientation)
        {
            out.insert("rotation_cw".into(), v);
        }
    } else {
        put_num(
            &mut out,
            "duration_s",
            g("Composite:Duration").or_else(|| g("QuickTime:Duration")),
        );
        if let Some(t) = track("vide") {
            put_num(&mut out, "width", g(&format!("{t}:ImageWidth")));
            put_num(&mut out, "height", g(&format!("{t}:ImageHeight")));
            put_num(&mut out, "frame_rate", g(&format!("{t}:VideoFrameRate")));
            if let Some(c) = g(&format!("{t}:CompressorID"))
                .and_then(Value::as_str)
                .and_then(codec_family)
            {
                out.insert("video_codec".into(), Val::Text(c.into()));
            }
            put_num(&mut out, "rotation_cw", g("Composite:Rotation"));
        }
        if let Some(t) = track("soun") {
            put_num(
                &mut out,
                "audio_sample_rate",
                g(&format!("{t}:AudioSampleRate")),
            );
            put_num(&mut out, "audio_channels", g(&format!("{t}:AudioChannels")));
        }
        put_num(&mut out, "audio_sample_rate", g("RIFF:SampleRate"));
        put_num(&mut out, "audio_channels", g("RIFF:NumChannels"));
    }
    put_num(
        &mut out,
        "gps_lat",
        g("Composite:GPSLatitude").or_else(|| g("XMP-exif:GPSLatitude")),
    );
    put_num(
        &mut out,
        "gps_lon",
        g("Composite:GPSLongitude").or_else(|| g("XMP-exif:GPSLongitude")),
    );

    // BWF bext (exiftool's RIFF group) and iXML (XML group).
    if let Some(t) = g("RIFF:DateTimeOriginal")
        .and_then(Value::as_str)
        .and_then(|s| parse_time(s, false))
    {
        out.insert("bwf_origination".into(), Val::Time(t));
    }
    put_num(&mut out, "bwf_time_reference", g("RIFF:TimeReference"));
    put_text(&mut out, "bwf_originator", g("RIFF:Originator"));
    for (k, f) in [
        ("Project", "ixml_project"),
        ("Scene", "ixml_scene"),
        ("Take", "ixml_take"),
        ("Tape", "ixml_tape"),
    ] {
        put_text(&mut out, f, g(&format!("XML:{k}")));
    }
    Ok((out, mime))
}

pub fn ffprobe(path: &Path, is_image: bool) -> Result<Fields> {
    let j = run_json(
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_format",
                "-show_streams",
                "-of",
                "json",
            ])
            .arg(path),
    )?;
    let mut out = Fields::new();
    let fmt = &j["format"];
    let tags = &fmt["tags"];
    let wav = fmt["format_name"].as_str() == Some("wav");
    if wav {
        // The wav demuxer maps bext to date / creation_time (time only) / time_reference / encoded_by.
        if let (Some(d), Some(t)) = (tags["date"].as_str(), tags["creation_time"].as_str())
            && let Some(tv) = parse_time(&format!("{d} {t}"), false)
        {
            out.insert("bwf_origination".into(), Val::Time(tv));
        }
        put_num(&mut out, "bwf_time_reference", tags.get("time_reference"));
        put_text(&mut out, "bwf_originator", tags.get("encoded_by"));
    } else if let Some(t) = tags["creation_time"]
        .as_str()
        .and_then(|s| parse_time(s, false))
    {
        out.insert("create_time".into(), Val::Time(t));
    }
    put_text(
        &mut out,
        "make",
        tags.get("com.apple.quicktime.make")
            .or_else(|| tags.get("make")),
    );
    put_text(
        &mut out,
        "model",
        tags.get("com.apple.quicktime.model")
            .or_else(|| tags.get("model")),
    );
    if let Some((lat, lon)) = tags
        .get("com.apple.quicktime.location.ISO6709")
        .or_else(|| tags.get("location"))
        .and_then(Value::as_str)
        .and_then(iso6709)
    {
        out.insert("gps_lat".into(), Val::Num(lat));
        out.insert("gps_lon".into(), Val::Num(lon));
    }
    if !is_image {
        put_num(&mut out, "duration_s", fmt.get("duration"));
    }
    let streams = j["streams"].as_array().cloned().unwrap_or_default();
    let video = streams.iter().find(|s| {
        s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64() != Some(1)
    });
    if let Some(v) = video {
        put_num(&mut out, "width", v.get("width"));
        put_num(&mut out, "height", v.get("height"));
        if !is_image {
            if let Some(c) = v["codec_name"].as_str().and_then(codec_family) {
                out.insert("video_codec".into(), Val::Text(c.into()));
            }
            if let Some(r) = v["avg_frame_rate"].as_str().and_then(ratio) {
                out.insert("frame_rate".into(), Val::Num(r));
            }
            // Display-matrix rotation is counter-clockwise; the matrix uses clockwise.
            if let Some(r) = v["side_data_list"]
                .as_array()
                .and_then(|l| l.iter().find_map(|sd| sd.get("rotation").and_then(num)))
            {
                out.insert("rotation_cw".into(), Val::Num((-r).rem_euclid(360.0)));
            }
        }
    }
    let tc = streams
        .iter()
        .find_map(|s| s["tags"]["timecode"].as_str())
        .or_else(|| tags["timecode"].as_str());
    put_text(
        &mut out,
        "timecode",
        tc.map(|s| Value::String(s.into())).as_ref(),
    );
    if let Some(a) = streams.iter().find(|s| s["codec_type"] == "audio") {
        put_num(&mut out, "audio_sample_rate", a.get("sample_rate"));
        put_num(&mut out, "audio_channels", a.get("channels"));
    }
    Ok(out)
}

fn ratio(s: &str) -> Option<f64> {
    let (n, d) = s.split_once('/')?;
    let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
    (n > 0.0 && d > 0.0).then(|| n / d)
}

/// Every packet timestamp of the first video stream (ffprobe's demuxer), same rule as native.
pub fn ffprobe_frames(path: &Path) -> Result<Fields> {
    let j = run_json(
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "V:0",
                "-show_entries",
                "packet=pts_time,dts_time",
            ])
            .args(["-of", "json"])
            .arg(path),
    )?;
    let pts: Vec<i64> = j["packets"]
        .as_array()
        .map(|ps| {
            ps.iter()
                .filter_map(|p| {
                    p.get("pts_time")
                        .or_else(|| p.get("dts_time"))
                        .and_then(num)
                })
                .map(|s| {
                    #[allow(clippy::cast_possible_truncation)]
                    let ns = (s * 1e9).round() as i64;
                    ns
                })
                .collect()
        })
        .unwrap_or_default();
    if pts.is_empty() {
        bail!("no video packets");
    }
    let mut out = Fields::new();
    frame_stats(pts, &mut out);
    Ok(out)
}

pub fn mediainfo(path: &Path) -> Result<Fields> {
    let j = run_json(Command::new("mediainfo").arg("--Output=JSON").arg(path))?;
    let tracks = j["media"]["track"].as_array().cloned().unwrap_or_default();
    let by = |ty: &str| tracks.iter().find(|t| t["@type"] == ty);
    let mut out = Fields::new();
    if let Some(gen_) = by("General") {
        let is_wav = gen_["Format"] == "Wave";
        if let Some(s) = gen_["Encoded_Date"]
            .as_str()
            .or_else(|| gen_["Recorded_Date"].as_str())
        {
            let field = if is_wav {
                "bwf_origination"
            } else {
                "create_time"
            };
            if let Some(t) = parse_time(s, false) {
                out.insert(field.into(), Val::Time(t));
            }
        }
        if is_wav {
            put_text(&mut out, "bwf_originator", gen_.get("Producer"));
        }
        put_num(&mut out, "duration_s", gen_.get("Duration"));
        if let Some((lat, lon)) = gen_["Recorded_Location"].as_str().and_then(iso6709) {
            out.insert("gps_lat".into(), Val::Num(lat));
            out.insert("gps_lon".into(), Val::Num(lon));
        }
    }
    if let Some(img) = by("Image") {
        put_num(&mut out, "width", img.get("Width"));
        put_num(&mut out, "height", img.get("Height"));
        out.remove("duration_s");
    }
    if let Some(v) = by("Video") {
        put_num(&mut out, "width", v.get("Width"));
        put_num(&mut out, "height", v.get("Height"));
        put_num(&mut out, "frame_rate", v.get("FrameRate"));
        put_num(&mut out, "frame_count", v.get("FrameCount"));
        match v["FrameRate_Mode"].as_str() {
            Some("VFR") => drop(out.insert("vfr".into(), Val::Bool(true))),
            Some("CFR") => drop(out.insert("vfr".into(), Val::Bool(false))),
            _ => {}
        }
        if let Some(c) = v["Format"].as_str().and_then(codec_family) {
            out.insert("video_codec".into(), Val::Text(c.into()));
        }
    }
    if let Some(a) = by("Audio") {
        put_num(&mut out, "audio_sample_rate", a.get("SamplingRate"));
        put_num(&mut out, "audio_channels", a.get("Channels"));
    }
    if let Some(tc) = tracks
        .iter()
        .find_map(|t| t["TimeCode_FirstFrame"].as_str())
    {
        out.insert("timecode".into(), Val::Text(tc.into()));
    }
    Ok(out)
}
