//! Runs a spec's steps against a card directory and saves snapshots with their ground truth.
//!
//! Output: `<out>/<name>/<snapshot>/card/` (the files, with device mtimes) and
//! `<out>/<name>/<snapshot>/truth.json` (what every file is: which take, true and device time,
//! embedded time, fault). Nothing in it depends on the host, so it is reproducible.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use jiff::civil::DateTime;
use jiff::tz::{Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use crate::markers::{
    DefaultMarkerRenderer, MarkerRenderer, MarkerSpec, MarkerTruth, RenderedMarker,
    encode_marker_payload,
};
use crate::media::{self, Moment};
use crate::spec::{Fault, FileSpec, Kind, MetadataTime, OnFormat, Spec, Step};

#[derive(Debug, Clone, Serialize)]
pub struct Origin {
    /// primary | sidecar | index | placed
    pub role: &'static str,
    pub kind: Option<Kind>,
    /// Take number on this device (1, 2, …), across formats.
    pub take: Option<u32>,
    pub take_kind: Option<String>,
    pub chapter: Option<u32>,
    /// Continuous clock session index on this synthetic device (increments on power-on reset).
    pub clock_session: u32,
    pub true_start: Timestamp,
    /// Device clock at the start, as local time without zone.
    pub device_local: DateTime,
    /// The time written into the file's metadata, if any.
    pub embedded_time: Option<String>,
    pub fault: Option<Fault>,
    /// Independent ground-truth markers embedded inside this file, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<MarkerTruth>,
}

#[derive(Debug, Serialize)]
struct TruthFile<'a> {
    path: &'a str,
    size: u64,
    blake3: String,
    #[serde(flatten)]
    origin: &'a Origin,
}

#[derive(Debug, Serialize)]
struct Truth<'a> {
    scenario: &'a str,
    snapshot: &'a str,
    true_time: Timestamp,
    filesystem: &'a str,
    label: &'a str,
    volume_serial: String,
    /// Files whose mtime is stored with this resolution (FAT: 2 s).
    mtime_resolution_ms: u64,
    dirs: Vec<String>,
    files: Vec<TruthFile<'a>>,
}

struct Device<'a> {
    spec: &'a Spec,
    card: PathBuf,
    out: PathBuf,
    zone: TimeZone,
    now: Timestamp,
    session_start: Timestamp,
    clock_session: u32,
    counter: u32,
    dir: u32,
    in_dir: u32,
    takes: u32,
    formats: u32,
    files: BTreeMap<String, Origin>,
}

fn parse_offset(s: &str) -> Result<Offset> {
    let (sign, rest) = match s.as_bytes().first() {
        Some(b'+') => (1, &s[1..]),
        Some(b'-') => (-1, &s[1..]),
        _ => bail!("UTC offset {s:?}: expected +HH:MM or -HH:MM"),
    };
    let (h, m) = rest.split_once(':').context("UTC offset needs HH:MM")?;
    let secs = sign * (h.parse::<i32>()? * 3600 + m.parse::<i32>()? * 60);
    Ok(Offset::from_seconds(secs)?)
}

/// Generates every snapshot of `spec` below `out/<name>/`; returns the snapshot directories.
pub fn generate(spec: &Spec, out: &Path) -> Result<Vec<PathBuf>> {
    let base = out.join(&spec.name);
    if base.exists() {
        fs::remove_dir_all(&base).with_context(|| format!("clearing {}", base.display()))?;
    }
    let card = base.join(".work");
    fs::create_dir_all(&card)?;
    let mut d = Device {
        spec,
        card,
        out: base.clone(),
        zone: TimeZone::fixed(parse_offset(&spec.clock.utc_offset)?),
        now: spec.start,
        session_start: spec.start,
        clock_session: 1,
        counter: spec.naming.counter_start,
        dir: spec.naming.dir_start,
        in_dir: 0,
        takes: 0,
        formats: 0,
        files: BTreeMap::new(),
    };
    d.format(false)?;
    let mut snaps = Vec::new();
    for step in &spec.steps {
        match step {
            Step::Record {
                take,
                count,
                gap_s,
                fault,
            } => d.record(take, *count, *gap_s, *fault)?,
            Step::Format => d.format(true)?,
            Step::Wait { s, days } => d.now += secs(s + days * 86_400.0)?,
            Step::Place { files } => {
                for p in files {
                    d.place(&p.path, &p.file)?;
                }
            }
            Step::Snapshot { name } => snaps.push(d.snapshot(name)?),
        }
    }
    fs::remove_dir_all(&d.card)?;
    Ok(snaps)
}

