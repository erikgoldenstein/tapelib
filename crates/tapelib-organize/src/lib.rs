//! The organizer: facts in, groupings out. Nothing here touches bytes or the journal; it is
//! re-run over the facts whenever they change (a seal, an import, a new clock period, a newer
//! rule version), and user corrections are separate, journaled decisions applied on top.
//!
//! - **Clips** are grouped within one ingest manifest only (a path is unique within one read of
//!   one carrier), so names recycled after a format can never mix (PLAN "What belongs
//!   together").
//! - **Time**: every clip gets a `raw_time` with its source and confidence, then a
//!   `corrected_time` through the device's clock periods; the trusted ingest time is an upper
//!   bound (nothing was recorded after it was copied).
//! - **Shoots** are runs of clips without a gap longer than the configured one.

pub mod camera;
pub mod cards;
pub mod resolve;
pub mod search;
pub mod sessions;
pub mod tags;
pub mod time;

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tapelib_core::id::{ContentId, IngestId};
use tapelib_media::Probe;

pub use time::{ClockPeriod, Confidence, RawTime, Source, corrected, raw_time};

/// Version of the grouping rules; stored with every derived grouping.
pub const RULES_VERSION: u32 = 1;

/// One file of one ingest, with what is known about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileFact {
    pub ingest: IngestId,
    /// Carrier path (lossy UTF-8 for grouping; the manifest keeps the bytes).
    pub path: String,
    pub content: ContentId,
    pub size: u64,
    pub mtime_ns: Option<i128>,
    /// The trusted server time the carrier was ingested.
    pub ingested_at: Timestamp,
    pub probe: Option<Probe>,
    /// Carrier label (provenance only, D7) — used as a weak device hint when metadata names none.
    pub carrier_label: Option<String>,
}

/// Settings (user preferences with safe defaults).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// A gap longer than this starts a new shoot.
    pub shoot_gap: SignedDuration,
    /// Time zone for wall-clock times that carry none, when no clock period names one.
    pub default_tz: String,
    /// Extensions of recordings (primary candidates: media and data logs), lower case.
    /// Everything else that shares a primary's stem is a sidecar.
    pub media_ext: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            shoot_gap: SignedDuration::from_hours(4),
            default_tz: "UTC".into(),
            media_ext: [
                "mp4", "mov", "mts", "m2ts", "m2t", "ts", "mxf", "avi", "mkv", "m4v", "mpg",
                "mpeg", "webm", "3gp", "braw", "r3d", "insv", "lrv", "wav", "bwf", "mp3", "m4a",
                "flac", "jpg", "jpeg", "heic", "heif", "png", "dng", "cr2", "cr3", "nef", "arw",
                "raf", "orf", "rw2", "tif", "tiff",
                // Data recordings (loggers, GPS): the readable record is the primary.
                "csv", "gpx", "fit", "nmea", "tcx", "kml",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    /// The primary file's content ID identifies the clip (re-ingest finds the same clip).
    pub id: ContentId,
    pub ingest: IngestId,
    pub primary: String,
    pub sidecars: Vec<(String, ContentId)>,
    pub device: Option<String>,
    pub raw_time: Option<RawTime>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = DateTime))]
    pub time: Option<Timestamp>,
    pub confidence: Confidence,
    pub duration_s: Option<f64>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shoot {
    /// First clip's ID (stable while earlier clips do not appear).
    pub id: ContentId,
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = DateTime))]
    pub start: Timestamp,
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = DateTime))]
    pub end: Timestamp,
    pub clips: Vec<ContentId>,
    pub devices: Vec<String>,
    pub rules: u32,
    /// A name suggested by the clips' folder names (legacy imports: "2019-07-14 Wedding").
    #[serde(default)]
    pub suggested_name: Option<String>,
    /// The name a person gave it (a rename decision).
    #[serde(default)]
    pub name: Option<String>,
}

