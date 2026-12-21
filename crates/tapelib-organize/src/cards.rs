//! SD card session inference from uploaded/ingested file overlaps and carrier facts.
//!
//! Core rule: **a formatted card is technically a new card.**
//! - When an ingest contains non-empty files (`size > 0`) whose `ContentId` already appeared on an
//!   earlier ingest, those old files are still on the card → the ingest is inferred as a
//!   continuation (or duplicate read) of that **same unformatted card session**.
//! - When an ingest has **0 overlapping non-empty files** with any earlier ingest, it starts a
//!   **new card session** — even if hardware identifiers (`sd_cid`, `volume_serial`) match an
//!   earlier card (in which case it is marked [`CardReadStatus::FormattedNewCard`] with a link to
//!   the prior session it was formatted from).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::CarrierFacts;
use tapelib_core::protection::Level;
use tapelib_media::{MediaInspection, Probe};

use crate::camera::{CameraInference, detect_card_structure, infer_card_camera};

/// One file belonging to an ingest, used as input to card inference.
#[derive(Debug, Clone)]
pub struct CardFileFact {
    pub path: String,
    pub size: u64,
    pub content: Option<ContentId>,
    pub probe: Option<Probe>,
    pub media: Option<MediaInspection>,
}

/// One sealed ingest as input to card session inference.
#[derive(Debug, Clone)]
pub struct IngestCardInput {
    pub id: IngestId,
    pub source_kind: String,
    pub detected_at: String,
    pub carrier: CarrierFacts,
    pub level: Option<Level>,
    pub files: Vec<CardFileFact>,
}

/// How a single ingest (or pending upload) relates to previously seen SD cards.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CardReadStatus {
    /// First time these files have been seen; starts a new card session.
    NewCard,
    /// Same hardware/volume identifier as a previous card, but 0 old files remain → formatted, so
    /// treated as a brand-new card session.
    FormattedNewCard,
    /// Old files from an earlier ingest are still on the card, plus new files were recorded.
    UnformattedContinuation,
    /// Every non-empty file was already present on an earlier read of this card (0 new files).
    DuplicateRead,
    /// Pre-hash preview (paths inspected for camera/structure; content hashes not computed yet).
    PendingHash,
}

/// One read (ingest) belonging to an inferred card session.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardIngestStep {
    pub ingest_id: IngestId,
    pub detected_at: String,
    pub source_kind: String,
    pub carrier_label: Option<String>,
    pub status: CardReadStatus,
    pub total_files: usize,
    pub new_files: usize,
    pub old_files_still_on_card: usize,
    pub exact_path_matches: usize,
    pub removed_since_previous: usize,
    pub level: Option<Level>,
}

/// An inferred SD card session (one format-cycle of a card).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardSession {
    /// Stable ID of this card session (its first ingest's ID).
    pub id: IngestId,
    pub label: String,
    pub camera: Option<CameraInference>,
    pub card_structure: Option<String>,
    /// If this card shares a hardware `sd_cid`/`volume_serial` with an earlier card session yet
    /// had 0 old files remaining, points to that earlier session (proving it was formatted).
    pub formatted_from: Option<IngestId>,
    pub first_seen: String,
    pub last_seen: String,
    pub total_unique_files: usize,
    pub total_bytes: u64,
    pub latest_level: Option<Level>,
    pub carrier: CarrierFacts,
    pub ingests: Vec<CardIngestStep>,
}

/// Candidate file sent by an uploader (browser/desktop) before or after hashing.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadFileCandidate {
    pub path: String,
    pub size: u64,
    #[serde(default)]
    pub content: Option<ContentId>,
}

/// Request payload for `POST /v1/cards/infer`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadInferRequest {
    pub files: Vec<UploadFileCandidate>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub sd_cid: Option<String>,
    #[serde(default)]
    pub volume_serial: Option<String>,
}

