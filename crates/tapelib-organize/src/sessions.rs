//! Conservative occurrence-based clock sessions & drift modeling (`docs/content-analysis.md` seam 2).
//!
//! Key guarantees:
//! - Two identical camera models on separate cards/directories NEVER merge into one device.
//! - Repeated overlapping reads of the same unformatted card DO share provisional device identity.
//! - Recording order uses independent filename/counter/overlap evidence — never circularly sorting
//!   by the raw clock whose backward jumps we are detecting.
//! - Linear drift is fitted ONLY when two anchors are sufficiently separated relative to their
//!   combined uncertainty.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tapelib_core::event::{MediaPointRef, OccurrenceKey};
use tapelib_core::id::ContentId;

use crate::FileFact;
use crate::time::{RawTime, raw_time};

/// Conservative device identity for clock session grouping.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum DeviceKey {
    /// Stable hardware identity backed by a verified non-placeholder serial number.
    Identified {
        make: String,
        model: String,
        serial: String,
    },
    /// Provisional identity anchored to an earliest recording occurrence + recording root;
    /// merges across ingests ONLY when non-empty primary recordings overlap.
    Provisional {
        anchor: OccurrenceKey,
        recording_root: String,
    },
}

impl DeviceKey {
    #[must_use]
    pub fn display_id(&self) -> String {
        match self {
            Self::Identified {
                make,
                model,
                serial,
            } => format!("{make}:{model}:{serial}"),
            Self::Provisional {
                anchor,
                recording_root,
            } => format!("provisional:{}:{recording_root}", anchor.ingest),
        }
    }
}

/// Why a new [`ClockSession`] started at its first occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum BoundaryReason {
    Initial,
    ClockBackwardJump,
    RecordingOverlap,
    MeasurementConflict,
}

/// Confidence that a session's members belong to one uninterrupted clock run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum SessionConfidence {
    High,
    Tentative,
    Ambiguous,
}

/// Unified clock measurement model shared by QR/audio markers and audio-fingerprint sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ClockMeasurement {
    /// Absolute UTC anchor from a marker seen at `media_us` inside `occurrence`.
    Absolute {
        occurrence: OccurrenceKey,
        content: ContentId,
        media_us: i64,
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = DateTime))]
        true_time: Timestamp,
        uncertainty_us: u64,
        decision_seq: Option<u64>,
    },
    /// Relative sync relationship (e.g. audio fingerprint match): point `a` and `b` occurred
    /// simultaneously; establishes relative alignment without fabricating UTC.
    Relative {
        a: MediaPointRef,
        b: MediaPointRef,
        uncertainty_us: u64,
        decision_seq: Option<u64>,
    },
}

/// Fitted linear or constant clock offset model for one [`ClockSession`].
///
/// Preserves Tapelib's positive-ahead sign convention: `offset = device_time - true_time`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClockModel {
    /// Reference device timestamp (interpreted as UTC instant) where `offset_us` applies.
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = DateTime))]
    pub reference_device: Timestamp,
    /// `device_time - true_time` at `reference_device`, in microseconds.
    pub offset_us: i64,
    /// Optional oscillator drift in ppm (positive = device runs fast).
    /// Fitted only when anchors are sufficiently separated relative to uncertainty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_ppm: Option<f64>,
    pub uncertainty_ms: u64,
    #[serde(default)]
    pub measurements: Vec<u64>,
}

impl ClockModel {
    /// Corrects a raw device instant `device_instant` back to true UTC time.
    #[must_use]
    pub fn correct(&self, device_instant: Timestamp) -> Timestamp {
        let delta_us = device_instant
            .duration_since(self.reference_device)
            .as_micros();
        let true_ref_us =
            i128::from(self.reference_device.as_microsecond()) - i128::from(self.offset_us);
        let corrected_us = if let Some(ppm) = self.drift_ppm {
            let scale = 1.0 + ppm / 1_000_000.0;
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let adjusted_delta = (delta_us as f64 / scale).round() as i128;
            true_ref_us + adjusted_delta
        } else {
            true_ref_us + delta_us
        };
        #[allow(clippy::cast_possible_truncation)]
        Timestamp::from_microsecond(corrected_us as i64).unwrap_or(device_instant)
    }
}

/// One continuous clock run of a device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClockSession {
    pub id: String,
    pub device: DeviceKey,
    pub first: OccurrenceKey,
    pub members: Vec<OccurrenceKey>,
    pub contents: Vec<ContentId>,
    pub boundary: BoundaryReason,
    pub confidence: SessionConfidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ClockModel>,
}

