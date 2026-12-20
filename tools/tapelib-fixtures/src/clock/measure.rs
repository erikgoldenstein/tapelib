//! `tapelib-fixtures clock measure`: decode the clock QR in photos and videos of the clock
//! page and compare it with the time the device wrote into the file.
//!
//! This is an evidence tool, so it uses the oracles: exiftool for the device's time tags and
//! ffmpeg/ffprobe to decode video frames (PLAN.md Invariant 14 allows them outside the runtime).
//! QR decoding is native.
//!
//! The device time is reported raw and under each interpretation (its own UTC offset if it
//! wrote one, as UTC, as wall time in the zone the device was set to), because which one is
//! right is exactly what the evidence must show per device.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde::Serialize;
use serde_json::{Map, Value};

use super::{SLOT_MS, decode_gray};

const MAX_DECODE_WIDTH: u32 = 1280;

/// Time tags, most specific first, that carry the capture time of the first frame/exposure.
const IMAGE_TAGS: &[&str] = &[
    "Composite:SubSecDateTimeOriginal",
    "ExifIFD:DateTimeOriginal",
    "XMP-exif:DateTimeOriginal",
    "Composite:SubSecCreateDate",
    "ExifIFD:CreateDate",
];
const VIDEO_TAGS: &[&str] = &[
    "Keys:CreationDate",
    "UserData:DateTimeOriginal",
    "XML:CreationDateValue",
    "QuickTime:CreationDate",
    "QuickTime:CreateDate",
    "QuickTime:MediaCreateDate",
    "QuickTime:TrackCreateDate",
];

#[derive(Debug, Clone)]
pub struct Options {
    pub files: Vec<PathBuf>,
    /// IANA zone the device's clock was set to (as noted when taking the evidence).
    pub tz: Option<String>,
    /// Use this exiftool tag (e.g. `QuickTime:CreateDate`) instead of the preference list.
    pub tag: Option<String>,
    /// Seconds of video to decode from the start.
    pub seconds: f64,
}

