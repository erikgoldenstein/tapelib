//! Natural-language and structured clip search.
//!
//! Handles free-form queries like `"all shots made on the 19.12.2026 by the dji osmo pocket"`
//! as well as structured filters (`#animal-documentary`, `tag:animal-documentary`, `date:2026-12-19`,
//! `camera:dji`, `ext:ts`, `untagged`).

use serde::{Deserialize, Serialize};

use crate::Clip;
use crate::tags::{normalize_tag, tag_matches};

/// A clip enriched with its tags and searchable context.
#[derive(Debug, Clone)]
pub struct SearchableClip<'a> {
    pub clip: &'a Clip,
    pub tags: &'a [String],
    pub shoot_name: Option<&'a str>,
    pub carrier_label: Option<&'a str>,
    pub make: Option<&'a str>,
    pub model: Option<&'a str>,
}

/// Parsed representation of a search query.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedQuery {
    /// Normalized date filters (`YYYY-MM-DD` or `YYYY-MM`).
    pub dates: Vec<String>,
    /// Project/tag filters (evaluated with hierarchical inheritance).
    pub tags: Vec<String>,
    /// Only return clips with zero tags.
    pub untagged_only: bool,
    /// Explicit `camera:` / `device:` filters.
    pub devices: Vec<String>,
    /// Explicit `ext:` filters (lowercase without leading dot).
    pub extensions: Vec<String>,
    /// Free-text terms (all must match across camera/path/shoot/card/tags).
    pub terms: Vec<String>,
    /// Parts of the query that were not used, and why (an ambiguous date).
    #[serde(default)]
    pub notes: Vec<String>,
}

impl ParsedQuery {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dates.is_empty()
            && self.tags.is_empty()
            && !self.untagged_only
            && self.devices.is_empty()
            && self.extensions.is_empty()
            && self.terms.is_empty()
    }
}

const STOPWORDS: &[&str] = &[
    "all", "shots", "shot", "clips", "clip", "videos", "video", "files", "file", "footage", "made",
    "recorded", "taken", "filmed", "from", "on", "the", "by", "with", "in", "of", "at", "a", "an",
    "for", "and", "to", "from",
];

fn valid_ymd(y: u32, m: u32, d: u32) -> Option<String> {
    if (1970..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
        Some(format!("{y:04}-{m:02}-{d:02}"))
    } else {
        None
    }
}

/// Parses dates such as `19.12.2026`, `2026-12-19`, `19/12/2026`, `2026/12/19`, or `2026-12`.
#[must_use]
pub fn parse_date_token(raw: &str) -> Option<String> {
    let s = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    // DD.MM.YYYY (European)
    let dot_parts: Vec<&str> = s.split('.').collect();
    if dot_parts.len() == 3
        && let (Ok(a), Ok(b), Ok(c)) = (
            dot_parts[0].parse::<u32>(),
            dot_parts[1].parse::<u32>(),
            dot_parts[2].parse::<u32>(),
        )
    {
        if dot_parts[2].len() == 4 {
            return valid_ymd(c, b, a);
        }
        if dot_parts[0].len() == 4 {
            return valid_ymd(a, b, c);
        }
    }
    // YYYY-MM-DD or YYYY-MM
    let dash_parts: Vec<&str> = s.split('-').collect();
    if dash_parts.len() == 3
        && dash_parts[0].len() == 4
        && let (Ok(y), Ok(m), Ok(d)) = (
            dash_parts[0].parse::<u32>(),
            dash_parts[1].parse::<u32>(),
            dash_parts[2].parse::<u32>(),
        )
    {
        return valid_ymd(y, m, d);
    }
    if dash_parts.len() == 2
        && dash_parts[0].len() == 4
        && dash_parts[1].len() == 2
        && let (Ok(y), Ok(m)) = (dash_parts[0].parse::<u32>(), dash_parts[1].parse::<u32>())
        && (1970..=2100).contains(&y)
        && (1..=12).contains(&m)
    {
        return Some(format!("{y:04}-{m:02}"));
    }
    // DD/MM/YYYY or YYYY/MM/DD
    let slash_parts: Vec<&str> = s.split('/').collect();
    if slash_parts.len() == 3
        && let (Ok(a), Ok(b), Ok(c)) = (
            slash_parts[0].parse::<u32>(),
            slash_parts[1].parse::<u32>(),
            slash_parts[2].parse::<u32>(),
        )
    {
        if slash_parts[0].len() == 4 {
            return valid_ymd(a, b, c);
        }
        if slash_parts[2].len() == 4 {
            // DD/MM/YYYY or MM/DD/YYYY: decided only when one part cannot be a month.
            return match (a <= 12, b <= 12) {
                (true, true) if a != b => None, // ambiguous: see [`ambiguous_date`]
                (true, false) => valid_ymd(c, a, b),
                _ => valid_ymd(c, b, a),
            };
        }
    }
    None
}