fn clean_serial(s: Option<&str>) -> Option<String> {
    let v = s?.trim();
    if v.len() < 4 {
        return None;
    }
    let low = v.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "unknown" | "none" | "n/a" | "na" | "default" | "serial" | "0000" | "00000000" | "12345678"
    ) || v.chars().all(|c| c == '0' || c == 'f' || c == 'F')
    {
        return None;
    }
    Some(v.to_owned())
}

fn recording_root(path: &str) -> String {
    let mut parts = path.split('/').filter(|p| !p.is_empty());
    let first = parts.next().unwrap_or("");
    let second = parts.next();
    if second.is_none() {
        String::new()
    } else {
        first.to_owned()
    }
}

/// Extracts a generic trailing numeric recording counter from a filename stem
/// (e.g. `DCIM/C0012.MP4` -> `Some(("c", 12))`, `DJI_0042.MP4` -> `Some(("dji_", 42))`).
fn parse_counter(path: &str) -> Option<(String, u64)> {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    let digit_start = stem
        .bytes()
        .rposition(|b| !b.is_ascii_digit())
        .map_or(0, |i| i + 1);
    let digits = &stem[digit_start..];
    if digits.is_empty() || digits.len() > 10 {
        return None;
    }
    let num: u64 = digits.parse().ok()?;
    let prefix = stem[..digit_start].to_ascii_lowercase();
    Some((prefix, num))
}

fn raw_as_utc_instant(raw: &RawTime) -> Option<Timestamp> {
    jiff::tz::TimeZone::UTC.to_timestamp(raw.civil).ok()
}