/// Live inference result for a pending upload (before or after hashing).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadCardInference {
    pub status: CardReadStatus,
    pub matched_card_id: Option<IngestId>,
    pub matched_card_label: Option<String>,
    pub formatted_from_card_id: Option<IngestId>,
    pub total_files: usize,
    pub hashed_files: usize,
    pub old_files_still_on_card: usize,
    pub new_files: usize,
    pub exact_path_matches: usize,
    pub overlapping_ingests: Vec<IngestId>,
    pub camera: Option<CameraInference>,
    pub card_structure: Option<String>,
    pub suggested_label: Option<String>,
    pub summary: String,
}

fn non_empty_contents(files: &[CardFileFact]) -> BTreeMap<ContentId, BTreeSet<&str>> {
    let mut out: BTreeMap<ContentId, BTreeSet<&str>> = BTreeMap::new();
    for f in files {
        if f.size > 0
            && let Some(c) = f.content
        {
            out.entry(c).or_default().insert(f.path.as_str());
        }
    }
    out
}

fn hardware_match(a: &CarrierFacts, b: &CarrierFacts) -> bool {
    if let (Some(x), Some(y)) = (&a.sd_cid, &b.sd_cid)
        && !x.is_empty()
        && x == y
    {
        return true;
    }
    if let (Some(x), Some(y)) = (&a.volume_serial, &b.volume_serial)
        && !x.is_empty()
        && x == y
    {
        return true;
    }
    false
}

struct SessionState<'a> {
    session: CardSession,
    /// All non-empty contents ever seen on this card session → paths seen.
    seen_contents: BTreeMap<ContentId, BTreeSet<String>>,
    /// Size per unique content ID seen on this card session.
    content_sizes: BTreeMap<ContentId, u64>,
    /// Non-empty contents present in the immediately previous ingest of this session.
    last_ingest_contents: BTreeSet<ContentId>,
    /// Files for camera inference across the whole card session.
    camera_inputs: Vec<(&'a str, Option<&'a Probe>, Option<&'a MediaInspection>)>,
    all_paths: Vec<&'a str>,
}