/// For a date like `03/04/2026` that reads as day/month and as month/day: both readings
/// (`YYYY-MM-DD`), day/month first.
#[must_use]
pub fn ambiguous_date(raw: &str) -> Option<(String, String)> {
    let token = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let p: Vec<&str> = token.split('/').collect();
    if p.len() != 3 || p[2].len() != 4 {
        return None;
    }
    let (a, b, y) = (
        p[0].parse::<u32>().ok()?,
        p[1].parse::<u32>().ok()?,
        p[2].parse::<u32>().ok()?,
    );
    if a > 12 || b > 12 || a == b {
        return None;
    }
    Some((valid_ymd(y, b, a)?, valid_ymd(y, a, b)?))
}

/// Parses a natural-language or structured clip search query.
#[must_use]
pub fn parse_query(raw: &str) -> ParsedQuery {
    let mut out = ParsedQuery::default();
    for token in raw.split_whitespace() {
        let clean = token.trim_matches(|c: char| matches!(c, ',' | ';' | '"' | '\'' | '(' | ')'));
        if clean.is_empty() {
            continue;
        }
        let low = clean.to_ascii_lowercase();
        if low == "untagged" || low == "tag:none" || low == "project:none" {
            out.untagged_only = true;
            continue;
        }
        if let Some(rest) = low
            .strip_prefix('#')
            .or_else(|| low.strip_prefix("tag:"))
            .or_else(|| low.strip_prefix("project:"))
        {
            if let Some(t) = normalize_tag(rest) {
                out.tags.push(t);
            }
            continue;
        }
        if let Some(rest) = low
            .strip_prefix("date:")
            .or_else(|| low.strip_prefix("on:"))
            && let Some(d) = parse_date_token(rest)
        {
            out.dates.push(d);
            continue;
        }
        if let Some(rest) = low
            .strip_prefix("camera:")
            .or_else(|| low.strip_prefix("device:"))
        {
            if !rest.is_empty() {
                out.devices.push(rest.to_owned());
            }
            continue;
        }
        if let Some(rest) = low.strip_prefix("ext:") {
            let e = rest.trim_start_matches('.');
            if !e.is_empty() {
                out.extensions.push(e.to_owned());
            }
            continue;
        }
        if let Some(d) = parse_date_token(clean) {
            out.dates.push(d);
            continue;
        }
        if let Some((dm, md)) = ambiguous_date(clean) {
            out.notes.push(format!(
                "\"{clean}\" could be {dm} or {md}: write the date as YYYY-MM-DD"
            ));
            continue;
        }
        if STOPWORDS.contains(&low.as_str()) {
            continue;
        }
        out.terms.push(low);
    }
    out
}