/// Infers conservative occurrence-based [`ClockSession`]s across sealed manifest [`FileFact`]s
/// and fits [`ClockModel`]s from accepted [`ClockMeasurement`]s.
#[must_use]
pub fn infer_clock_sessions(
    files: &[FileFact],
    measurements: &[ClockMeasurement],
) -> Vec<ClockSession> {
    // Filter to non-empty media files.
    let media: Vec<&FileFact> = files.iter().filter(|f| f.size > 0).collect();
    if media.is_empty() {
        return Vec::new();
    }

    // Step 1: Partition into provisional roots per (ingest, recording_root) or verified serials.
    let mut identified_groups: BTreeMap<DeviceKey, Vec<&FileFact>> = BTreeMap::new();
    let mut provisional_roots: BTreeMap<(tapelib_core::id::IngestId, String), Vec<&FileFact>> =
        BTreeMap::new();

    for f in media {
        let serial = f
            .probe
            .as_ref()
            .and_then(|p| p.text("serial").or_else(|| p.text("camera_serial")))
            .and_then(|s| clean_serial(Some(s)));
        if let Some(serial) = serial {
            let make = f
                .probe
                .as_ref()
                .and_then(|p| p.text("make"))
                .unwrap_or("unknown")
                .trim()
                .to_owned();
            let model = f
                .probe
                .as_ref()
                .and_then(|p| p.text("model"))
                .unwrap_or("unknown")
                .trim()
                .to_owned();
            identified_groups
                .entry(DeviceKey::Identified {
                    make,
                    model,
                    serial,
                })
                .or_default()
                .push(f);
        } else {
            let root = recording_root(&f.path);
            provisional_roots
                .entry((f.ingest, root))
                .or_default()
                .push(f);
        }
    }

    // Step 2: Merge provisional roots ONLY when non-empty primary ContentIds overlap across reads
    // (repeated unformatted card reads). Separate cards with identical models stay disjoint!
    let mut root_keys: Vec<(tapelib_core::id::IngestId, String)> =
        provisional_roots.keys().cloned().collect();
    root_keys.sort();

    let mut components: Vec<(DeviceKey, Vec<&FileFact>, BTreeSet<ContentId>)> = Vec::new();
    for rk in root_keys {
        let group = &provisional_roots[&rk];
        let cids: BTreeSet<ContentId> = group.iter().map(|f| f.content).collect();
        if let Some((_, existing_files, existing_cids)) = components
            .iter_mut()
            .find(|(_, _, ec)| !ec.is_disjoint(&cids))
        {
            for &f in group {
                if !existing_cids.contains(&f.content) {
                    existing_files.push(f);
                    existing_cids.insert(f.content);
                }
            }
        } else {
            let first = group[0];
            let anchor = OccurrenceKey {
                ingest: first.ingest,
                path: first.path.as_bytes().to_vec(),
            };
            components.push((
                DeviceKey::Provisional {
                    anchor,
                    recording_root: rk.1,
                },
                group.clone(),
                cids,
            ));
        }
    }

    let mut all_groups: Vec<(DeviceKey, Vec<&FileFact>)> = identified_groups.into_iter().collect();
    for (dev, fs, _) in components {
        all_groups.push((dev, fs));
    }

    // Step 3: For each device group, order by recording sequence (not raw clock!) and split
    // sessions on backward jumps / implausible overlaps.
    let mut sessions = Vec::new();
    for (device, mut group) in all_groups {
        // Dedup identical content IDs keeping earliest ingest occurrence.
        group.sort_by(|a, b| a.content.cmp(&b.content).then(a.ingest.cmp(&b.ingest)));
        group.dedup_by(|b, a| a.content == b.content);

        // Check whether the group shares a consistent numeric filename counter sequence.
        let counters: Vec<Option<(String, u64)>> =
            group.iter().map(|f| parse_counter(&f.path)).collect();
        let all_numbered = counters.iter().all(Option::is_some);
        let single_prefix = all_numbered
            && counters
                .iter()
                .filter_map(|c| c.as_ref().map(|(p, _)| p))
                .collect::<BTreeSet<_>>()
                .len()
                == 1;

        let confidence = if single_prefix {
            group.sort_by_key(|f| {
                (
                    parse_counter(&f.path).map_or(u64::MAX, |(_, n)| n),
                    f.ingest,
                    f.path.clone(),
                )
            });
            SessionConfidence::High
        } else {
            group.sort_by(|a, b| a.ingest.cmp(&b.ingest).then(a.path.cmp(&b.path)));
            SessionConfidence::Tentative
        };

        // Split into continuous clock sessions.
        // Conservative tolerance: 3 seconds accounts for 1s MP4 / 2s FAT quantization.
        let precision_tol_s = 3.0_f64;
        let mut current: Vec<&FileFact> = Vec::new();
        let mut current_reason = BoundaryReason::Initial;

        for f in group {
            if let Some(&prev) = current.last() {
                let prev_t = raw_time(prev).and_then(|r| raw_as_utc_instant(&r));
                let next_t = raw_time(f).and_then(|r| raw_as_utc_instant(&r));
                let prev_dur = prev
                    .probe
                    .as_ref()
                    .and_then(|p| p.num("duration_s"))
                    .unwrap_or(0.0);

                if let (Some(pt), Some(nt)) = (prev_t, next_t) {
                    let gap_s = nt.duration_since(pt).as_secs_f64();
                    let split = if gap_s < -precision_tol_s {
                        Some(BoundaryReason::ClockBackwardJump)
                    } else if single_prefix
                        && prev_dur > precision_tol_s * 2.0
                        && gap_s < prev_dur - precision_tol_s
                    {
                        Some(BoundaryReason::RecordingOverlap)
                    } else {
                        None
                    };
                    if let Some(reason) = split {
                        sessions.push(build_session(
                            &device,
                            &current,
                            current_reason,
                            confidence,
                            measurements,
                        ));
                        current.clear();
                        current_reason = reason;
                    }
                }
            }
            current.push(f);
        }
        if !current.is_empty() {
            sessions.push(build_session(
                &device,
                &current,
                current_reason,
                confidence,
                measurements,
            ));
        }
    }

    sessions
}

fn build_session(
    device: &DeviceKey,
    members: &[&FileFact],
    boundary: BoundaryReason,
    confidence: SessionConfidence,
    measurements: &[ClockMeasurement],
) -> ClockSession {
    let first = OccurrenceKey {
        ingest: members[0].ingest,
        path: members[0].path.as_bytes().to_vec(),
    };
    let occs: Vec<OccurrenceKey> = members
        .iter()
        .map(|f| OccurrenceKey {
            ingest: f.ingest,
            path: f.path.as_bytes().to_vec(),
        })
        .collect();
    let contents: Vec<ContentId> = members.iter().map(|f| f.content).collect();
    let id = format!("sess:{}:{}", device.display_id(), members[0].content);

    // Collect absolute anchors matching any member of this session.
    let mut anchors: Vec<(Timestamp, Timestamp, u64, Option<u64>)> = Vec::new();
    for m in measurements {
        if let ClockMeasurement::Absolute {
            content,
            media_us,
            true_time,
            uncertainty_us,
            decision_seq,
            ..
        } = m
            && let Some(member) = members.iter().find(|f| f.content == *content)
            && let Some(raw) = raw_time(member).and_then(|r| raw_as_utc_instant(&r))
        {
            let dev_at_marker = raw + SignedDuration::from_micros(*media_us);
            anchors.push((dev_at_marker, *true_time, *uncertainty_us, *decision_seq));
        }
    }

    let model = fit_clock_model(&anchors);

    ClockSession {
        id,
        device: device.clone(),
        first,
        members: occs,
        contents,
        boundary,
        confidence,
        model,
    }
}