/// Containers with a creation-time field ffmpeg writes (AVI and MPEG-TS have none).
fn carries_time(f: &FileSpec) -> bool {
    matches!(
        f.container.as_deref().unwrap_or("mp4"),
        "mp4" | "mov" | "matroska"
    )
}

fn secs(s: f64) -> Result<SignedDuration> {
    SignedDuration::try_from_secs_f64(s).context("duration out of range")
}

impl Device<'_> {
    /// The device clock's local time at true time `t`.
    /// Applies oscillator drift both on continuous clocks AND relative to `session_start`
    /// after a power-on clock reset.
    fn local(&self, t: Timestamp) -> Result<DateTime> {
        let c = &self.spec.clock;
        if let Some(reset) = c.resets_to {
            let elapsed = t.duration_since(self.session_start).as_secs_f64();
            let drifted = elapsed * (1.0 + c.drift_ppm / 1e6);
            return Ok(reset.checked_add(secs(drifted)?)?);
        }
        let elapsed = t.duration_since(self.spec.start).as_secs_f64();
        let dev = t + secs(c.offset_s + elapsed * c.drift_ppm / 1e6)?;
        Ok(dev.to_zoned_datetime(self.zone.clone()).datetime())
    }

    fn meta_time(&self, local: DateTime) -> Result<Option<String>> {
        let fmt = |t: Timestamp| t.strftime("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        Ok(match self.spec.clock.metadata_time {
            MetadataTime::Absent => None,
            MetadataTime::LocalAsUtc => Some(fmt(TimeZone::UTC.to_timestamp(local)?)),
            MetadataTime::Utc => Some(fmt(self.zone.to_timestamp(local)?)),
        })
    }

    fn mtime_resolution(&self) -> Duration {
        let fs = self.spec.storage.filesystem.to_ascii_lowercase();
        if fs.starts_with("fat") || fs == "vfat" {
            Duration::from_secs(2)
        } else if fs == "exfat" {
            Duration::from_millis(10)
        } else {
            Duration::from_nanos(1)
        }
    }

    /// FAT-like semantics: the device writes local time; a reader with UTC sees it as UTC.
    fn set_mtime(&self, path: &Path, local: DateTime) -> Result<()> {
        let ts = TimeZone::UTC.to_timestamp(local)?;
        let ns = u128::try_from(ts.as_nanosecond()).context("mtime before 1970")?;
        let res = self.mtime_resolution().as_nanos();
        let ns = u64::try_from(ns / res * res)?;
        let t = SystemTime::UNIX_EPOCH + Duration::from_nanos(ns);
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(t)?;
        Ok(())
    }

    fn render(
        &self,
        pat: &str,
        n: u32,
        chapter: u32,
        local: DateTime,
        take: &str,
    ) -> Result<String> {
        let mut out = String::new();
        let mut rest = pat;
        while let Some(i) = rest.find('{') {
            out.push_str(&rest[..i]);
            let j = rest[i..].find('}').context("unclosed { in pattern")? + i;
            let (name, width) = match rest[i + 1..j].split_once(':') {
                Some((n, w)) => (n, w.parse::<usize>().context("pad width")?),
                None => (&rest[i + 1..j], 0),
            };
            let v = match name {
                "n" => n.to_string(),
                "dir" => self.dir.to_string(),
                "chapter" => chapter.to_string(),
                "date" => local.strftime("%Y%m%d").to_string(),
                "time" => local.strftime("%H%M%S").to_string(),
                "take" => take.to_owned(),
                _ => bail!("unknown token {{{name}}} in {pat:?}"),
            };
            write!(out, "{v:0>width$}")?;
            rest = &rest[j + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    fn path_for(
        &self,
        f: &FileSpec,
        n: u32,
        chapter: u32,
        local: DateTime,
        take: &str,
    ) -> Result<String> {
        let naming = &self.spec.naming;
        let dir = self.render(
            f.dir.as_deref().unwrap_or(&naming.dir),
            n,
            chapter,
            local,
            take,
        )?;
        let stem_pat = f.file.as_deref().unwrap_or(&naming.file);
        if f.chapters > 1 && !stem_pat.contains("{chapter") {
            bail!(
                "{take}: {} chapters need {{chapter}} in the file pattern",
                f.chapters
            );
        }
        let stem = self.render(stem_pat, n, chapter, local, take)?;
        let name = if f.ext.is_empty() {
            stem
        } else {
            format!("{stem}.{}", f.ext)
        };
        Ok(if dir.is_empty() {
            name
        } else {
            format!("{dir}/{name}")
        })
    }

    fn write(
        &mut self,
        rel: &str,
        f: &FileSpec,
        origin: Origin,
        duration_s: f64,
        rendered_markers: &[RenderedMarker],
    ) -> Result<()> {
        if self.files.contains_key(rel) {
            bail!("{rel}: the device would overwrite an existing file");
        }
        let path = self.card.join(rel);
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let zone = self
            .spec
            .clock
            .records_zone
            .then_some(self.spec.clock.utc_offset.as_str());
        let seed = format!(
            "{}/{}/{rel}/{}",
            self.spec.seed, self.formats, origin.true_start
        );
        let m = Moment {
            local: origin.device_local,
            meta_time: origin.embedded_time.clone(),
            zone,
            identity: &self.spec.identity,
            duration_s,
            seed: &seed,
            markers: rendered_markers,
        };
        media::write(&path, f, &m)?;
        self.set_mtime(&path, origin.device_local)?;
        self.files.insert(rel.to_owned(), origin);
        Ok(())
    }

    fn build_markers(
        &self,
        specs: &[MarkerSpec],
        file_true_start: Timestamp,
        file_duration_s: f64,
    ) -> Result<(Vec<MarkerTruth>, Vec<RenderedMarker>)> {
        let renderer = DefaultMarkerRenderer;
        let mut truths = Vec::new();
        let mut assets = Vec::new();
        for ms in specs {
            if ms.at_s < 0.0 || ms.at_s >= file_duration_s {
                continue;
            }
            let marker_true = file_true_start + secs(ms.at_s)?;
            let marker_local = self.local(marker_true)?;
            let dev_instant = self.zone.to_timestamp(marker_local)?;
            #[allow(clippy::cast_possible_truncation)]
            let expected_offset_us = dev_instant.duration_since(marker_true).as_micros() as i64;
            let (raw_payload, loc) = encode_marker_payload(&ms.payload, marker_true);
            assets.push(renderer.render(ms, &raw_payload)?);
            #[allow(clippy::cast_possible_truncation)]
            let media_us = (ms.at_s * 1_000_000.0).round() as i64;
            #[allow(clippy::cast_possible_truncation)]
            let duration_us = (ms.duration_s * 1_000_000.0).round() as i64;
            truths.push(MarkerTruth {
                carrier: ms.carrier,
                media_us,
                duration_us,
                true_time: marker_true,
                device_local: marker_local,
                expected_offset_us,
                raw_payload,
                expected_project: ms.payload.project.clone(),
                expected_note: ms.payload.note.clone(),
                expected_location: loc,
            });
        }
        Ok((truths, assets))
    }

    fn record(&mut self, kind: &str, count: u32, gap_s: f64, fault: Option<Fault>) -> Result<()> {
        let take = self
            .spec
            .takes
            .get(kind)
            .with_context(|| format!("no take kind {kind:?}"))?;
        if self.spec.clock.resets_to.is_some() {
            if self.takes > 0 {
                self.clock_session += 1;
            }
            self.session_start = self.now; // power-on: a clock without battery restarts
        }
        for i in 0..count {
            if i > 0 {
                self.now += secs(gap_s)?;
            }
            if self.in_dir >= self.spec.naming.per_dir {
                self.dir += 1;
                self.in_dir = 0;
            }
            let n = self.counter;
            self.counter += 1;
            self.in_dir += 1;
            self.takes += 1;
            let start = self.now;
            let start_local = self.local(start)?;
            let chapters = take.files.iter().map(|f| f.chapters).max().unwrap_or(1);
            let mut primary_last = None;
            for c in 1..=chapters {
                let t = start + secs(take.duration_s * f64::from(c - 1))?;
                let local = self.local(t)?;
                let (marker_truths, rendered_markers) = if c == 1 && !take.markers.is_empty() {
                    self.build_markers(&take.markers, t, take.duration_s)?
                } else {
                    (Vec::new(), Vec::new())
                };
                for (fi, f) in take.files.iter().enumerate() {
                    if c > f.chapters {
                        continue;
                    }
                    let rel = self.path_for(f, n, c, start_local, kind)?;
                    let file_markers = if fi == 0 {
                        marker_truths.clone()
                    } else {
                        Vec::new()
                    };
                    let origin = Origin {
                        role: if fi == 0 { "primary" } else { "sidecar" },
                        kind: Some(f.kind),
                        take: Some(self.takes),
                        take_kind: Some(kind.to_owned()),
                        chapter: (f.chapters > 1).then_some(c),
                        clock_session: self.clock_session,
                        true_start: t,
                        device_local: local,
                        embedded_time: match f.kind {
                            Kind::Video if carries_time(f) => self.meta_time(local)?,
                            Kind::Image if f.exif => {
                                Some(local.strftime("%Y:%m:%d %H:%M:%S").to_string())
                            }
                            Kind::Audio if f.bext => {
                                Some(local.strftime("%Y-%m-%d %H:%M:%S").to_string())
                            }
                            _ => None,
                        },
                        fault: None,
                        markers: file_markers,
                    };
                    if fi == 0 {
                        primary_last = Some(rel.clone());
                    }
                    let render_for_file = if fi == 0 {
                        rendered_markers.as_slice()
                    } else {
                        &[]
                    };
                    self.write(&rel, f, origin, take.duration_s, render_for_file)?;
                }
            }
            self.now = start + secs(take.duration_s * f64::from(chapters))?;
            let last = i + 1 == count;
            if let (true, Some(fault), Some(rel)) = (last, fault, &primary_last) {
                self.damage(rel, fault)?;
            } else {
                self.write_index()?;
            }
        }
        Ok(())
    }

    fn damage(&mut self, rel: &str, fault: Fault) -> Result<()> {
        let path = self.card.join(rel);
        let mut b = fs::read(&path)?;
        let len = b.len();
        match fault {
            Fault::Truncate => b.truncate(len * 3 / 5),
            Fault::ZeroLength => b.clear(),
            Fault::ZeroFill => b[len / 3..len * 2 / 3].fill(0),
        }
        let local = self.files[rel].device_local;
        fs::write(&path, b)?;
        self.set_mtime(&path, local)?;
        if let Some(o) = self.files.get_mut(rel) {
            o.fault = Some(fault);
        }
        Ok(())
    }

    fn write_index(&mut self) -> Result<()> {
        let Some(index) = &self.spec.index else {
            return Ok(());
        };
        let mut body = String::new();
        for (p, o) in &self.files {
            if o.role != "index" {
                let size = fs::metadata(self.card.join(p))?.len();
                writeln!(body, "{p}\t{size}")?;
            }
        }
        let path = self.card.join(&index.path);
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&path, body)?;
        let local = self.local(self.now)?;
        self.set_mtime(&path, local)?;
        self.files.insert(
            index.path.clone(),
            Origin {
                role: "index",
                kind: None,
                take: None,
                take_kind: None,
                chapter: None,
                clock_session: self.clock_session,
                true_start: self.now,
                device_local: local,
                embedded_time: None,
                fault: None,
                markers: Vec::new(),
            },
        );
        Ok(())
    }

    fn format(&mut self, counted: bool) -> Result<()> {
        for e in fs::read_dir(&self.card)? {
            let p = e?.path();
            if p.is_dir() {
                fs::remove_dir_all(&p)?;
            } else {
                fs::remove_file(&p)?;
            }
        }
        self.files.clear();
        if counted {
            self.formats += 1;
        }
        if self.spec.naming.on_format == OnFormat::Reset {
            self.counter = self.spec.naming.counter_start;
            self.dir = self.spec.naming.dir_start;
            self.in_dir = 0;
        }
        for d in &self.spec.skeleton {
            fs::create_dir_all(self.card.join(d))?;
        }
        self.write_index()
    }

    fn place(&mut self, rel: &str, f: &FileSpec) -> Result<()> {
        if let Some(dir) = rel.strip_suffix('/') {
            fs::create_dir_all(self.card.join(dir))?;
            return Ok(());
        }
        let local = self.local(self.now)?;
        let origin = Origin {
            role: "placed",
            kind: Some(f.kind),
            take: None,
            take_kind: None,
            chapter: None,
            clock_session: self.clock_session,
            true_start: self.now,
            device_local: local,
            embedded_time: if f.kind == Kind::Video && carries_time(f) {
                self.meta_time(local)?
            } else {
                None
            },
            fault: None,
            markers: Vec::new(),
        };
        self.write(rel, f, origin, 1.0, &[])
    }

    fn snapshot(&self, name: &str) -> Result<PathBuf> {
        let dir = self.out.join(name);
        let card = dir.join("card");
        let (mut dirs, mut files) = (Vec::new(), Vec::new());
        for e in walkdir::WalkDir::new(&self.card).sort_by_file_name() {
            let e = e?;
            let rel = e.path().strip_prefix(&self.card)?;
            let to = card.join(rel);
            let rel = rel.to_string_lossy().into_owned();
            if e.file_type().is_dir() {
                fs::create_dir_all(&to)?;
                if !rel.is_empty() {
                    dirs.push(rel);
                }
            } else {
                fs::copy(e.path(), &to)?;
                let mtime = fs::metadata(e.path())?.modified()?;
                fs::File::options()
                    .write(true)
                    .open(&to)?
                    .set_modified(mtime)?;
                let origin = self
                    .files
                    .get(&rel)
                    .with_context(|| format!("{rel}: file without origin"))?;
                let bytes = fs::read(e.path())?;
                files.push((
                    rel,
                    bytes.len() as u64,
                    blake3::hash(&bytes).to_hex().to_string(),
                    origin,
                ));
            }
        }
        let serial_hash =
            blake3::hash(format!("{}/serial/{}", self.spec.seed, self.formats).as_bytes());
        let sh = serial_hash.to_hex();
        let truth = Truth {
            scenario: &self.spec.name,
            snapshot: name,
            true_time: self.now,
            filesystem: &self.spec.storage.filesystem,
            label: &self.spec.storage.label,
            volume_serial: format!("{}-{}", &sh[..4], &sh[4..8]).to_uppercase(),
            mtime_resolution_ms: u64::try_from(self.mtime_resolution().as_millis())?,
            dirs,
            files: files
                .iter()
                .map(|(path, size, blake3, origin)| TruthFile {
                    path,
                    size: *size,
                    blake3: blake3.clone(),
                    origin,
                })
                .collect(),
        };
        fs::write(
            dir.join("truth.json"),
            serde_json::to_string_pretty(&truth)? + "\n",
        )?;
        Ok(dir)
    }
}