fn split_name(path: &str) -> (&str, &str, Option<&str>) {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (dir, stem, Some(ext)),
        _ => (dir, name, None),
    }
}

fn media_ext(f: &FileFact, s: &Settings) -> bool {
    let (_, _, ext) = split_name(&f.path);
    ext.is_some_and(|e| s.media_ext.iter().any(|m| m.eq_ignore_ascii_case(e)))
}

fn probed_media(f: &FileFact) -> bool {
    f.probe
        .as_ref()
        .is_some_and(|p| p.num("duration_s").is_some() || p.num("width").is_some())
}

/// Which of two recordings of a take is the primary: more pixels, then more bytes, then the
/// first path (`Tr1` before `Tr2`).
fn rank(f: &FileFact) -> (u64, u64, std::cmp::Reverse<&str>) {
    (pixels(f), f.size, std::cmp::Reverse(f.path.as_str()))
}

#[allow(clippy::many_single_char_names)]
fn pixels(f: &FileFact) -> u64 {
    let p = f.probe.as_ref();
    let w = p.and_then(|p| p.num("width")).unwrap_or(0.0);
    let h = p.and_then(|p| p.num("height")).unwrap_or(0.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = (w * h) as u64;
    n
}

/// Two recordings of one take (a proxy, a sub-stream, the tracks of a multitrack recorder):
/// requires positive relationship evidence (compatible camera/stem or multitrack track naming)
/// in addition to identical embedded start, BWF sample position, and duration within 0.5 s so
/// independent cameras or reset clocks (`2000-01-01T00:00:00`) are never falsely merged.
fn same_take(a: &FileFact, b: &FileFact) -> bool {
    let (Some(pa), Some(pb)) = (a.probe.as_ref(), b.probe.as_ref()) else {
        return false;
    };
    let (Some(ta), Some(tb)) = (pa.create_time(), pb.create_time()) else {
        return false;
    };
    let (Some(da), Some(db)) = (pa.num("duration_s"), pb.num("duration_s")) else {
        return false;
    };
    if !(ta == tb
        && pa.num("bwf_time_reference") == pb.num("bwf_time_reference")
        && (da - db).abs() < 0.5
        && pa.num("width").is_some() == pb.num("width").is_some())
    {
        return false;
    }

    // Require positive relationship evidence: compatible device identity (not conflicting models)
    // AND either a shared recording stem/suffix, a known proxy folder relationship, or multitrack
    // audio naming in the same directory.
    let dev_a = device_of(a);
    let dev_b = device_of(b);
    if let (Some(da), Some(db)) = (&dev_a, &dev_b)
        && da != db
    {
        return false;
    }
    let (dir_a, stem_a, _) = split_name(&a.path);
    let (dir_b, stem_b, _) = split_name(&b.path);
    let sa = stem_a.to_ascii_lowercase();
    let sb = stem_b.to_ascii_lowercase();
    if sa == sb || sa.starts_with(&sb) || sb.starts_with(&sa) {
        return true;
    }
    // Proxy / sub-stream folders (e.g. `THMBNL/`, `SUB/`, `PROXY/`, `GL010001.LRV` <-> `GX010001.MP4`).
    let proxy_dir = |d: &str| {
        let up = d.to_ascii_uppercase();
        up.contains("SUB") || up.contains("PROXY") || up.contains("THMB") || up.contains("LRV")
    };
    if proxy_dir(dir_a) || proxy_dir(dir_b) {
        return true;
    }
    // Same-stem trailing digits (e.g. GoPro `GX010001` vs `GL010001`, Sony `C0001` vs `C0001S01`).
    let tail_digits = |s: &str| -> String {
        s.chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .chars()
            .rev()
            .collect()
    };
    let first_digits = tail_digits(&sa);
    let second_digits = tail_digits(&sb);
    if first_digits.len() >= 3 && first_digits == second_digits {
        return true;
    }
    // Multitrack audio in the same directory (e.g. `ZOOM0001_Tr1.WAV` & `ZOOM0001_Tr2.WAV`).
    if dir_a == dir_b && pa.num("width").is_none() {
        let common_prefix = sa
            .bytes()
            .zip(sb.bytes())
            .take_while(|(x, y)| x == y)
            .count();
        if common_prefix >= 4 {
            return true;
        }
    }
    false
}

/// `f` lives next to `p` and its stem starts with `p`'s (`C0001M01.XML` → `C0001.MP4`).
fn owned_by(f: &FileFact, p: &FileFact) -> bool {
    let (dir, stem, _) = split_name(&f.path);
    let (pd, ps, _) = split_name(&p.path);
    f.path != p.path
        && pd == dir
        && stem
            .get(..ps.len())
            .is_some_and(|x| x.eq_ignore_ascii_case(ps))
}

fn device_of(f: &FileFact) -> Option<String> {
    camera::infer_file(&f.path, f.probe.as_ref(), None, None).map(|c| c.name)
}

/// Groups one ingest's files into clips. Files that are neither media nor a sidecar of one
/// (and zero-byte files) are not clips; they stay in the manifest and the archive.
#[must_use]
pub fn clips(files: &[FileFact], periods: &[ClockPeriod], s: &Settings) -> Vec<Clip> {
    let mut by_ingest: BTreeMap<IngestId, Vec<&FileFact>> = BTreeMap::new();
    for f in files {
        by_ingest.entry(f.ingest).or_default().push(f);
    }
    let mut out = Vec::new();
    for (ingest, fs) in by_ingest {
        // Known media extensions first; a file only its probe calls media (an unknown
        // extension) is a primary unless it belongs to one of those (a `.THM` thumbnail).
        let known: Vec<&FileFact> = fs
            .iter()
            .copied()
            .filter(|f| f.size > 0 && media_ext(f, s))
            .collect();
        let mut primaries = known.clone();
        primaries.extend(fs.iter().copied().filter(|f| {
            f.size > 0
                && !media_ext(f, s)
                && probed_media(f)
                && !known.iter().any(|p| owned_by(f, p))
        }));
        let mut sidecars: BTreeMap<String, Vec<(String, ContentId)>> = BTreeMap::new();
        // Second recordings of the same take (a proxy or sub-stream, often in another
        // folder): same embedded start, same duration → the lower-resolution one is a sidecar.
        let mut proxies: Vec<&FileFact> = Vec::new();
        for p in &primaries {
            if let Some(main) = primaries
                .iter()
                .filter(|q| q.path != p.path && same_take(p, q))
                .max_by_key(|q| rank(q))
                && rank(main) > rank(p)
            {
                sidecars
                    .entry(main.path.clone())
                    .or_default()
                    .push((p.path.clone(), p.content));
                proxies.push(p);
            }
        }
        primaries.retain(|p| !proxies.iter().any(|x| x.path == p.path));
        for f in fs.iter().filter(|f| {
            !primaries.iter().any(|p| p.path == f.path) && !proxies.iter().any(|p| p.path == f.path)
        }) {
            // The primary in the same directory with the longest stem that prefixes this one.
            let owner = primaries
                .iter()
                .filter(|p| owned_by(f, p))
                .max_by_key(|p| split_name(&p.path).1.len());
            if let Some(p) = owner {
                sidecars
                    .entry(p.path.clone())
                    .or_default()
                    .push((f.path.clone(), f.content));
            }
        }
        for p in primaries {
            let device =
                device_of(p).or_else(|| p.carrier_label.clone().map(|l| format!("carrier:{l}")));
            let raw = raw_time(p);
            let (time, confidence) = corrected(
                raw.as_ref(),
                device.as_deref(),
                periods,
                p.ingested_at,
                &s.default_tz,
            );
            out.push(Clip {
                id: p.content,
                ingest,
                primary: p.path.clone(),
                sidecars: sidecars.remove(&p.path).unwrap_or_default(),
                device,
                raw_time: raw,
                time,
                confidence,
                duration_s: p.probe.as_ref().and_then(|x| x.num("duration_s")),
            });
        }
    }
    out
}

/// The same clip ingested twice (an unformatted card read again) counts once: the earliest
/// ingest's clip is kept.
#[must_use]
pub fn dedup(mut clips: Vec<Clip>) -> Vec<Clip> {
    clips.sort_by_key(|c| (c.id, c.ingest));
    clips.dedup_by(|b, a| a.id == b.id);
    clips
}

/// Shoots: clips ordered by corrected time, split where the gap from the end of one clip to
/// the start of the next exceeds the setting. Clips without any time are left out (listed as
/// undated by the caller).
#[must_use]
pub fn shoots(clips: &[Clip], s: &Settings) -> Vec<Shoot> {
    let mut timed: Vec<&Clip> = clips.iter().filter(|c| c.time.is_some()).collect();
    timed.sort_by_key(|c| (c.time, c.id));
    let mut out: Vec<Shoot> = Vec::new();
    for c in timed {
        let start = c.time.unwrap_or_default();
        let end = start + SignedDuration::from_secs_f64(c.duration_s.unwrap_or(0.0).max(0.0));
        let dev = c.device.clone().unwrap_or_else(|| "unknown".into());
        match out.last_mut() {
            Some(sh) if start.duration_since(sh.end) <= s.shoot_gap => {
                sh.clips.push(c.id);
                sh.end = sh.end.max(end);
                if !sh.devices.contains(&dev) {
                    sh.devices.push(dev);
                }
            }
            _ => out.push(Shoot {
                id: c.id,
                start,
                end,
                clips: vec![c.id],
                devices: vec![dev],
                rules: RULES_VERSION,
                suggested_name: None,
                name: None,
            }),
        }
    }
    for sh in &mut out {
        sh.suggested_name = suggest_name(
            clips
                .iter()
                .filter(|c| sh.clips.contains(&c.id))
                .map(|c| c.primary.as_str()),
        );
    }
    out
}

/// The most common folder name among the paths that a person chose (not a device folder such
/// as `DCIM`, `100CANON` or `PRIVATE`: up to 8 upper-case letters, digits and `_`).
fn suggest_name<'a>(paths: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut count: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (i, p) in paths.enumerate() {
        for d in p.rsplit_once('/').map_or("", |(d, _)| d).split('/') {
            let device = d.len() <= 8
                && d.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
            if !d.is_empty() && !device {
                let e = count.entry(d).or_insert((0, i));
                e.0 += 1;
            }
        }
    }
    count
        .into_iter()
        .max_by(|a, b| a.1.0.cmp(&b.1.0).then(b.1.1.cmp(&a.1.1)))
        .map(|(d, _)| d.to_owned())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use tapelib_media::field::{TimeVal, Val};

    fn probe(time: &str, model: &str, dur: f64) -> Probe {
        let mut p = Probe::default();
        p.fields.insert(
            "create_time".into(),
            Val::Time(TimeVal {
                digits: time.into(),
                offset_min: None,
            }),
        );
        p.fields.insert("model".into(), Val::Text(model.into()));
        p.fields.insert("duration_s".into(), Val::Num(dur));
        p
    }

    fn f(ingest: IngestId, path: &str, bytes: &[u8], p: Option<Probe>) -> FileFact {
        FileFact {
            ingest,
            path: path.into(),
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
            mtime_ns: None,
            ingested_at: "2026-07-01T00:00:00Z".parse().unwrap(),
            probe: p,
            carrier_label: None,
        }
    }

    #[test]
    fn sidecars_follow_their_primary_within_one_ingest() {
        let (a, b) = (
            IngestId::new(Timestamp::now()),
            IngestId::new(Timestamp::now()),
        );
        let files = vec![
            f(
                a,
                "M/C0001.MP4",
                b"v1",
                Some(probe("2026-06-01T10:00:00", "cam", 10.0)),
            ),
            f(a, "M/C0001M01.XML", b"x1", None),
            f(
                a,
                "M/C0002.MP4",
                b"v2",
                Some(probe("2026-06-01T10:05:00", "cam", 10.0)),
            ),
            // After a format: same names, new bytes, another ingest — never mixed with `a`.
            f(
                b,
                "M/C0001.MP4",
                b"v3",
                Some(probe("2026-06-03T09:00:00", "cam", 10.0)),
            ),
            f(b, "M/C0001M01.XML", b"x3", None),
            f(a, "M/empty.MP4", b"", None),
        ];
        let c = clips(&files, &[], &Settings::default());
        assert_eq!(c.len(), 3);
        let first = c.iter().find(|c| c.id == ContentId::of(b"v1")).unwrap();
        assert_eq!(
            first.sidecars,
            vec![("M/C0001M01.XML".into(), ContentId::of(b"x1"))]
        );
        let later = c.iter().find(|c| c.id == ContentId::of(b"v3")).unwrap();
        assert_eq!(later.sidecars[0].1, ContentId::of(b"x3"));
        let s = shoots(&c, &Settings::default());
        assert_eq!(s.len(), 2, "two days apart");
        assert_eq!(s[0].clips.len(), 2);
    }

    #[test]
    fn clock_period_corrects_and_future_times_fall_back_to_the_bound() {
        let a = IngestId::new(Timestamp::now());
        let p = ClockPeriod {
            device: "cam".into(),
            from: "2026-01-01T00:00".parse().unwrap(),
            to: None,
            offset: SignedDuration::from_mins(90),
            tz: "Europe/Berlin".into(),
            source: "qr".into(),
        };
        let files = vec![
            f(
                a,
                "C1.MP4",
                b"1",
                Some(probe("2026-06-01T12:30:00", "cam", 1.0)),
            ),
            f(
                a,
                "C2.MP4",
                b"2",
                Some(probe("2027-06-01T12:00:00", "cam", 1.0)),
            ),
        ];
        let c = clips(&files, &[p], &Settings::default());
        let c1 = c.iter().find(|c| c.primary == "C1.MP4").unwrap();
        // 12:30 Berlin (CEST, +2) = 10:30Z, minus 90 min device lead = 09:00Z.
        assert_eq!(c1.time.unwrap().to_string(), "2026-06-01T09:00:00Z");
        assert_eq!(c1.confidence, Confidence::Measured);
        let c2 = c.iter().find(|c| c.primary == "C2.MP4").unwrap();
        assert_eq!(c2.confidence, Confidence::UpperBound);
    }

    #[test]
    fn filename_and_mtime_sources() {
        let a = IngestId::new(Timestamp::now());
        let mut x = f(a, "DCIM/VID_20260601_101500.mp4", b"1", None);
        assert_eq!(raw_time(&x).unwrap().source, Source::Filename);
        x.path = "DCIM/clip.mp4".into();
        x.mtime_ns = Some(1_780_000_000_000_000_000);
        assert_eq!(raw_time(&x).unwrap().source, Source::Mtime);
        x.mtime_ns = None;
        let c = clips(&[x], &[], &Settings::default());
        assert_eq!(c[0].confidence, Confidence::UpperBound);
    }

    #[test]
    fn re_ingest_counts_once() {
        let (a, b) = (
            IngestId::new(Timestamp::now()),
            IngestId::new(Timestamp::now()),
        );
        let files = vec![
            f(
                a,
                "C1.MP4",
                b"1",
                Some(probe("2026-06-01T10:00:00", "cam", 1.0)),
            ),
            f(
                b,
                "C1.MP4",
                b"1",
                Some(probe("2026-06-01T10:00:00", "cam", 1.0)),
            ),
        ];
        assert_eq!(dedup(clips(&files, &[], &Settings::default())).len(), 1);
    }
}

