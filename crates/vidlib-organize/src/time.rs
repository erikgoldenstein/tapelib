//! Raw times with source and confidence, clock periods, corrected times (PLAN "Time model").

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::FileFact;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// Embedded metadata (QuickTime/EXIF/BWF).
    Metadata,
    /// A date-time pattern in the file name.
    Filename,
    /// File modification time on the carrier.
    Mtime,
}

/// Ordered worst → best.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    /// Only the ingest time: recorded no later than this.
    UpperBound,
    /// Filename or mtime, or metadata the ingest time contradicts.
    Inferred,
    /// Metadata, device clock not measured.
    Metadata,
    /// Metadata corrected through a measured clock period.
    Measured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawTime {
    /// Wall-clock digits as the device wrote them.
    pub civil: DateTime,
    /// Minutes east of UTC if the source states it.
    pub offset_min: Option<i32>,
    pub source: Source,
}

/// A device clock's error over a validity range (measured with the QR clock, GPS, or entered).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockPeriod {
    pub device: String,
    /// Device wall-clock range (inclusive start, exclusive end) the period covers.
    pub from: DateTime,
    pub to: Option<DateTime>,
    /// True time = device time − offset (device ahead → positive).
    pub offset: SignedDuration,
    /// IANA zone the device clock was set to.
    pub tz: String,
    /// `qr`, `gps`, `user`, …
    pub source: String,
}

fn civil_of(digits: &str) -> Option<DateTime> {
    digits.parse().ok()
}

/// `YYYYMMDD[_-T]HHMMSS` or `YYYY-MM-DD[ _T]HH[.:-]MM[.:-]SS` anywhere in the name.
fn from_filename(path: &str) -> Option<DateTime> {
    let name = path.rsplit('/').next()?;
    let digits: Vec<(usize, u8)> = name
        .bytes()
        .enumerate()
        .filter(|(_, c)| c.is_ascii_digit())
        .collect();
    // Try every window of 14 digits whose separators are at most one char each.
    for w in digits.windows(14) {
        let span = w[13].0 - w[0].0;
        if span > 19 {
            continue;
        }
        let s: String = w.iter().map(|(_, c)| *c as char).collect();
        let f = format!(
            "{}-{}-{}T{}:{}:{}",
            &s[0..4],
            &s[4..6],
            &s[6..8],
            &s[8..10],
            &s[10..12],
            &s[12..14]
        );
        if let Ok(dt) = f.parse::<DateTime>()
            && (1990..=2100).contains(&dt.year())
        {
            return Some(dt);
        }
    }
    None
}

/// The best raw time a file offers.
#[must_use]
pub fn raw_time(f: &FileFact) -> Option<RawTime> {
    if let Some(t) = f.probe.as_ref().and_then(|p| p.create_time())
        && let Some(civil) = civil_of(&t.digits)
    {
        return Some(RawTime {
            civil,
            offset_min: t.offset_min,
            source: Source::Metadata,
        });
    }
    if let Some(civil) = from_filename(&f.path) {
        return Some(RawTime {
            civil,
            offset_min: None,
            source: Source::Filename,
        });
    }
    // FAT and exFAT store local wall-clock time; the kernel reports it as if UTC.
    let ns = f.mtime_ns?;
    let ts = Timestamp::from_nanosecond(ns).ok()?;
    Some(RawTime {
        civil: TimeZone::UTC.to_datetime(ts),
        offset_min: None,
        source: Source::Mtime,
    })
}

/// Corrected time and its confidence.
#[must_use]
pub fn corrected(
    raw: Option<&RawTime>,
    device: Option<&str>,
    periods: &[ClockPeriod],
    ingested_at: Timestamp,
    default_tz: &str,
) -> (Option<Timestamp>, Confidence) {
    let Some(raw) = raw else {
        return (Some(ingested_at), Confidence::UpperBound);
    };
    let period = device.and_then(|d| {
        periods
            .iter()
            .find(|p| p.device == d && raw.civil >= p.from && p.to.is_none_or(|t| raw.civil < t))
    });
    let instant = match (raw.offset_min, period) {
        (Some(off), _) => TimeZone::fixed(
            jiff::tz::Offset::from_seconds(off * 60).unwrap_or(jiff::tz::Offset::UTC),
        )
        .to_ambiguous_timestamp(raw.civil)
        .compatible()
        .ok(),
        (None, Some(p)) => TimeZone::get(&p.tz)
            .ok()
            .and_then(|tz| tz.to_ambiguous_timestamp(raw.civil).compatible().ok()),
        (None, None) => TimeZone::get(default_tz)
            .ok()
            .and_then(|tz| tz.to_ambiguous_timestamp(raw.civil).compatible().ok()),
    };
    let Some(mut t) = instant else {
        return (Some(ingested_at), Confidence::UpperBound);
    };
    let mut conf = match raw.source {
        Source::Metadata => Confidence::Metadata,
        Source::Filename | Source::Mtime => Confidence::Inferred,
    };
    if let Some(p) = period {
        t -= p.offset;
        if raw.source == Source::Metadata {
            conf = Confidence::Measured;
        }
    }
    if t > ingested_at {
        // Recorded after it was copied: the clock is wrong; only the bound is certain.
        return (Some(ingested_at), Confidence::UpperBound);
    }
    (Some(t), conf)
}