#[derive(Debug, Serialize)]
pub struct QrEvidence {
    /// Frames (or 1 for a photo) in which a clock QR was decoded.
    pub decoded: usize,
    pub frames_examined: usize,
    /// True UTC time of the first frame / the exposure, from the QR.
    pub true_time_utc: String,
    pub true_time_unix_ms: i64,
    /// Spread of the per-frame estimates (video), ms: display and decode jitter.
    pub spread_ms: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct DeviceTime {
    pub tag: String,
    pub raw: String,
    /// UTC offset the device wrote with the time, if any.
    pub written_offset: Option<String>,
}

/// Device time minus true time, seconds. Positive: the device clock is ahead.
#[derive(Debug, Serialize, Default)]
pub struct Offsets {
    pub using_written_offset: Option<f64>,
    pub as_utc: Option<f64>,
    pub as_device_zone: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct Measurement {
    pub file: String,
    pub mime: Option<String>,
    pub duration_s: Option<f64>,
    pub qr: Option<QrEvidence>,
    pub device_time: Option<DeviceTime>,
    pub offset_s: Offsets,
    /// Every time tag exiftool found, raw, for the evidence report.
    pub time_tags: Map<String, Value>,
    pub problems: Vec<String>,
}

/// Parse an EXIF/QuickTime style time: `YYYY:MM:DD HH:MM:SS[.frac][Z|±HH:MM]`.
pub fn parse_device_time(raw: &str) -> Option<(DateTime, Option<i32>)> {
    let raw = raw.trim();
    if raw.len() < 19 || raw.starts_with("0000") {
        return None;
    }
    let (date, rest) = raw.split_at(10);
    let date = date.replace(':', "-");
    let rest = rest.strip_prefix([' ', 'T'])?;
    let (clock, zone) = match rest.find(['+', '-', 'Z']) {
        Some(i) => (&rest[..i], Some(&rest[i..])),
        None => (rest, None),
    };
    let dt: DateTime = format!("{date}T{clock}").parse().ok()?;
    let offset = match zone {
        None => None,
        Some("Z") => Some(0),
        Some(z) => {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let (h, m) = z[1..]
                .split_once(':')
                .unwrap_or((&z[1..3.min(z.len())], "0"));
            Some(sign * (h.parse::<i32>().ok()? * 3600 + m.parse::<i32>().ok()? * 60))
        }
    };
    Some((dt, offset))
}

#[allow(clippy::cast_precision_loss)]
fn seconds_between(device: Timestamp, truth_ms: i64) -> f64 {
    (device.as_millisecond() - truth_ms) as f64 / 1000.0
}

fn exiftool(file: &Path) -> Result<Map<String, Value>> {
    let out = Command::new("exiftool")
        .args([
            "-j",
            "-G1",
            "-a",
            "-s",
            "-time:all",
            "-MIMEType",
            "-Duration#",
        ])
        .arg(file)
        .output()
        .context("run exiftool (inside `nix develop`)")?;
    if !out.status.success() {
        bail!(
            "exiftool failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut arr: Vec<Map<String, Value>> = serde_json::from_slice(&out.stdout)?;
    arr.pop().context("exiftool returned nothing")
}

fn decode_image(file: &Path) -> Result<Vec<i64>> {
    let img = image::open(file).with_context(|| format!("decode {}", file.display()))?;
    let mut gray = img.to_luma8();
    let mut found = decode_gray(gray.width() as usize, gray.height() as usize, gray.as_raw());
    if found.is_empty() && gray.width() > MAX_DECODE_WIDTH {
        // Large sensor images: moiré and noise can defeat the detector at full size.
        let h = gray.height() * MAX_DECODE_WIDTH / gray.width();
        gray = image::imageops::resize(&gray, MAX_DECODE_WIDTH, h, image::imageops::Triangle);
        found = decode_gray(gray.width() as usize, gray.height() as usize, gray.as_raw());
    }
    Ok(found)
}

/// Decode the first `seconds` of a video's first video stream; return (pts seconds, QR ms)
/// for every frame with a clock QR, and the number of frames examined.
#[allow(clippy::many_single_char_names)]
fn decode_video(file: &Path, seconds: f64) -> Result<(Vec<(f64, i64)>, usize)> {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
        ])
        .args(["-of", "json"])
        .arg(file)
        .output()
        .context("run ffprobe")?;
    let v: Value = serde_json::from_slice(&probe.stdout)?;
    let s = &v["streams"][0];
    let (w, h) = (
        u32::try_from(s["width"].as_u64().context("no video width")?)?,
        u32::try_from(s["height"].as_u64().context("no video height")?)?,
    );
    let (ow, oh) = if w > MAX_DECODE_WIDTH {
        (MAX_DECODE_WIDTH, (h * MAX_DECODE_WIDTH / w + 1) & !1)
    } else {
        (w, h)
    };
    let mut child = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "info",
            "-noautorotate",
            "-t",
        ])
        .arg(format!("{seconds}"))
        .arg("-i")
        .arg(file)
        .args(["-map", "0:v:0", "-fps_mode", "passthrough", "-vf"])
        .arg(format!("scale={ow}:{oh},format=gray,showinfo"))
        .args(["-f", "rawvideo", "-pix_fmt", "gray", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run ffmpeg")?;
    let stderr = child.stderr.take().context("ffmpeg stderr")?;
    let pts_reader = std::thread::spawn(move || {
        let mut pts = Vec::new();
        let mut errors = Vec::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("Parsed_showinfo") {
                if let Some(v) = line
                    .split_once("pts_time:")
                    .and_then(|(_, r)| r.split_whitespace().next())
                    .and_then(|t| t.parse::<f64>().ok())
                {
                    pts.push(v);
                }
            } else if line.to_ascii_lowercase().contains("error") {
                errors.push(line);
            }
        }
        (pts, errors)
    });
    let mut stdout = child.stdout.take().context("ffmpeg stdout")?;
    let frame_len = (ow * oh) as usize;
    let mut buf = vec![0u8; frame_len];
    let mut per_frame: Vec<Option<i64>> = Vec::new();
    loop {
        match stdout.read_exact(&mut buf) {
            Ok(()) => {
                let found = decode_gray(ow as usize, oh as usize, &buf);
                per_frame.push(found.first().copied());
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
    }
    let status = child.wait()?;
    let (pts, errors) = pts_reader.join().expect("stderr reader panicked");
    if !status.success() {
        bail!("ffmpeg failed: {}", errors.join("; "));
    }
    if pts.len() != per_frame.len() {
        bail!(
            "ffmpeg gave {} frames but {} timestamps",
            per_frame.len(),
            pts.len()
        );
    }
    let examined = per_frame.len();
    let hits = pts
        .into_iter()
        .zip(per_frame)
        .filter_map(|(p, q)| q.map(|q| (p, q)))
        .collect();
    Ok((hits, examined))
}

fn timestamp_utc(ms: i64) -> String {
    Timestamp::from_millisecond(ms).map_or_else(|_| ms.to_string(), |t| t.to_string())
}

/// Estimates (sorted, unix ms) of the true time of the exposure (photo) or of the first frame
/// (video, one per frame with a QR: QR slot centre minus the frame's offset), and the number
/// of frames examined.
#[allow(clippy::cast_possible_truncation)]
fn true_time_estimates(file: &Path, is_video: bool, seconds: f64) -> Result<(Vec<i64>, usize)> {
    if is_video {
        let (hits, examined) = decode_video(file, seconds)?;
        let mut starts: Vec<i64> = hits
            .iter()
            .map(|(pts, q)| q + SLOT_MS / 2 - (pts * 1000.0).round() as i64)
            .collect();
        starts.sort_unstable();
        Ok((starts, examined))
    } else {
        let found = decode_image(file)?;
        Ok((found.into_iter().map(|q| q + SLOT_MS / 2).collect(), 1))
    }
}

fn measure_one(file: &Path, opts: &Options, device_zone: Option<&TimeZone>) -> Measurement {
    let mut m = Measurement {
        file: file.display().to_string(),
        mime: None,
        duration_s: None,
        qr: None,
        device_time: None,
        offset_s: Offsets::default(),
        time_tags: Map::new(),
        problems: Vec::new(),
    };
    let tags = match exiftool(file) {
        Ok(t) => t,
        Err(e) => {
            m.problems.push(format!("{e:#}"));
            return m;
        }
    };
    m.mime = tags
        .get("File:MIMEType")
        .and_then(Value::as_str)
        .map(str::to_owned);
    m.duration_s = tags
        .iter()
        .find(|(k, _)| k.ends_with(":Duration"))
        .and_then(|(_, v)| v.as_f64());
    m.time_tags = tags
        .iter()
        .filter(|(k, _)| !k.starts_with("System:") && k.as_str() != "SourceFile")
        .filter(|(k, _)| k.contains("Date") || k.contains("Time") || k.contains("Offset"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let is_video = m.mime.as_deref().is_some_and(|t| t.starts_with("video/"));

    match true_time_estimates(file, is_video, opts.seconds) {
        Ok((estimates, examined)) if !estimates.is_empty() => {
            if !is_video && estimates.len() > 1 {
                m.problems
                    .push(format!("{} clock QRs in one photo", estimates.len()));
            }
            let median = estimates[estimates.len() / 2];
            m.qr = Some(QrEvidence {
                decoded: estimates.len(),
                frames_examined: examined,
                true_time_utc: timestamp_utc(median),
                true_time_unix_ms: median,
                spread_ms: is_video.then(|| estimates[estimates.len() - 1] - estimates[0]),
            });
        }
        Ok((_, examined)) => m
            .problems
            .push(format!("no clock QR found in {examined} frame(s)")),
        Err(e) => m.problems.push(format!("{e:#}")),
    }

    // Device time.
    let order: Vec<&str> = match &opts.tag {
        Some(t) => vec![t.as_str()],
        None if is_video => VIDEO_TAGS.to_vec(),
        None => IMAGE_TAGS.to_vec(),
    };
    let found = order.iter().find_map(|tag| {
        let raw = tags.get(*tag)?.as_str()?;
        let parsed = parse_device_time(raw)?;
        Some(((*tag).to_owned(), raw.to_owned(), parsed))
    });
    let Some((tag, raw, (civil, written))) = found else {
        m.problems.push("no usable capture-time tag".to_owned());
        return m;
    };
    m.device_time = Some(DeviceTime {
        tag,
        raw,
        written_offset: written.map(|s| format!("{:+03}:{:02}", s / 3600, (s.abs() % 3600) / 60)),
    });
    let Some(truth) = m.qr.as_ref().map(|q| q.true_time_unix_ms) else {
        return m;
    };
    let as_utc = TimeZone::UTC.to_timestamp(civil).ok();
    if let (Some(off), Some(ts)) = (written, as_utc) {
        m.offset_s.using_written_offset = Some(seconds_between(ts - off.seconds(), truth));
    }
    m.offset_s.as_utc = as_utc.map(|ts| seconds_between(ts, truth));
    // A wall time inside a DST fold is ambiguous; `to_timestamp` takes the earlier instant.
    m.offset_s.as_device_zone = device_zone
        .and_then(|tz| tz.to_timestamp(civil).ok())
        .map(|ts| seconds_between(ts, truth));
    m
}

pub fn run(opts: &Options) -> Result<Vec<Measurement>> {
    let zone = match &opts.tz {
        Some(name) => {
            Some(TimeZone::get(name).with_context(|| format!("unknown time zone {name}"))?)
        }
        None => None,
    };
    Ok(opts
        .files
        .iter()
        .map(|f| measure_one(f, opts, zone.as_ref()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_time_formats() {
        let (dt, off) = parse_device_time("2026:12:05 15:20:01").unwrap();
        assert_eq!(dt.to_string(), "2026-12-05T15:20:01");
        assert_eq!(off, None);
        let (dt, off) = parse_device_time("2026:12:05 15:20:01.23+01:00").unwrap();
        assert_eq!(dt.to_string(), "2026-12-05T15:20:01.23");
        assert_eq!(off, Some(3600));
        assert_eq!(
            parse_device_time("2026:07:01 08:00:00-04:30").unwrap().1,
            Some(-16_200)
        );
        assert_eq!(
            parse_device_time("2026:07:01 08:00:00Z").unwrap().1,
            Some(0)
        );
        assert!(parse_device_time("0000:00:00 00:00:00").is_none());
        assert!(parse_device_time("garbage").is_none());
    }
}