#[cfg(test)]
mod names {
    #[test]
    fn legacy_folder_names_are_suggested_device_folders_are_not() {
        assert_eq!(
            super::suggest_name(
                [
                    "2019-07-14 Wedding/C0001.MOV",
                    "2019-07-14 Wedding/C0002.MOV",
                    "Backup/x.MOV"
                ]
                .into_iter()
            )
            .as_deref(),
            Some("2019-07-14 Wedding")
        );
        assert_eq!(
            super::suggest_name(
                ["DCIM/100CANON/IMG_1.JPG", "PRIVATE/M4ROOT/CLIP/C1.MP4"].into_iter()
            ),
            None
        );
    }
}

pub use tapelib_core::event::ShootDecision;

/// Replays a person's decisions over the automatic grouping, in journal order. A decision
/// about a shoot that no longer exists (its first clip changed) is skipped and returned, so
/// it can be shown for review rather than silently applied elsewhere.
#[must_use]
pub fn apply(
    mut shoots: Vec<Shoot>,
    clips: &[Clip],
    decisions: &[ShootDecision],
) -> (Vec<Shoot>, Vec<ShootDecision>) {
    let time_of: BTreeMap<ContentId, Timestamp> =
        clips.iter().filter_map(|c| Some((c.id, c.time?))).collect();
    let dur_of: BTreeMap<ContentId, f64> = clips
        .iter()
        .filter_map(|c| Some((c.id, c.duration_s?)))
        .collect();
    let dev_of: BTreeMap<ContentId, String> = clips
        .iter()
        .map(|c| (c.id, c.device.clone().unwrap_or_else(|| "unknown".into())))
        .collect();
    let rebuild = |id: ContentId, mut cs: Vec<ContentId>, base: &Shoot| {
        cs.sort_by_key(|c| (time_of.get(c).copied(), *c));
        let start = cs
            .iter()
            .filter_map(|c| time_of.get(c))
            .min()
            .copied()
            .unwrap_or(base.start);
        let end = cs
            .iter()
            .filter_map(|c| {
                Some(
                    *time_of.get(c)?
                        + SignedDuration::from_secs_f64(
                            dur_of.get(c).copied().unwrap_or(0.0).max(0.0),
                        ),
                )
            })
            .max()
            .unwrap_or(base.end);
        let mut devices: Vec<String> = Vec::new();
        for c in &cs {
            if let Some(d) = dev_of.get(c)
                && !devices.contains(d)
            {
                devices.push(d.clone());
            }
        }
        Shoot {
            id,
            start,
            end,
            clips: cs,
            devices,
            rules: base.rules,
            suggested_name: base.suggested_name.clone(),
            name: base.name.clone(),
        }
    };
    let mut skipped = Vec::new();
    for d in decisions {
        match d {
            ShootDecision::Rename { shoot, name } => {
                match shoots.iter_mut().find(|s| s.id == *shoot) {
                    Some(s) => s.name = Some(name.clone()),
                    None => skipped.push(d.clone()),
                }
            }
            ShootDecision::Merge { shoots: ids } => {
                let parts: Vec<Shoot> = shoots
                    .iter()
                    .filter(|s| ids.contains(&s.id))
                    .cloned()
                    .collect();
                if parts.len() < 2 || parts.len() != ids.len() {
                    skipped.push(d.clone());
                    continue;
                }
                shoots.retain(|s| !ids.contains(&s.id));
                let first = parts
                    .iter()
                    .min_by_key(|s| (s.start, s.id))
                    .cloned()
                    .unwrap_or_else(|| parts[0].clone());
                let all: Vec<ContentId> =
                    parts.iter().flat_map(|s| s.clips.iter().copied()).collect();
                let mut m = rebuild(
                    first.clips.first().copied().unwrap_or(first.id),
                    all,
                    &first,
                );
                m.id = first.id;
                m.name = parts.iter().find_map(|s| s.name.clone());
                shoots.push(m);
            }
            ShootDecision::Split { shoot, at } => {
                let Some(i) = shoots.iter().position(|s| s.id == *shoot) else {
                    skipped.push(d.clone());
                    continue;
                };
                let s = shoots.remove(i);
                let (before, after): (Vec<ContentId>, Vec<ContentId>) = s
                    .clips
                    .iter()
                    .partition(|c| time_of.get(c).is_none_or(|t| t < at));
                if before.is_empty() || after.is_empty() {
                    shoots.insert(i, s);
                    skipped.push(d.clone());
                    continue;
                }
                let a = rebuild(s.id, before, &s);
                let mut b = rebuild(after[0], after, &s);
                b.name = None;
                shoots.push(a);
                shoots.push(b);
            }
        }
    }
    shoots.sort_by_key(|s| (s.start, s.id));
    (shoots, skipped)
}