/// Fits a constant-offset or linear-drift [`ClockModel`] from `(device_instant, true_time, uncertainty_us, decision_seq)` anchors.
///
/// Only fits oscillator drift when the temporal separation between the earliest and latest
/// anchors is at least `max(60 s, 20 * combined_uncertainty)`.
#[must_use]
pub fn fit_clock_model(anchors: &[(Timestamp, Timestamp, u64, Option<u64>)]) -> Option<ClockModel> {
    if anchors.is_empty() {
        return None;
    }
    let mut sorted = anchors.to_vec();
    sorted.sort_by_key(|a| a.1);
    let seqs: Vec<u64> = sorted.iter().filter_map(|a| a.3).collect();

    let first = sorted[0];
    let last = sorted[sorted.len() - 1];
    #[allow(clippy::cast_possible_truncation)]
    let first_offset_us = first.0.duration_since(first.1).as_micros() as i64;

    if sorted.len() == 1 {
        return Some(ClockModel {
            reference_device: first.0,
            offset_us: first_offset_us,
            drift_ppm: None,
            uncertainty_ms: (first.2 / 1000).max(1),
            measurements: seqs,
        });
    }

    let dt_true_us = last.1.duration_since(first.1).as_micros();
    let combined_unc_us = i128::from(first.2.saturating_add(last.2));
    let min_sep_us = (60_000_000_i128).max(combined_unc_us * 20);

    if dt_true_us >= min_sep_us {
        let dt_dev_us = last.0.duration_since(first.0).as_micros();
        #[allow(clippy::cast_precision_loss)]
        let ratio = dt_dev_us as f64 / dt_true_us as f64;
        let drift_ppm = (ratio - 1.0) * 1_000_000.0;
        // Sanity cap: reject absurd crystal drift (> 50,000 ppm = 5%) as likely unsplit session.
        let fitted_drift =
            (drift_ppm.is_finite() && drift_ppm.abs() <= 50_000.0).then_some(drift_ppm);
        Some(ClockModel {
            reference_device: first.0,
            offset_us: first_offset_us,
            drift_ppm: fitted_drift,
            uncertainty_ms: ((first.2.max(last.2)) / 1000).max(1),
            measurements: seqs,
        })
    } else {
        // Too close together to separate crystal drift from timestamp quantization: median offset.
        let mut offsets: Vec<i64> = sorted
            .iter()
            .map(|(d, t, _, _)| {
                #[allow(clippy::cast_possible_truncation)]
                let o = d.duration_since(*t).as_micros() as i64;
                o
            })
            .collect();
        offsets.sort_unstable();
        let median_offset = offsets[offsets.len() / 2];
        let max_unc = sorted.iter().map(|a| a.2).max().unwrap_or(1000);
        Some(ClockModel {
            reference_device: first.0,
            offset_us: median_offset,
            drift_ppm: None,
            uncertainty_ms: (max_unc / 1000).max(1),
            measurements: seqs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapelib_core::id::IngestId;
    use tapelib_media::Probe;
    use tapelib_media::field::{TimeVal, Val};

    fn mk_fact(
        ingest: IngestId,
        path: &str,
        bytes: &[u8],
        create_time: &str,
        duration_s: f64,
        serial: Option<&str>,
    ) -> FileFact {
        let mut fields = BTreeMap::new();
        fields.insert(
            "create_time".into(),
            Val::Time(TimeVal {
                digits: create_time.into(),
                offset_min: None,
            }),
        );
        fields.insert("duration_s".into(), Val::Num(duration_s));
        fields.insert("make".into(), Val::Text("DJI".into()));
        fields.insert("model".into(), Val::Text("OsmoAction".into()));
        if let Some(s) = serial {
            fields.insert("serial".into(), Val::Text(s.into()));
        }
        FileFact {
            ingest,
            path: path.into(),
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
            mtime_ns: None,
            ingested_at: "2026-12-20T00:00:00Z".parse().unwrap(),
            probe: Some(Probe {
                fields,
                readers: vec!["test".into()],
                errors: Vec::new(),
            }),
            carrier_label: Some("SDCARD".into()),
        }
    }

    #[test]
    fn identical_camera_models_on_separate_cards_stay_independent_while_repeated_reads_merge() {
        let ing1 = IngestId::new("2026-12-19T10:00:00Z".parse().unwrap());
        let ing2 = IngestId::new("2026-12-19T12:00:00Z".parse().unwrap());
        let ing3 = IngestId::new("2026-12-19T14:00:00Z".parse().unwrap());

        // Card A read twice (clip 1 overlaps, clip 2 added on read 2)
        let a1 = mk_fact(
            ing1,
            "DCIM/DJI_0001.MP4",
            b"a1",
            "2026-12-19T09:00:00",
            10.0,
            None,
        );
        let a1_dup = mk_fact(
            ing2,
            "DCIM/DJI_0001.MP4",
            b"a1",
            "2026-12-19T09:00:00",
            10.0,
            None,
        );
        let a2 = mk_fact(
            ing2,
            "DCIM/DJI_0002.MP4",
            b"a2",
            "2026-12-19T09:05:00",
            10.0,
            None,
        );
        // Card B from identical camera model (no overlapping files!)
        let b1 = mk_fact(
            ing3,
            "DCIM/DJI_0001.MP4",
            b"b1",
            "2026-12-19T09:00:00",
            10.0,
            None,
        );

        let sessions = infer_clock_sessions(&[a1, a1_dup, a2, b1], &[]);
        assert_eq!(sessions.len(), 2, "must keep separate card independent");
        let sizes: Vec<usize> = sessions.iter().map(|s| s.contents.len()).collect();
        assert!(sizes.contains(&2) && sizes.contains(&1));
    }

    #[test]
    fn clock_reset_splits_sessions_and_separated_markers_recover_drift() {
        let ing = IngestId::new("2026-12-19T18:00:00Z".parse().unwrap());
        // Session 1: C0001 at 2000-01-01T00:00:00, C0002 at 2000-01-01T01:00:00.36 (100 ppm fast!)
        // Session 2: C0003 resets backwards to 2000-01-01T00:00:00!
        let f1 = mk_fact(
            ing,
            "DCIM/C0001.MP4",
            b"f1",
            "2000-01-01T00:00:00",
            15.0,
            Some("SER9999"),
        );
        let f2 = mk_fact(
            ing,
            "DCIM/C0002.MP4",
            b"f2",
            "2000-01-01T01:00:00",
            15.0,
            Some("SER9999"),
        );
        let f3 = mk_fact(
            ing,
            "DCIM/C0003.MP4",
            b"f3",
            "2000-01-01T00:00:00",
            15.0,
            Some("SER9999"),
        );

        let t1: Timestamp = "2026-12-19T14:00:00Z".parse().unwrap();
        // True elapsed = 3600s, device elapsed = 3600s + 0.36s (100 ppm fast)
        let t2: Timestamp = "2026-12-19T14:59:59.640Z".parse().unwrap();

        let m1 = ClockMeasurement::Absolute {
            occurrence: OccurrenceKey {
                ingest: ing,
                path: b"DCIM/C0001.MP4".to_vec(),
            },
            content: f1.content,
            media_us: 0,
            true_time: t1,
            uncertainty_us: 100_000,
            decision_seq: Some(10),
        };
        let m2 = ClockMeasurement::Absolute {
            occurrence: OccurrenceKey {
                ingest: ing,
                path: b"DCIM/C0002.MP4".to_vec(),
            },
            content: f2.content,
            media_us: 0,
            true_time: t2,
            uncertainty_us: 100_000,
            decision_seq: Some(11),
        };

        let sessions = infer_clock_sessions(&[f1, f2, f3], &[m1, m2]);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].boundary, BoundaryReason::Initial);
        assert_eq!(sessions[1].boundary, BoundaryReason::ClockBackwardJump);
        let model = sessions[0].model.as_ref().expect("session 0 fitted");
        let ppm = model.drift_ppm.expect("drift fitted over 1h span");
        assert!((ppm - 100.0).abs() < 1.0, "expected ~100 ppm, got {ppm}");
        assert!(
            sessions[1].model.is_none(),
            "reset session must not inherit pre-reset model"
        );
    }
}