/// Infers SD card sessions across a list of sealed ingests (ordered chronologically by ID).
#[must_use]
pub fn infer_cards(ingests: &[IngestCardInput]) -> Vec<CardSession> {
    let mut sorted: Vec<&IngestCardInput> = ingests.iter().collect();
    sorted.sort_by_key(|i| i.id);

    let mut sessions: Vec<SessionState<'_>> = Vec::new();

    for ing in sorted {
        let cur = non_empty_contents(&ing.files);
        let cur_set: BTreeSet<ContentId> = cur.keys().copied().collect();

        // Find the existing session with the strongest non-empty file overlap.
        let mut best_match: Option<(usize, usize, usize)> = None; // (idx, overlap_contents, exact_path_matches)
        for (idx, st) in sessions.iter().enumerate() {
            let mut overlap = 0usize;
            let mut exact = 0usize;
            for (cid, paths) in &cur {
                if let Some(prev_paths) = st.seen_contents.get(cid) {
                    overlap += 1;
                    if paths.iter().any(|p| prev_paths.contains(*p)) {
                        exact += 1;
                    }
                }
            }
            if overlap > 0 {
                let better = match best_match {
                    None => true,
                    Some((b_idx, b_ov, b_ex)) => (overlap, exact, idx) > (b_ov, b_ex, b_idx),
                };
                if better {
                    best_match = Some((idx, overlap, exact));
                }
            }
        }

        if let Some((idx, overlap, exact)) = best_match {
            let st = &mut sessions[idx];
            let new_files = cur_set.len().saturating_sub(overlap);
            let removed = st
                .last_ingest_contents
                .iter()
                .filter(|c| !cur_set.contains(c))
                .count();
            let status = if new_files == 0 {
                CardReadStatus::DuplicateRead
            } else {
                CardReadStatus::UnformattedContinuation
            };
            st.session.last_seen.clone_from(&ing.detected_at);
            st.session.latest_level = ing.level;
            if st.session.carrier.label.is_none() && ing.carrier.label.is_some() {
                st.session.carrier.label.clone_from(&ing.carrier.label);
            }
            st.session.ingests.push(CardIngestStep {
                ingest_id: ing.id,
                detected_at: ing.detected_at.clone(),
                source_kind: ing.source_kind.clone(),
                carrier_label: ing.carrier.label.clone(),
                status,
                total_files: ing.files.len(),
                new_files,
                old_files_still_on_card: overlap,
                exact_path_matches: exact,
                removed_since_previous: removed,
                level: ing.level,
            });
            for f in &ing.files {
                st.all_paths.push(f.path.as_str());
                st.camera_inputs
                    .push((f.path.as_str(), f.probe.as_ref(), f.media.as_ref()));
                if f.size > 0
                    && let Some(c) = f.content
                {
                    st.seen_contents
                        .entry(c)
                        .or_default()
                        .insert(f.path.clone());
                    st.content_sizes.entry(c).or_insert(f.size);
                }
            }
            st.last_ingest_contents = cur_set;
        } else {
            // 0 overlapping non-empty files → ALWAYS a new card session (a formatted card is
            // technically a new card). Check if hardware ID matches an earlier session to mark it
            // as formatted rather than brand-new.
            let formatted_from = sessions
                .iter()
                .rev()
                .find(|st| hardware_match(&st.session.carrier, &ing.carrier))
                .map(|st| st.session.id);
            let status = if formatted_from.is_some() {
                CardReadStatus::FormattedNewCard
            } else {
                CardReadStatus::NewCard
            };

            let mut seen_contents: BTreeMap<ContentId, BTreeSet<String>> = BTreeMap::new();
            let mut content_sizes: BTreeMap<ContentId, u64> = BTreeMap::new();
            let mut camera_inputs = Vec::with_capacity(ing.files.len());
            let mut all_paths = Vec::with_capacity(ing.files.len());
            for f in &ing.files {
                all_paths.push(f.path.as_str());
                camera_inputs.push((f.path.as_str(), f.probe.as_ref(), f.media.as_ref()));
                if f.size > 0
                    && let Some(c) = f.content
                {
                    seen_contents.entry(c).or_default().insert(f.path.clone());
                    content_sizes.entry(c).or_insert(f.size);
                }
            }

            let step = CardIngestStep {
                ingest_id: ing.id,
                detected_at: ing.detected_at.clone(),
                source_kind: ing.source_kind.clone(),
                carrier_label: ing.carrier.label.clone(),
                status,
                total_files: ing.files.len(),
                new_files: cur_set.len(),
                old_files_still_on_card: 0,
                exact_path_matches: 0,
                removed_since_previous: 0,
                level: ing.level,
            };

            sessions.push(SessionState {
                session: CardSession {
                    id: ing.id,
                    label: String::new(),
                    camera: None,
                    card_structure: None,
                    formatted_from,
                    first_seen: ing.detected_at.clone(),
                    last_seen: ing.detected_at.clone(),
                    total_unique_files: 0,
                    total_bytes: 0,
                    latest_level: ing.level,
                    carrier: ing.carrier.clone(),
                    ingests: vec![step],
                },
                seen_contents,
                content_sizes,
                last_ingest_contents: cur_set,
                camera_inputs,
                all_paths,
            });
        }
    }

    sessions
        .into_iter()
        .map(|mut st| {
            st.session.camera = infer_card_camera(&st.camera_inputs);
            st.session.card_structure = detect_card_structure(st.all_paths.iter().copied());
            st.session.total_unique_files = st.content_sizes.len();
            st.session.total_bytes = st.content_sizes.values().sum();
            let short = st.session.id.to_string();
            let short = &short[..short.len().min(10)];
            st.session.label = st
                .session
                .carrier
                .label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| st.session.camera.as_ref().map(|c| c.name.clone()))
                .or_else(|| st.session.card_structure.clone())
                .unwrap_or_else(|| format!("Card {short}"));
            st.session
        })
        .collect()
}