/// Returns `true` when `item` satisfies every constraint in `parsed`.
#[must_use]
pub fn matches_clip(parsed: &ParsedQuery, item: &SearchableClip<'_>) -> bool {
    if parsed.is_empty() {
        return true;
    }
    if parsed.untagged_only && !item.tags.is_empty() {
        return false;
    }
    for qt in &parsed.tags {
        if !item.tags.iter().any(|ct| tag_matches(ct, qt)) {
            return false;
        }
    }
    if !parsed.dates.is_empty() {
        let clip_time = item.clip.time.map(|t| t.to_string());
        let raw_civil = item.clip.raw_time.as_ref().map(|r| r.civil.to_string());
        for d in &parsed.dates {
            let hit = clip_time.as_deref().is_some_and(|t| t.starts_with(d))
                || raw_civil.as_deref().is_some_and(|t| t.starts_with(d));
            if !hit {
                return false;
            }
        }
    }
    if !parsed.extensions.is_empty() {
        let ext = item
            .clip
            .primary
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !parsed.extensions.iter().any(|e| e == &ext) {
            return false;
        }
    }
    if !parsed.devices.is_empty() {
        let dev_hay = format!(
            "{} {} {} {}",
            item.clip.device.as_deref().unwrap_or(""),
            item.make.unwrap_or(""),
            item.model.unwrap_or(""),
            item.carrier_label.unwrap_or(""),
        )
        .to_ascii_lowercase();
        if !parsed.devices.iter().all(|d| dev_hay.contains(d)) {
            return false;
        }
    }
    if !parsed.terms.is_empty() {
        let mut hay = String::new();
        hay.push_str(&item.clip.primary);
        hay.push(' ');
        if let Some(d) = &item.clip.device {
            hay.push_str(d);
            hay.push(' ');
        }
        if let Some(m) = item.make {
            hay.push_str(m);
            hay.push(' ');
        }
        if let Some(m) = item.model {
            hay.push_str(m);
            hay.push(' ');
        }
        if let Some(s) = item.shoot_name {
            hay.push_str(s);
            hay.push(' ');
        }
        if let Some(c) = item.carrier_label {
            hay.push_str(c);
            hay.push(' ');
        }
        for t in item.tags {
            hay.push_str(t);
            hay.push(' ');
        }
        let hay_low = hay.to_ascii_lowercase();
        for term in &parsed.terms {
            if !hay_low.contains(term) {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use tapelib_core::id::{ContentId, IngestId};

    use super::*;
    use crate::time::Confidence;

    #[test]
    fn natural_language_date_and_camera_query_matches() {
        let parsed = parse_query("all shots made on the 19.12.2026 by the dji osmo pocket");
        assert_eq!(parsed.dates, vec!["2026-12-19"]);
        assert_eq!(parsed.terms, vec!["dji", "osmo", "pocket"]);

        let ts: Timestamp = "2026-12-19T14:22:00Z".parse().unwrap();
        let clip_ok = Clip {
            id: ContentId::of(b"ok"),
            ingest: IngestId::new(ts),
            primary: "DCIM/DJI_0012.MP4".into(),
            sidecars: vec![],
            device: Some("DJI Osmo Pocket 3".into()),
            raw_time: None,
            time: Some(ts),
            confidence: Confidence::Metadata,
            duration_s: Some(12.0),
        };
        let clip_wrong_day = Clip {
            time: Some("2026-12-20T14:22:00Z".parse().unwrap()),
            ..clip_ok.clone()
        };
        let clip_wrong_cam = Clip {
            device: Some("HDZero DVR".into()),
            primary: "hdz_0179.ts".into(),
            ..clip_ok.clone()
        };

        let tags = vec!["animal-documentary-part-10".to_owned()];
        assert!(matches_clip(
            &parsed,
            &SearchableClip {
                clip: &clip_ok,
                tags: &tags,
                shoot_name: None,
                carrier_label: None,
                make: Some("DJI"),
                model: Some("Osmo Pocket 3"),
            }
        ));
        assert!(!matches_clip(
            &parsed,
            &SearchableClip {
                clip: &clip_wrong_day,
                tags: &tags,
                shoot_name: None,
                carrier_label: None,
                make: Some("DJI"),
                model: Some("Osmo Pocket 3"),
            }
        ));
        assert!(!matches_clip(
            &parsed,
            &SearchableClip {
                clip: &clip_wrong_cam,
                tags: &tags,
                shoot_name: None,
                carrier_label: None,
                make: None,
                model: None,
            }
        ));

        // Hierarchical tag search matches descendant tag.
        let tag_q = parse_query("#animal-documentary dji");
        assert!(matches_clip(
            &tag_q,
            &SearchableClip {
                clip: &clip_ok,
                tags: &tags,
                shoot_name: None,
                carrier_label: None,
                make: Some("DJI"),
                model: Some("Osmo Pocket 3"),
            }
        ));
    }
}

#[cfg(test)]
mod date_tests {
    use super::*;

    #[test]
    fn slash_dates_are_read_only_when_unambiguous() {
        assert_eq!(
            parse_date_token("19/12/2026").as_deref(),
            Some("2026-12-19")
        );
        assert_eq!(
            parse_date_token("12/19/2026").as_deref(),
            Some("2026-12-19")
        );
        assert_eq!(
            parse_date_token("04/04/2026").as_deref(),
            Some("2026-04-04")
        );
        assert_eq!(parse_date_token("03/04/2026"), None);
        let q = parse_query("clips from 03/04/2026 #trip");
        assert!(q.dates.is_empty() && q.terms.is_empty(), "{q:?}");
        assert_eq!(q.tags, vec!["trip".to_owned()]);
        assert_eq!(q.notes.len(), 1);
        assert!(q.notes[0].contains("2026-04-03") && q.notes[0].contains("2026-03-04"));
    }
}
