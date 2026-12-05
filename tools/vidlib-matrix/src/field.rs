#![allow(clippy::many_single_char_names)] // y, mo, d, h, mi, s: date parts
//! Normalized field values and how two of them are compared.
//!
//! Every reader (native or oracle) maps what it finds onto the same small set of fields, in
//! the same units and conventions, so values can be compared across readers:
//! times as written digits plus an optional UTC offset, rotation clockwise in degrees, codecs
//! as short family names, durations in seconds.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The fields the matrix compares. The names are the JSON keys and the report rows.
pub const FIELDS: &[&str] = &[
    "create_time",
    "make",
    "model",
    "duration_s",
    "width",
    "height",
    "video_codec",
    "frame_rate",
    "frame_count",
    "vfr",
    "rotation_cw",
    "timecode",
    "audio_sample_rate",
    "audio_channels",
    "gps_lat",
    "gps_lon",
    "bwf_origination",
    "bwf_time_reference",
    "bwf_originator",
    "ixml_project",
    "ixml_scene",
    "ixml_take",
    "ixml_tape",
];

pub type Fields = BTreeMap<String, Val>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Val {
    Bool(bool),
    Num(f64),
    Time(TimeVal),
    Text(String),
}

/// A timestamp as the file states it: the written wall-clock digits and, if the file says so,
/// the UTC offset those digits are in. Sub-second digits are dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeVal {
    /// `YYYY-MM-DDTHH:MM:SS`
    pub digits: String,
    /// Minutes east of UTC, if the source carries an offset (or is UTC by specification).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_min: Option<i32>,
}

impl TimeVal {
    /// Seconds since the epoch, if the offset is known.
    fn instant(&self) -> Option<i64> {
        let off = self.offset_min?;
        Some(naive_seconds(&self.digits)? - i64::from(off) * 60)
    }
}

/// Parse the timestamp forms the readers produce: `YYYY:MM:DD HH:MM:SS`, ISO 8601 with `T`,
/// optional fraction, then `Z`, `±HH:MM`, `±HHMM` or ` UTC`. `utc` declares a naive value to
/// be UTC (`QuickTime` `CreateDate` is UTC by specification). Zero dates count as absent.
#[must_use]
pub fn parse_time(s: &str, utc: bool) -> Option<TimeVal> {
    let s = s.trim().trim_end_matches('\0');
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let t = s.get(r)?;
        if t.bytes().all(|c| c.is_ascii_digit()) {
            t.parse().ok()
        } else {
            None
        }
    };
    let (y, mo, d, h, mi, se) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    if y == 0 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let rest = rest.trim();
    let offset_min = if rest.is_empty() {
        utc.then_some(0)
    } else if rest == "Z" || rest.eq_ignore_ascii_case("UTC") {
        Some(0)
    } else {
        let sign = match rest.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let r = rest[1..].replace(':', "");
        if r.len() != 4 || !r.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let hh: i32 = r[..2].parse().ok()?;
        let mm: i32 = r[2..].parse().ok()?;
        Some(sign * (hh * 60 + mm))
    };
    Some(TimeVal {
        digits: format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{se:02}"),
        offset_min,
    })
}

/// A UTC timestamp from seconds since the Unix epoch.
#[must_use]
pub fn unix_time(secs: i64) -> TimeVal {
    // Civil from days (Howard Hinnant), the inverse of `naive_seconds`.
    let (days, s) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    TimeVal {
        digits: format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
            s / 3600,
            s / 60 % 60,
            s % 60
        ),
        offset_min: Some(0),
    }
}

fn naive_seconds(digits: &str) -> Option<i64> {
    let n = |r: std::ops::Range<usize>| digits.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    // Days from civil (Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + n(11..13)? * 3600 + n(14..16)? * 60 + n(17..19)?)
}

/// How a native value compares with one oracle value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cmp {
    Differs,
    /// Equal only in part: same wall-clock digits but one side lost the UTC offset.
    Weak,
    Equal,
}

#[must_use]
pub fn compare(field: &str, a: &Val, b: &Val) -> Cmp {
    match (a, b) {
        (Val::Time(x), Val::Time(y)) => match (x.instant(), y.instant()) {
            (Some(i), Some(j)) => eq((i - j).abs() <= 1),
            (None, None) => eq(x.digits == y.digits),
            _ if x.digits == y.digits => Cmp::Weak,
            _ => Cmp::Differs,
        },
        (Val::Num(x), Val::Num(y)) => {
            let tol = match field {
                "duration_s" => 0.05,
                "frame_rate" => 1e-3 * x.abs().max(y.abs()),
                "gps_lat" | "gps_lon" => 1e-4,
                _ => 0.0,
            };
            eq((x - y).abs() <= tol)
        }
        (Val::Text(x), Val::Text(y)) => eq(x.trim() == y.trim()),
        (Val::Bool(x), Val::Bool(y)) => eq(x == y),
        _ => Cmp::Differs,
    }
}

fn eq(b: bool) -> Cmp {
    if b { Cmp::Equal } else { Cmp::Differs }
}

/// Text value, trimmed of padding (NULs, spaces); empty counts as absent.
pub fn text(s: &str) -> Option<Val> {
    let t = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!t.is_empty()).then(|| Val::Text(t.to_owned()))
}