/// Infers SD card identity and camera for a pending upload against existing sealed ingests.
///
/// Works both *before* hashing (path/structure camera inference, returning `PendingHash`) and
/// *after* hashing (exact `ContentId` overlap check to tell whether old files are still on the
/// card or the card is new/formatted).
#[must_use]
pub fn infer_upload(existing: &[IngestCardInput], req: &UploadInferRequest) -> UploadCardInference {
    let cards = infer_cards(existing);
    let paths: Vec<&str> = req.files.iter().map(|f| f.path.as_str()).collect();
    let card_structure = detect_card_structure(paths.iter().copied());

    // Build lookup of existing card sessions' contents & metadata probes.
    let mut card_by_ingest: BTreeMap<IngestId, usize> = BTreeMap::new();
    for (idx, c) in cards.iter().enumerate() {
        for step in &c.ingests {
            card_by_ingest.insert(step.ingest_id, idx);
        }
    }

    let mut card_contents: Vec<BTreeMap<ContentId, BTreeSet<&str>>> =
        vec![BTreeMap::new(); cards.len()];
    let mut content_ingests: BTreeMap<ContentId, BTreeSet<IngestId>> = BTreeMap::new();
    let mut content_probes: BTreeMap<ContentId, (&Probe, Option<&MediaInspection>)> =
        BTreeMap::new();
    for ing in existing {
        let Some(&c_idx) = card_by_ingest.get(&ing.id) else {
            continue;
        };
        for f in &ing.files {
            if f.size > 0
                && let Some(cid) = f.content
            {
                card_contents[c_idx]
                    .entry(cid)
                    .or_default()
                    .insert(f.path.as_str());
                content_ingests.entry(cid).or_default().insert(ing.id);
                if let Some(p) = &f.probe {
                    content_probes.entry(cid).or_insert((p, f.media.as_ref()));
                }
            }
        }
    }

    let camera_inputs: Vec<(&str, Option<&Probe>, Option<&MediaInspection>)> = req
        .files
        .iter()
        .map(|f| {
            let (p, m) = f
                .content
                .and_then(|c| content_probes.get(&c).copied())
                .map_or((None, None), |(p, m)| (Some(p), m));
            (f.path.as_str(), p, m)
        })
        .collect();
    let mut camera = infer_card_camera(&camera_inputs);

    let non_empty_hashed: Vec<(&str, ContentId)> = req
        .files
        .iter()
        .filter_map(|f| (f.size > 0).then_some(f.content.map(|c| (f.path.as_str(), c)))?)
        .collect();
    let hashed_files = req.files.iter().filter(|f| f.content.is_some()).count();

    if hashed_files == 0 {
        let suggested_label = req
            .label
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| camera.as_ref().map(|c| c.name.clone()))
            .or_else(|| card_structure.clone());
        let summary = match (&camera, &card_structure) {
            (Some(cam), Some(st)) => format!(
                "{} file(s) selected · Camera: {} ({st}). Hash files to check for old files still on this card.",
                req.files.len(),
                cam.name
            ),
            (Some(cam), None) => format!(
                "{} file(s) selected · Camera: {}. Hash files to check for old files still on this card.",
                req.files.len(),
                cam.name
            ),
            (None, Some(st)) => format!(
                "{} file(s) selected · Card layout: {st}. Hash files to check for old files still on this card.",
                req.files.len()
            ),
            (None, None) => format!(
                "{} file(s) selected. Hash files to check whether this is a new/formatted card or an existing unformatted card.",
                req.files.len()
            ),
        };
        return UploadCardInference {
            status: CardReadStatus::PendingHash,
            matched_card_id: None,
            matched_card_label: None,
            formatted_from_card_id: None,
            total_files: req.files.len(),
            hashed_files: 0,
            old_files_still_on_card: 0,
            new_files: req.files.len(),
            exact_path_matches: 0,
            overlapping_ingests: Vec::new(),
            camera,
            card_structure,
            suggested_label,
            summary,
        };
    }

    let mut cur_map: BTreeMap<ContentId, BTreeSet<&str>> = BTreeMap::new();
    let mut overlapping_ingests: BTreeSet<IngestId> = BTreeSet::new();
    for &(path, cid) in &non_empty_hashed {
        cur_map.entry(cid).or_default().insert(path);
        if let Some(ings) = content_ingests.get(&cid) {
            overlapping_ingests.extend(ings.iter().copied());
        }
    }

    let mut best_card: Option<(usize, usize, usize)> = None;
    for (idx, prev) in card_contents.iter().enumerate() {
        let mut overlap = 0usize;
        let mut exact = 0usize;
        for (cid, paths) in &cur_map {
            if let Some(prev_paths) = prev.get(cid) {
                overlap += 1;
                if paths.iter().any(|p| prev_paths.contains(*p)) {
                    exact += 1;
                }
            }
        }
        if overlap > 0 {
            let better = match best_card {
                None => true,
                Some((b_idx, b_ov, b_ex)) => (overlap, exact, idx) > (b_ov, b_ex, b_idx),
            };
            if better {
                best_card = Some((idx, overlap, exact));
            }
        }
    }

    let req_carrier = CarrierFacts {
        source_kind: "browser".into(),
        filesystem: None,
        label: req.label.clone(),
        volume_serial: req.volume_serial.clone(),
        sd_cid: req.sd_cid.clone(),
    };

    if let Some((idx, overlap, exact)) = best_card {
        let matched = &cards[idx];
        let new_files = cur_map.len().saturating_sub(overlap);
        let status = if new_files == 0 {
            CardReadStatus::DuplicateRead
        } else {
            CardReadStatus::UnformattedContinuation
        };
        if camera.is_none()
            && let Some(c) = &matched.camera
        {
            camera = Some(CameraInference {
                name: c.name.clone(),
                make: c.make.clone(),
                model: c.model.clone(),
                confidence: crate::camera::CameraConfidence::CardContext,
                evidence: format!("inherited from card {}", matched.label),
            });
        }
        let cam_note = camera
            .as_ref()
            .map(|c| format!(" · Camera: {}", c.name))
            .unwrap_or_default();
        let summary = if new_files == 0 {
            format!(
                "Same unformatted card ({}): all {overlap} file(s) are already archived (duplicate read){cam_note}",
                matched.label
            )
        } else {
            format!(
                "Same unformatted card ({}): {overlap} old file(s) still on card, {new_files} new file(s){cam_note}",
                matched.label
            )
        };
        UploadCardInference {
            status,
            matched_card_id: Some(matched.id),
            matched_card_label: Some(matched.label.clone()),
            formatted_from_card_id: None,
            total_files: req.files.len(),
            hashed_files,
            old_files_still_on_card: overlap,
            new_files,
            exact_path_matches: exact,
            overlapping_ingests: overlapping_ingests.into_iter().collect(),
            camera,
            card_structure: card_structure.or_else(|| matched.card_structure.clone()),
            suggested_label: Some(matched.label.clone()),
            summary,
        }
    } else {
        let formatted_from = cards
            .iter()
            .rev()
            .find(|c| hardware_match(&c.carrier, &req_carrier))
            .map(|c| c.id);
        let status = if formatted_from.is_some() {
            CardReadStatus::FormattedNewCard
        } else {
            CardReadStatus::NewCard
        };
        let suggested_label = req
            .label
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| camera.as_ref().map(|c| c.name.clone()))
            .or_else(|| card_structure.clone());
        let cam_note = camera
            .as_ref()
            .map(|c| format!(" · Camera: {}", c.name))
            .unwrap_or_default();
        let summary = if formatted_from.is_some() {
            format!(
                "Formatted card (new card session): 0 old files remain, {} new file(s){cam_note}",
                cur_map.len()
            )
        } else {
            format!(
                "New or formatted card: 0 old files found, {} new file(s){cam_note}",
                cur_map.len()
            )
        };
        UploadCardInference {
            status,
            matched_card_id: None,
            matched_card_label: None,
            formatted_from_card_id: formatted_from,
            total_files: req.files.len(),
            hashed_files,
            old_files_still_on_card: 0,
            new_files: cur_map.len(),
            exact_path_matches: 0,
            overlapping_ingests: Vec::new(),
            camera,
            card_structure,
            suggested_label,
            summary,
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use tapelib_media::field::Val;

    use super::*;

    fn mk_file(path: &str, data: &[u8], model: Option<&str>) -> CardFileFact {
        let probe = model.map(|m| {
            let mut p = Probe::default();
            p.fields.insert("model".into(), Val::Text(m.into()));
            p
        });
        CardFileFact {
            path: path.into(),
            size: data.len() as u64,
            content: Some(ContentId::of(data)),
            probe,
            media: None,
        }
    }

    fn mk_ingest(
        secs: i64,
        label: Option<&str>,
        sd_cid: Option<&str>,
        files: Vec<CardFileFact>,
    ) -> IngestCardInput {
        let ts = Timestamp::from_second(1_700_000_000 + secs).expect("ts");
        IngestCardInput {
            id: IngestId::new(ts),
            source_kind: "browser".into(),
            detected_at: ts.to_string(),
            carrier: CarrierFacts {
                source_kind: "browser".into(),
                filesystem: None,
                label: label.map(str::to_owned),
                volume_serial: None,
                sd_cid: sd_cid.map(str::to_owned),
            },
            level: Some(Level::Ingested),
            files,
        }
    }

    #[test]
    fn unformatted_card_links_by_old_files_and_formatted_card_starts_new_session() {
        // Read 1: initial card with 2 clips
        let ing1 = mk_ingest(
            10,
            Some("boxpro"),
            Some("cid-abc"),
            vec![
                mk_file("hdz_0179.ts", b"clip-1", None),
                mk_file("hdz_0180.ts", b"clip-2", None),
                mk_file("empty.txt", b"", None),
            ],
        );
        // Read 2: same card NOT formatted (old files still on card + 1 new clip)
        let ing2 = mk_ingest(
            100,
            None,
            None,
            vec![
                mk_file("hdz_0179.ts", b"clip-1", None),
                mk_file("hdz_0180.ts", b"clip-2", None),
                mk_file("hdz_0181.ts", b"clip-3", None),
            ],
        );
        // Read 3: same physical sd_cid, but FORMATTED (0 old files, only brand-new clip + empty.txt)
        let ing3 = mk_ingest(
            200,
            Some("boxpro"),
            Some("cid-abc"),
            vec![
                mk_file("hdz_0001.ts", b"fresh-after-format", None),
                mk_file("empty.txt", b"", None),
            ],
        );

        let cards = infer_cards(&[ing1.clone(), ing2.clone(), ing3.clone()]);
        assert_eq!(
            cards.len(),
            2,
            "formatted card must start a new card session"
        );

        // Card 1 has ing1 + ing2
        assert_eq!(cards[0].id, ing1.id);
        assert_eq!(cards[0].ingests.len(), 2);
        assert_eq!(cards[0].ingests[0].status, CardReadStatus::NewCard);
        assert_eq!(
            cards[0].ingests[1].status,
            CardReadStatus::UnformattedContinuation
        );
        assert_eq!(cards[0].ingests[1].old_files_still_on_card, 2);
        assert_eq!(cards[0].ingests[1].new_files, 1);
        assert_eq!(cards[0].ingests[1].exact_path_matches, 2);
        assert_eq!(
            cards[0].camera.as_ref().map(|c| c.name.as_str()),
            Some("HDZero DVR")
        );

        // Card 2 is ing3 — formatted from Card 1
        assert_eq!(cards[1].id, ing3.id);
        assert_eq!(cards[1].formatted_from, Some(ing1.id));
        assert_eq!(cards[1].ingests[0].status, CardReadStatus::FormattedNewCard);
        assert_eq!(cards[1].ingests[0].old_files_still_on_card, 0);

        // Live upload inference: re-uploading ing3's clip + a new clip detects continuation of Card 2
        let up = infer_upload(
            &[ing1, ing2, ing3.clone()],
            &UploadInferRequest {
                files: vec![
                    UploadFileCandidate {
                        path: "hdz_0001.ts".into(),
                        size: 18,
                        content: Some(ContentId::of(b"fresh-after-format")),
                    },
                    UploadFileCandidate {
                        path: "hdz_0002.ts".into(),
                        size: 9,
                        content: Some(ContentId::of(b"brand-new")),
                    },
                ],
                label: None,
                sd_cid: None,
                volume_serial: None,
            },
        );
        assert_eq!(up.status, CardReadStatus::UnformattedContinuation);
        assert_eq!(up.matched_card_id, Some(ing3.id));
        assert_eq!(up.old_files_still_on_card, 1);
        assert_eq!(up.new_files, 1);
        assert_eq!(
            up.camera.as_ref().map(|c| c.name.as_str()),
            Some("HDZero DVR")
        );
    }
}