#[cfg(test)]
mod decisions {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::time::Confidence;

    fn clip(n: u8, t: &str) -> Clip {
        Clip {
            id: ContentId::of(&[n]),
            ingest: IngestId::new(Timestamp::UNIX_EPOCH),
            primary: format!("DCIM/C{n:04}.MP4"),
            sidecars: vec![],
            device: Some("cam".into()),
            raw_time: None,
            time: Some(t.parse().unwrap()),
            confidence: Confidence::Metadata,
            duration_s: Some(10.0),
        }
    }

    #[test]
    fn rename_merge_split_replay() {
        let clips = vec![
            clip(1, "2026-07-01T10:00:00Z"),
            clip(2, "2026-07-01T11:00:00Z"),
            clip(3, "2026-07-01T20:00:00Z"),
            clip(4, "2026-07-01T21:00:00Z"),
        ];
        let auto = shoots(&clips, &Settings::default());
        assert_eq!(auto.len(), 2, "a 9 h gap splits");
        let (a, b) = (auto[0].id, auto[1].id);
        let ds = vec![
            ShootDecision::Merge { shoots: vec![a, b] },
            ShootDecision::Rename {
                shoot: a,
                name: "Wedding".into(),
            },
            ShootDecision::Split {
                shoot: a,
                at: "2026-07-01T10:30:00Z".parse().unwrap(),
            },
            ShootDecision::Rename {
                shoot: ContentId::of(b"gone"),
                name: "x".into(),
            },
        ];
        let (out, skipped) = apply(auto, &clips, &ds);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].clips, vec![clips[0].id]);
        assert_eq!(out[0].name.as_deref(), Some("Wedding"));
        assert_eq!(out[1].id, clips[1].id);
        assert_eq!(out[1].clips.len(), 3);
        assert_eq!(out[1].name, None);
        assert_eq!(
            skipped.len(),
            1,
            "a decision about an unknown shoot is reported, not applied"
        );
    }

    #[test]
    fn mpeg_ts_file_becomes_clip_and_shoot_without_probe() {
        let ts: Timestamp = "2026-12-21T10:05:49Z".parse().unwrap();
        let f = FileFact {
            ingest: IngestId::new(ts),
            path: "hdz_0179.ts".into(),
            content: ContentId::of(b"ts-stream"),
            size: 757_353_864,
            mtime_ns: Some(1_772_301_924_000_000_000),
            ingested_at: ts,
            probe: None,
            carrier_label: Some("browser".into()),
        };
        let s = Settings::default();
        let cs = clips(&[f], &[], &s);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].primary, "hdz_0179.ts");
        let sh = shoots(&cs, &s);
        assert_eq!(sh.len(), 1);
        assert_eq!(sh[0].clips, vec![cs[0].id]);
    }
}