/// Codec family names shared by all readers.
#[must_use]
pub fn codec_family(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    Some(match n.as_str() {
        "h264" | "avc" | "avc1" | "avc3" | "video/x-h264" => "h264",
        "hevc" | "h265" | "hvc1" | "hev1" | "video/x-h265" => "hevc",
        "prores" | "apch" | "apcn" | "apcs" | "apco" | "ap4h" | "ap4x" | "video/x-prores" => {
            "prores"
        }
        "mjpeg" | "jpeg" | "mjpa" | "mjpb" | "image/jpeg" => "mjpeg",
        "av1" | "av01" | "video/x-av1" => "av1",
        "vp9" | "vp09" | "video/x-vp9" => "vp9",
        "dnxhd" | "vc-3" | "avdn" | "avdh" | "video/x-dnxhd" => "dnxhd",
        "mpeg2video" | "mpeg video" | "mpeg-2 video" => "mpeg2",
        _ => return None,
    })
}

/// EXIF orientation (1–8) to clockwise rotation; mirrored orientations become text.
#[must_use]
pub fn exif_orientation(o: u64) -> Option<Val> {
    Some(match o {
        1 => Val::Num(0.0),
        6 => Val::Num(90.0),
        3 => Val::Num(180.0),
        8 => Val::Num(270.0),
        2 | 4 | 5 | 7 => Val::Text(format!("exif-mirrored-{o}")),
        _ => return None,
    })
}

/// ISO 6709 location (`+52.5200+013.4050/`, possibly with altitude) to latitude, longitude.
#[must_use]
pub fn iso6709(s: &str) -> Option<(f64, f64)> {
    let s = s.trim().trim_end_matches('/');
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, c) in s.char_indices().skip(1) {
        if c == '+' || c == '-' {
            parts.push(&s[start..i]);
            start = i;
        }
    }
    parts.push(&s[start..]);
    if parts.len() < 2 {
        return None;
    }
    Some((parts[0].parse().ok()?, parts[1].parse().ok()?))
}

/// Frame statistics from presentation timestamps (nanoseconds, any order): frame count and
/// whether the frame interval varies. Used identically on native and oracle timestamps so the
/// comparison is about the parsers, not the rule.
pub fn frame_stats(mut pts: Vec<i64>, out: &mut Fields) {
    pts.sort_unstable();
    pts.dedup();
    #[allow(clippy::cast_precision_loss)]
    out.insert("frame_count".into(), Val::Num(pts.len() as f64));
    if pts.len() < 3 {
        return;
    }
    let mut deltas: Vec<i64> = pts.windows(2).map(|w| w[1] - w[0]).collect();
    deltas.sort_unstable();
    let median = deltas[deltas.len() / 2];
    // Timescale rounding (e.g. 29.97 fps in a 1 ms timescale: 33/34 ms) is not variability.
    let tol = (median / 10).max(1_000_000);
    let vfr = deltas.iter().any(|d| (d - median).abs() > tol);
    out.insert("vfr".into(), Val::Bool(vfr));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        let a = parse_time("2024:05:01 12:00:00+02:00", false).unwrap();
        let b = parse_time("2024-05-01T10:00:00.000000Z", false).unwrap();
        let c = parse_time("2024-05-01 12:00:00", false).unwrap();
        assert_eq!(
            compare("t", &Val::Time(a.clone()), &Val::Time(b)),
            Cmp::Equal
        );
        assert_eq!(compare("t", &Val::Time(a), &Val::Time(c)), Cmp::Weak);
        assert!(parse_time("0000:00:00 00:00:00", true).is_none());
        let utc = parse_time("2024-05-01 10:20:30 UTC", false).unwrap();
        assert_eq!(utc.offset_min, Some(0));
        let p = parse_time("2024-05-01T12:00:00+0200", false).unwrap();
        assert_eq!(p.offset_min, Some(120));
        let u = unix_time(1_714_558_830);
        assert_eq!(u.digits, "2024-05-01T10:20:30");
        assert_eq!(u.instant(), Some(1_714_558_830));
        assert_eq!(unix_time(951_782_400).digits, "2000-02-29T00:00:00");
    }

    #[test]
    fn locations() {
        assert_eq!(iso6709("+52.5200+013.4050/"), Some((52.52, 13.405)));
        assert_eq!(
            iso6709("-33.8688+151.2093+012.000/"),
            Some((-33.8688, 151.2093))
        );
    }

    #[test]
    fn vfr_rule() {
        let mut f = Fields::new();
        // 29.97 fps in a millisecond timescale: CFR.
        frame_stats(
            (0..100)
                .map(|i| i * 1_000_000_000 / 2997 * 100 / 1_000_000 * 1_000_000)
                .collect(),
            &mut f,
        );
        assert_eq!(f["vfr"], Val::Bool(false));
        let mut g = Fields::new();
        let mut pts: Vec<i64> = (0..30).map(|i| i * 33_333_333).collect();
        pts.extend((0..15).map(|i| 1_000_000_000 + i * 66_666_666));
        frame_stats(pts, &mut g);
        assert_eq!(g["vfr"], Val::Bool(true));
        assert_eq!(g["frame_count"], Val::Num(45.0));
    }
}
