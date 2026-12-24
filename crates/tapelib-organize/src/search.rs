//! Natural-language and structured compound clip search.
//!
//! Combines date, camera/device, hierarchical project tag, extension, **granular visual metric
//! scales** (focus, exposure, motion, shake, highlights/overexposed, shadows/dark, impacts),
//! intent lenses, AND a forward-compatible **speech/transcript phrase seam** (`said:"i was there"`
//! or natural language `where the sentence "i was there" is being said`) ready for the future
//! audio-analysis worker.
//!
//! Examples:
//! - `"all shots made on the 19.12.2026 by the dji osmo pocket"`
//! - `"overexposed shaking footage on 19.12.2026 from dji where the sentence \"i was there\" is being said"`
//! - `"#fpv shake:>=45 highlights:>=20 focus:30..100 camera:hdzero"`
//! - `"lens:cinematic motion:20..80 !overexposed"`

use serde::{Deserialize, Serialize};
use tapelib_core::analysis::{ClipAnalysisSummary, SelectLens};

use crate::Clip;
use crate::tags::{normalize_tag, tag_matches};

/// A clip enriched with its tags, searchable metadata, granular analysis summary, and optional
/// transcript (populated once the audio-analysis worker lands).
#[derive(Debug, Clone)]
pub struct SearchableClip<'a> {
    pub clip: &'a Clip,
    pub tags: &'a [String],
    pub shoot_name: Option<&'a str>,
    pub carrier_label: Option<&'a str>,
    pub make: Option<&'a str>,
    pub model: Option<&'a str>,
    pub analysis: Option<&'a ClipAnalysisSummary>,
    /// Optional speech transcript (future audio-analysis seam; `None` until audio analyzer lands).
    pub transcript: Option<&'a str>,
}

/// One granular numeric metric scale constraint (`0..=100` percentage range with optional invert).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricConstraint {
    /// Canonical metric key: `focus`, `exposure`, `motion`, `shake`, `highlights`, `shadows`.
    pub metric: String,
    /// Inclusive lower bound (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<u8>,
    /// Inclusive upper bound (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u8>,
    /// When true, matches values OUTSIDE `[min, max]`.
    #[serde(default)]
    pub invert: bool,
    /// Transparent human-readable description shown in `"Read as:"` chips.
    pub label: String,
}

impl MetricConstraint {
    #[must_use]
    pub fn matches_pct(&self, pct: u8) -> bool {
        let lo = self.min.unwrap_or(0);
        let hi = self.max.unwrap_or(100);
        let inside = pct >= lo && pct <= hi;
        if self.invert { !inside } else { inside }
    }
}

/// Parsed representation of a compound clip search query.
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
    /// Granular visual metric scale constraints (`focus`, `exposure`, `motion`, `shake`,
    /// `highlights`, `shadows`), evaluated together on co-occurring timeline buckets.
    #[serde(default)]
    pub metrics: Vec<MetricConstraint>,
    /// Require at least one detected crash/impact spike in the clip.
    #[serde(default)]
    pub impacts_only: bool,
    /// Optional named intent lens (`cinematic`, `static`, `action`, `crash`, `clean`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    /// Spoken phrases extracted for audio/transcript search (evaluated against indexed Whisper transcripts).
    #[serde(default)]
    pub speech_phrases: Vec<String>,
    /// Semantic visual scene/concept terms (`visual:"sunset"`, `scene:lake`, `looks:forest`).
    #[serde(default)]
    pub visual_terms: Vec<String>,
    /// Optional content ID (or prefix) to find visually similar clips (`similar:<cid>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similar_to: Option<String>,
    /// Parts of the query that were not used or have caveats (ambiguous dates, pending audio analysis).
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
            && self.metrics.is_empty()
            && !self.impacts_only
            && self.lens.is_none()
            && self.speech_phrases.is_empty()
            && self.visual_terms.is_empty()
            && self.similar_to.is_none()
    }

    #[must_use]
    pub fn has_visual_filters(&self) -> bool {
        !self.metrics.is_empty() || self.impacts_only || self.lens.is_some()
    }
}

const STOPWORDS: &[&str] = &[
    "all", "shots", "shot", "clips", "clip", "videos", "video", "files", "file", "footage", "made",
    "recorded", "taken", "filmed", "from", "on", "the", "by", "with", "in", "of", "at", "a", "an",
    "for", "and", "to", "where", "when", "that", "which", "has", "have", "having", "is", "are",
    "was", "were", "being", "been", "be", "camera", "day", "specific",
];

const SPEECH_SCAFFOLD_WORDS: &[&str] = &[
    "sentence",
    "phrase",
    "words",
    "word",
    "quote",
    "line",
    "saying",
    "said",
    "says",
    "spoken",
    "speaks",
    "speaking",
    "heard",
    "audio",
    "speech",
    "transcript",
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
            return match (a <= 12, b <= 12) {
                (true, true) if a != b => None,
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

/// Tokenizes `raw` preserving double-quoted spans (`said:"i was there"` or `"i was there"`).
fn tokenize_preserving_quotes(raw: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut had_quotes = false;
    for ch in raw.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            had_quotes = true;
            continue;
        }
        if ch.is_whitespace() && !in_quotes {
            if !cur.is_empty() {
                out.push((std::mem::take(&mut cur), had_quotes));
                had_quotes = false;
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push((cur, had_quotes));
    }
    out
}

fn canonical_metric_name(key: &str) -> Option<&'static str> {
    match key {
        "focus" | "sharpness" | "sharp" => Some("focus"),
        "exposure" | "exp" => Some("exposure"),
        "motion" | "speed" | "movement" => Some("motion"),
        "shake" | "shaky" | "jitter" | "instability" => Some("shake"),
        "highlights" | "highlight" | "highlight_clip" | "overexposure" | "blown" => {
            Some("highlights")
        }
        "shadows" | "shadow" | "shadow_clip" | "darkness" | "crushed" => Some("shadows"),
        "artifacts" | "artifact" | "degraded" | "corruption" | "glitch" => Some("artifacts"),
        "analog" | "analog_artifacts" | "snow" | "rf" | "noise" | "noisy" => Some("analog"),
        "digital" | "digital_artifacts" | "blockiness" | "blocky" | "compression" => {
            Some("digital")
        }
        _ => None,
    }
}

fn parse_pct(s: &str) -> Option<u8> {
    let clean = s.trim().trim_end_matches('%');
    let v: f32 = clean.parse().ok()?;
    let pct = if v <= 1.0 && clean.contains('.') {
        (v * 100.0).round()
    } else {
        v.round()
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(pct.clamp(0.0, 100.0) as u8)
}

/// Parses a structured metric scale token like `shake:>=45`, `focus:50..90`, `motion:!0..15`,
/// `highlights:>20%`, or `exposure:<40`.
fn parse_metric_token(low: &str) -> Option<MetricConstraint> {
    let (raw_key, raw_expr) = low.split_once(':')?;
    let metric = canonical_metric_name(raw_key)?;
    if raw_expr.is_empty() {
        return None;
    }
    let (invert, expr) = match raw_expr.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, raw_expr),
    };
    let inv_prefix = if invert { "not " } else { "" };

    if let Some((a, b)) = expr.split_once("..").or_else(|| expr.split_once('-')) {
        let lo = parse_pct(a)?;
        let hi = parse_pct(b)?;
        let (min, max) = if lo <= hi { (lo, hi) } else { (hi, lo) };
        return Some(MetricConstraint {
            metric: metric.to_owned(),
            min: Some(min),
            max: Some(max),
            invert,
            label: format!("{metric} {inv_prefix}{min}–{max}%"),
        });
    }
    if let Some(rest) = expr.strip_prefix(">=") {
        let v = parse_pct(rest)?;
        return Some(MetricConstraint {
            metric: metric.to_owned(),
            min: Some(v),
            max: None,
            invert,
            label: format!("{metric} {inv_prefix}≥ {v}%"),
        });
    }
    if let Some(rest) = expr.strip_prefix('>') {
        let v = parse_pct(rest)?.saturating_add(1).min(100);
        return Some(MetricConstraint {
            metric: metric.to_owned(),
            min: Some(v),
            max: None,
            invert,
            label: format!("{metric} {inv_prefix}≥ {v}%"),
        });
    }
    if let Some(rest) = expr.strip_prefix("<=") {
        let v = parse_pct(rest)?;
        return Some(MetricConstraint {
            metric: metric.to_owned(),
            min: None,
            max: Some(v),
            invert,
            label: format!("{metric} {inv_prefix}≤ {v}%"),
        });
    }
    if let Some(rest) = expr.strip_prefix('<') {
        let v = parse_pct(rest)?.saturating_sub(1);
        return Some(MetricConstraint {
            metric: metric.to_owned(),
            min: None,
            max: Some(v),
            invert,
            label: format!("{metric} {inv_prefix}≤ {v}%"),
        });
    }
    let v = parse_pct(expr)?;
    Some(MetricConstraint {
        metric: metric.to_owned(),
        min: Some(v),
        max: None,
        invert,
        label: format!("{metric} {inv_prefix}≥ {v}%"),
    })
}

fn parse_lens_name(name: &str) -> Option<&'static str> {
    match name {
        "cinematic" | "cinematic-smooth" | "smooth" => Some("cinematic-smooth"),
        "static" | "static-clean" | "locked" | "tripod" => Some("static-clean"),
        "action" | "dynamic" | "dynamic-action" | "fast" => Some("dynamic-action"),
        "crash" | "crash-and-shake" | "shaky" | "impact" => Some("crash-and-shake"),
        "clean" | "technical-clean" | "keepers" => Some("technical-clean"),
        "artifacts" | "artifact-hunt" | "artifact" | "glitch" | "glitches" | "degraded" => {
            Some("artifact-hunt")
        }
        _ => None,
    }
}

fn lens_from_slug(slug: &str) -> Option<SelectLens> {
    match slug {
        "cinematic-smooth" => Some(SelectLens::CinematicSmooth),
        "static-clean" => Some(SelectLens::StaticClean),
        "dynamic-action" => Some(SelectLens::DynamicAction),
        "crash-and-shake" => Some(SelectLens::CrashAndShake),
        "technical-clean" => Some(SelectLens::TechnicalClean),
        "artifact-hunt" => Some(SelectLens::ArtifactHunt),
        _ => None,
    }
}

/// Parses natural-language visual trait keywords (`overexposed`, `shaking`, `blurry`, `smooth`,
/// `static`, `crash`, `dark`, `!overexposed`, …) into transparent metric constraints.
fn parse_visual_keyword(low: &str, out: &mut ParsedQuery) -> bool {
    let (invert, word) = match low.strip_prefix('!') {
        Some(w) => (true, w),
        None => (false, low),
    };
    match word {
        "overexposed" | "blown" | "clipped" => {
            out.metrics.push(MetricConstraint {
                metric: "highlights".to_owned(),
                min: Some(20),
                max: None,
                invert,
                label: if invert {
                    "not overexposed (highlights < 20%)".to_owned()
                } else {
                    "overexposed (highlights ≥ 20%)".to_owned()
                },
            });
            true
        }
        "underexposed" | "dark" | "crushed" => {
            out.metrics.push(MetricConstraint {
                metric: "shadows".to_owned(),
                min: Some(30),
                max: None,
                invert,
                label: if invert {
                    "not dark (shadows < 30%)".to_owned()
                } else {
                    "dark (shadows ≥ 30%)".to_owned()
                },
            });
            true
        }
        "shaky" | "shaking" | "jittery" | "unstable" => {
            out.metrics.push(MetricConstraint {
                metric: "shake".to_owned(),
                min: Some(40),
                max: None,
                invert,
                label: if invert {
                    "steady (shake < 40%)".to_owned()
                } else {
                    "shaking (shake ≥ 40%)".to_owned()
                },
            });
            true
        }
        "crash" | "crashed" | "impact" | "impacts" => {
            if invert {
                out.metrics.push(MetricConstraint {
                    metric: "shake".to_owned(),
                    min: None,
                    max: Some(45),
                    invert: false,
                    label: "no crash (shake ≤ 45%)".to_owned(),
                });
            } else {
                out.impacts_only = true;
            }
            true
        }
        "steady" | "smooth" | "cinematic" | "gliding" => {
            out.metrics.push(MetricConstraint {
                metric: "shake".to_owned(),
                min: None,
                max: Some(28),
                invert,
                label: if invert {
                    "not smooth (shake > 28%)".to_owned()
                } else {
                    "smooth (shake ≤ 28%)".to_owned()
                },
            });
            if !invert && (word == "cinematic" || word == "gliding" || word == "smooth") {
                out.metrics.push(MetricConstraint {
                    metric: "motion".to_owned(),
                    min: Some(12),
                    max: Some(85),
                    invert: false,
                    label: "moving (motion 12–85%)".to_owned(),
                });
            }
            true
        }
        "static" | "still" | "locked" | "tripod" => {
            out.metrics.push(MetricConstraint {
                metric: "motion".to_owned(),
                min: None,
                max: Some(16),
                invert,
                label: if invert {
                    "moving (motion > 16%)".to_owned()
                } else {
                    "static (motion ≤ 16%)".to_owned()
                },
            });
            if !invert {
                out.metrics.push(MetricConstraint {
                    metric: "shake".to_owned(),
                    min: None,
                    max: Some(16),
                    invert: false,
                    label: "locked (shake ≤ 16%)".to_owned(),
                });
            }
            true
        }
        "fast" | "action" | "dynamic" => {
            out.metrics.push(MetricConstraint {
                metric: "motion".to_owned(),
                min: Some(35),
                max: None,
                invert,
                label: if invert {
                    "slow (motion < 35%)".to_owned()
                } else {
                    "fast motion (motion ≥ 35%)".to_owned()
                },
            });
            true
        }
        "sharp" | "crisp" | "focused" => {
            out.metrics.push(MetricConstraint {
                metric: "focus".to_owned(),
                min: Some(55),
                max: None,
                invert,
                label: if invert {
                    "soft focus (focus < 55%)".to_owned()
                } else {
                    "sharp (focus ≥ 55%)".to_owned()
                },
            });
            true
        }
        "blurry" | "soft" | "unfocused" | "out-of-focus" => {
            out.metrics.push(MetricConstraint {
                metric: "focus".to_owned(),
                min: None,
                max: Some(35),
                invert,
                label: if invert {
                    "in focus (focus > 35%)".to_owned()
                } else {
                    "blurry (focus ≤ 35%)".to_owned()
                },
            });
            true
        }
        "clean" => {
            out.metrics.push(MetricConstraint {
                metric: "artifacts".to_owned(),
                min: None,
                max: Some(20),
                invert,
                label: if invert {
                    "not clean (artifacts > 20%)".to_owned()
                } else {
                    "clean (artifacts ≤ 20%)".to_owned()
                },
            });
            true
        }
        "noisy" | "snowy" | "analog-static" | "glitchy" => {
            out.metrics.push(MetricConstraint {
                metric: "analog".to_owned(),
                min: Some(40),
                max: None,
                invert,
                label: if invert {
                    "clean RF (analog < 40%)".to_owned()
                } else {
                    "analog noise (analog ≥ 40%)".to_owned()
                },
            });
            true
        }
        "blocky" | "compressed" | "macroblocking" => {
            out.metrics.push(MetricConstraint {
                metric: "digital".to_owned(),
                min: Some(40),
                max: None,
                invert,
                label: if invert {
                    "not blocky (digital < 40%)".to_owned()
                } else {
                    "blocky (digital ≥ 40%)".to_owned()
                },
            });
            true
        }
        "degraded" | "corrupted" | "artifacted" => {
            out.metrics.push(MetricConstraint {
                metric: "artifacts".to_owned(),
                min: Some(35),
                max: None,
                invert,
                label: if invert {
                    "not degraded (artifacts < 35%)".to_owned()
                } else {
                    "degraded (artifacts ≥ 35%)".to_owned()
                },
            });
            true
        }
        _ => false,
    }
}

/// Parses a natural-language or structured compound clip search query.
#[must_use]
pub fn parse_query(raw: &str) -> ParsedQuery {
    let mut out = ParsedQuery::default();
    let tokens = tokenize_preserving_quotes(raw);
    let has_speech_cue = tokens.iter().any(|(t, q)| {
        let low = t.to_ascii_lowercase();
        (*q && low.contains(' '))
            || low.starts_with("said:")
            || low.starts_with("speech:")
            || low.starts_with("transcript:")
            || SPEECH_SCAFFOLD_WORDS
                .contains(&low.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
    });

    for (token, was_quoted) in tokens {
        let clean = token.trim_matches(|c: char| matches!(c, ',' | ';' | '\'' | '(' | ')'));
        if clean.is_empty() {
            continue;
        }
        let low = clean.to_ascii_lowercase();

        // Explicit semantic visual prefix (`visual:"sunset over lake"`, `scene:water`, `looks:...`)
        if let Some(rest) = low
            .strip_prefix("visual:")
            .or_else(|| low.strip_prefix("scene:"))
            .or_else(|| low.strip_prefix("looks:"))
        {
            let term = rest.trim().to_owned();
            if !term.is_empty() {
                out.visual_terms.push(term);
            }
            continue;
        }
        if let Some(rest) = low.strip_prefix("similar:") {
            let id = rest.trim();
            if !id.is_empty() {
                out.similar_to = Some(id.to_owned());
            }
            continue;
        }

        // Explicit speech / transcript prefix (`said:"i was there"`, `speech:...`, `transcript:...`)
        if let Some(rest) = low
            .strip_prefix("said:")
            .or_else(|| low.strip_prefix("speech:"))
            .or_else(|| low.strip_prefix("transcript:"))
        {
            let phrase = rest.trim().to_owned();
            if !phrase.is_empty() {
                out.speech_phrases.push(phrase);
            }
            continue;
        }

        // Quoted multi-word phrase (or quoted phrase accompanied by speech cues like
        // `where the sentence "i was there" is being said`) -> speech transcript query!
        if was_quoted && !low.contains(':') && (has_speech_cue || low.contains(' ')) {
            out.speech_phrases.push(low);
            continue;
        }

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
        if let Some(rest) = low.strip_prefix("lens:")
            && let Some(slug) = parse_lens_name(rest)
        {
            out.lens = Some(slug.to_owned());
            continue;
        }
        if let Some(mc) = parse_metric_token(&low) {
            out.metrics.push(mc);
            continue;
        }
        if parse_visual_keyword(&low, &mut out) {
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
        if has_speech_cue && SPEECH_SCAFFOLD_WORDS.contains(&low.as_str()) {
            continue;
        }
        out.terms.push(low);
    }

    for phrase in &out.speech_phrases {
        out.notes.push(format!(
            "speech \"{phrase}\": searches clips indexed by speech.whisper (audio transcript analysis)"
        ));
    }

    out
}

/// Evaluates whether a clip's analysis summary satisfies all metric constraints, impacts flag,
/// and optional intent lens in `parsed` (requiring visual metric constraints to co-occur on the
/// same timeline bucket whenever per-bucket strips are available!).
#[must_use]
pub fn matches_analysis(parsed: &ParsedQuery, analysis: Option<&ClipAnalysisSummary>) -> bool {
    if !parsed.has_visual_filters() {
        return true;
    }
    let Some(sum) = analysis else {
        return false;
    };
    if parsed.impacts_only && sum.impact_count == 0 {
        return false;
    }
    let lens_flags = parsed
        .lens
        .as_deref()
        .and_then(lens_from_slug)
        .map(|lens| lens.filter().evaluate_summary(sum).0);

    let n = sum
        .focus_strip
        .len()
        .min(sum.exposure_strip.len())
        .min(sum.motion_strip.len())
        .min(sum.shake_strip.len());

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pct = |v: f32| (v.clamp(0.0, 1.0) * 100.0).round() as u8;

    if n == 0 {
        if let Some(lf) = &lens_flags
            && !lf.iter().any(|&b| b)
        {
            return false;
        }
        // Fallback for legacy v1 summaries lacking multi-metric strips.
        let clip_vals = |metric: &str| -> Option<u8> {
            match metric {
                "focus" => Some(pct(sum.mean_sharpness)),
                "exposure" => Some(pct(sum.mean_exposure)),
                "motion" => Some(pct(sum.mean_motion)),
                "shake" => Some(pct(sum.max_shake.max(1.0 - sum.mean_stability))),
                "highlights" => Some(pct(sum.mean_highlight_clip)),
                "shadows" => Some(pct(sum.mean_shadow_clip)),
                "artifacts" => sum.mean_artifacts.map(pct),
                "analog" => sum.mean_analog_artifacts.map(pct),
                "digital" => sum.mean_digital_artifacts.map(pct),
                _ => Some(50),
            }
        };
        return parsed
            .metrics
            .iter()
            .all(|mc| clip_vals(&mc.metric).is_some_and(|v| mc.matches_pct(v)));
    }

    if parsed.metrics.is_empty() {
        return lens_flags.is_none_or(|lf| lf.iter().any(|&b| b));
    }

    let has_scene_metric = parsed.metrics.iter().any(|mc| {
        matches!(
            mc.metric.as_str(),
            "focus" | "exposure" | "motion" | "shake" | "highlights" | "shadows"
        )
    });

    // Check if AT LEAST ONE covered timeline bucket simultaneously satisfies the optional lens
    // AND every metric constraint (respecting per-bucket scene validity for scene metrics).
    for i in 0..n {
        if sum.coverage_mask.get(i).copied() == Some(false) {
            continue;
        }
        if let Some(lf) = &lens_flags
            && !lf.get(i).copied().unwrap_or(false)
        {
            continue;
        }
        if has_scene_metric && sum.valid_mask.get(i).copied() == Some(false) {
            continue;
        }
        let bucket_ok = parsed.metrics.iter().all(|mc| {
            let val = match mc.metric.as_str() {
                "focus" => Some(sum.focus_strip[i]),
                "exposure" => Some(sum.exposure_strip[i]),
                "motion" => Some(sum.motion_strip[i]),
                "shake" => Some(sum.shake_strip[i]),
                "highlights" => Some(
                    sum.highlight_strip
                        .get(i)
                        .copied()
                        .unwrap_or_else(|| pct(sum.mean_highlight_clip)),
                ),
                "shadows" => Some(
                    sum.shadow_strip
                        .get(i)
                        .copied()
                        .unwrap_or_else(|| pct(sum.mean_shadow_clip)),
                ),
                // Explicit artifact queries require measured v3 strips rather than guessing 0 on legacy v2.
                "artifacts" => sum.artifact_strip.get(i).copied(),
                "analog" => sum.analog_strip.get(i).copied(),
                "digital" => sum.digital_strip.get(i).copied(),
                _ => Some(50),
            };
            val.is_some_and(|v| mc.matches_pct(v))
        });
        if bucket_ok {
            return true;
        }
    }
    false
}

/// Explicit speech-search coverage status for one clip (`docs/content-analysis.md`).
/// Prevents false-positive matches on unanalyzed clips once transcripts are enabled.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpeechCoverage {
    /// Clip has a transcript and matches every requested speech phrase.
    Match,
    /// Clip has a transcript and does not match the requested speech phrases.
    NoMatch,
    /// Clip has audio (or unknown audio) and has not been transcribed yet.
    Unanalyzed,
    /// Clip cannot carry speech (e.g. still image or confirmed silent).
    Unavailable,
}

/// Evaluates explicit speech coverage for one clip against `parsed.speech_phrases`.
#[must_use]
pub fn evaluate_speech_coverage(
    parsed: &ParsedQuery,
    transcript: Option<&str>,
    has_audio: bool,
) -> SpeechCoverage {
    if parsed.speech_phrases.is_empty() {
        return SpeechCoverage::Match;
    }
    match transcript {
        Some(tr) => {
            let low = tr.to_ascii_lowercase();
            if parsed.speech_phrases.iter().all(|p| low.contains(p)) {
                SpeechCoverage::Match
            } else {
                SpeechCoverage::NoMatch
            }
        }
        None if !has_audio => SpeechCoverage::Unavailable,
        None => SpeechCoverage::Unanalyzed,
    }
}

/// Returns `true` when `item` satisfies every constraint in `parsed`.
/// When `strict_speech` is true (transcripts exist in the archive), unanalyzed clips
/// never match a speech query — eliminating false positives.
#[must_use]
pub fn matches_clip_with_speech_mode(
    parsed: &ParsedQuery,
    item: &SearchableClip<'_>,
    strict_speech: bool,
) -> bool {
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
    if !matches_analysis(parsed, item.analysis) {
        return false;
    }
    if !parsed.speech_phrases.is_empty() {
        match evaluate_speech_coverage(parsed, item.transcript, true) {
            SpeechCoverage::NoMatch | SpeechCoverage::Unavailable => return false,
            SpeechCoverage::Unanalyzed if strict_speech => return false,
            SpeechCoverage::Match | SpeechCoverage::Unanalyzed => {}
        }
    }
    true
}

/// Returns `true` when `item` satisfies every constraint in `parsed` (permissive on unanalyzed
/// speech until transcripts are enabled; use [`matches_clip_with_speech_mode`] with
/// `strict_speech = true` once transcripts are indexed).
#[must_use]
pub fn matches_clip(parsed: &ParsedQuery, item: &SearchableClip<'_>) -> bool {
    matches_clip_with_speech_mode(parsed, item, false)
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use tapelib_core::analysis::{CLIP_QUALITY_ANALYZER, CLIP_QUALITY_VERSION, QualityBand};
    use tapelib_core::id::{ContentId, IngestId};

    use super::*;
    use crate::time::Confidence;

    fn sample_clip(ts_str: &str, device: &str) -> Clip {
        let ts: Timestamp = ts_str.parse().unwrap();
        Clip {
            id: ContentId::of(device.as_bytes()),
            ingest: IngestId::new(ts),
            primary: "DCIM/DJI_0012.MP4".into(),
            sidecars: vec![],
            device: Some(device.into()),
            raw_time: None,
            time: Some(ts),
            confidence: Confidence::Metadata,
            duration_s: Some(12.0),
        }
    }

    fn summary_with_buckets(
        focus: Vec<u8>,
        exposure: Vec<u8>,
        motion: Vec<u8>,
        shake: Vec<u8>,
        highlights: Vec<u8>,
        shadows: Vec<u8>,
        impact_count: u32,
    ) -> ClipAnalysisSummary {
        ClipAnalysisSummary {
            analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
            version: CLIP_QUALITY_VERSION,
            duration_s: 12.0,
            overall_score: 0.6,
            rating: QualityBand::Fair,
            summary: String::new(),
            best_window: None,
            flags: vec![],
            scene_cut_count: 0,
            impact_count,
            mean_sharpness: 0.7,
            mean_exposure: 0.5,
            mean_stability: 0.5,
            mean_motion: 0.4,
            max_motion: 0.6,
            mean_shake: 0.4,
            max_shake: 0.7,
            mean_shadow_clip: 0.05,
            mean_highlight_clip: 0.25,
            mean_artifacts: None,
            max_artifacts: None,
            mean_analog_artifacts: None,
            mean_digital_artifacts: None,
            max_zoom: None,
            mean_activity: None,
            camera_mode: None,
            dominant_move: None,
            mean_stab_crop: None,
            strip: vec![QualityBand::Fair; focus.len()],
            focus_strip: focus,
            exposure_strip: exposure,
            motion_strip: motion,
            shake_strip: shake,
            highlight_strip: highlights,
            shadow_strip: shadows,
            artifact_strip: Vec::new(),
            analog_strip: Vec::new(),
            digital_strip: Vec::new(),
            zoom_strip: Vec::new(),
            activity_strip: Vec::new(),
            valid_mask: Vec::new(),
            coverage_mask: Vec::new(),
        }
    }

    #[test]
    fn natural_language_date_and_camera_query_matches() {
        let parsed = parse_query("all shots made on the 19.12.2026 by the dji osmo pocket");
        assert_eq!(parsed.dates, vec!["2026-12-19"]);
        assert_eq!(parsed.terms, vec!["dji", "osmo", "pocket"]);

        let clip_ok = sample_clip("2026-12-19T14:22:00Z", "DJI Osmo Pocket 3");
        let clip_wrong_day = sample_clip("2026-12-20T14:22:00Z", "DJI Osmo Pocket 3");
        let clip_wrong_cam = Clip {
            primary: "hdz_0179.ts".into(),
            ..sample_clip("2026-12-19T14:22:00Z", "HDZero DVR")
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
                analysis: None,
                transcript: None,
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
                analysis: None,
                transcript: None,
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
                analysis: None,
                transcript: None,
            }
        ));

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
                analysis: None,
                transcript: None,
            }
        ));
    }

    #[test]
    fn complex_overexposed_shaking_date_camera_and_speech_query_works() {
        let q = parse_query(
            r#"overexposed shaking footage on 19.12.2026 from dji where the sentence "i was there" is being said"#,
        );
        assert_eq!(q.dates, vec!["2026-12-19"]);
        assert_eq!(q.terms, vec!["dji"]);
        assert_eq!(q.speech_phrases, vec!["i was there"]);
        assert!(
            q.metrics
                .iter()
                .any(|m| m.metric == "highlights" && m.min == Some(20))
        );
        assert!(
            q.metrics
                .iter()
                .any(|m| m.metric == "shake" && m.min == Some(40))
        );
        assert!(
            q.notes
                .iter()
                .any(|n| n.contains("audio transcript analysis"))
        );

        let clip = sample_clip("2026-12-19T14:22:00Z", "DJI Osmo Pocket 3");

        // Bucket 1 is BOTH overexposed (highlights=35%) AND shaking (shake=65%) -> MATCH!
        let co_occurring = summary_with_buckets(
            vec![70, 60, 80],
            vec![75, 30, 80],
            vec![30, 70, 20],
            vec![10, 65, 10],
            vec![5, 35, 2],
            vec![0, 0, 0],
            1,
        );
        // Bucket 0 is overexposed (40%) but steady (8%); bucket 2 is shaking (70%) but not overexposed (2%) -> NO MATCH!
        let disjoint = summary_with_buckets(
            vec![70, 70, 70],
            vec![30, 80, 75],
            vec![20, 20, 60],
            vec![8, 10, 70],
            vec![40, 2, 2],
            vec![0, 0, 0],
            1,
        );

        assert!(matches_clip(
            &q,
            &SearchableClip {
                clip: &clip,
                tags: &[],
                shoot_name: None,
                carrier_label: None,
                make: Some("DJI"),
                model: Some("Osmo Pocket 3"),
                analysis: Some(&co_occurring),
                transcript: None,
            }
        ));
        assert!(!matches_clip(
            &q,
            &SearchableClip {
                clip: &clip,
                tags: &[],
                shoot_name: None,
                carrier_label: None,
                make: Some("DJI"),
                model: Some("Osmo Pocket 3"),
                analysis: Some(&disjoint),
                transcript: None,
            }
        ));
        // Once transcripts arrive in the future, speech_phrases enforces exact phrase matching!
        assert!(matches_clip(
            &q,
            &SearchableClip {
                clip: &clip,
                tags: &[],
                shoot_name: None,
                carrier_label: None,
                make: Some("DJI"),
                model: Some("Osmo Pocket 3"),
                analysis: Some(&co_occurring),
                transcript: Some("Hey look, I was there when the drone took off!"),
            }
        ));
        assert!(!matches_clip(
            &q,
            &SearchableClip {
                clip: &clip,
                tags: &[],
                shoot_name: None,
                carrier_label: None,
                make: Some("DJI"),
                model: Some("Osmo Pocket 3"),
                analysis: Some(&co_occurring),
                transcript: Some("Completely unrelated commentary"),
            }
        ));
    }

    #[test]
    fn custom_numeric_scale_ranges_and_inverts_parse_and_filter() {
        let q = parse_query("focus:60..100 shake:!0..35 highlights:>=25 motion:>20");
        assert_eq!(q.metrics.len(), 4);
        assert_eq!(q.metrics[0].metric, "focus");
        assert_eq!(
            (q.metrics[0].min, q.metrics[0].max, q.metrics[0].invert),
            (Some(60), Some(100), false)
        );
        assert_eq!(q.metrics[1].metric, "shake");
        assert_eq!(
            (q.metrics[1].min, q.metrics[1].max, q.metrics[1].invert),
            (Some(0), Some(35), true)
        );
        assert_eq!(q.metrics[2].metric, "highlights");
        assert_eq!(q.metrics[2].min, Some(25));
        assert_eq!(q.metrics[3].metric, "motion");
        assert_eq!(q.metrics[3].min, Some(21));

        let ok = summary_with_buckets(vec![75], vec![50], vec![40], vec![55], vec![30], vec![0], 0);
        let too_steady =
            summary_with_buckets(vec![75], vec![50], vec![40], vec![15], vec![30], vec![0], 0);
        assert!(matches_analysis(&q, Some(&ok)));
        assert!(!matches_analysis(&q, Some(&too_steady)));
    }

    #[test]
    fn orthogonal_artifact_queries_enforce_temporal_cooccurrence_and_validity() {
        // `static` stays locked-camera (motion/shake), while `analog-static` targets analog RF noise.
        let static_q = parse_query("static");
        assert!(static_q.metrics.iter().any(|m| m.metric == "motion"));
        assert!(static_q.metrics.iter().any(|m| m.metric == "shake"));

        let analog_q = parse_query("analog-static");
        assert!(
            analog_q
                .metrics
                .iter()
                .any(|m| m.metric == "analog" && m.min == Some(40))
        );

        let blocky_q = parse_query("blocky");
        assert!(
            blocky_q
                .metrics
                .iter()
                .any(|m| m.metric == "digital" && m.min == Some(40))
        );

        let clean_q = parse_query("focus:>=70 clean");
        assert!(
            clean_q
                .metrics
                .iter()
                .any(|m| m.metric == "artifacts" && m.max == Some(20))
        );

        // Disjoint buckets: bucket 0 is sharp (80%) but noisy (60% artifacts);
        // bucket 1 is clean (5% artifacts) but blurry (30% focus). Must NOT match!
        let mut disjoint = summary_with_buckets(
            vec![80, 30],
            vec![75, 75],
            vec![30, 30],
            vec![10, 10],
            vec![2, 2],
            vec![2, 2],
            0,
        );
        disjoint.artifact_strip = vec![60, 5];
        disjoint.analog_strip = vec![60, 5];
        disjoint.digital_strip = vec![5, 5];
        disjoint.valid_mask = vec![true, true];
        assert!(!matches_analysis(&clean_q, Some(&disjoint)));

        // Co-occurring bucket 1 is both sharp (82%) and clean (8% artifacts) -> MATCH!
        let mut co_ok = disjoint.clone();
        co_ok.focus_strip = vec![80, 82];
        assert!(matches_analysis(&clean_q, Some(&co_ok)));

        // Signal-loss bucket (valid_mask = false) must NOT satisfy scene constraints (`focus:>=70`),
        // even if its raw strip number happened to be high, while `analog:>=50` still finds it!
        let mut signal_loss =
            summary_with_buckets(vec![90], vec![80], vec![10], vec![10], vec![0], vec![0], 0);
        signal_loss.artifact_strip = vec![92];
        signal_loss.analog_strip = vec![92];
        signal_loss.digital_strip = vec![5];
        signal_loss.valid_mask = vec![false];
        assert!(!matches_analysis(
            &parse_query("focus:>=70"),
            Some(&signal_loss)
        ));
        assert!(matches_analysis(
            &parse_query("analog:>=50"),
            Some(&signal_loss)
        ));
        assert!(matches_analysis(
            &parse_query("lens:artifacts"),
            Some(&signal_loss)
        ));

        // Lens + metric co-occurrence: lens:cinematic matches bucket 0, analog:>=50 matches bucket 1 -> NO MATCH!
        let mut lens_disjoint = summary_with_buckets(
            vec![75, 75],
            vec![75, 75],
            vec![35, 35],
            vec![12, 12],
            vec![5, 5],
            vec![5, 5],
            0,
        );
        lens_disjoint.artifact_strip = vec![10, 60];
        lens_disjoint.analog_strip = vec![10, 60];
        lens_disjoint.digital_strip = vec![5, 5];
        lens_disjoint.valid_mask = vec![true, true];
        assert!(!matches_analysis(
            &parse_query("lens:cinematic analog:>=50"),
            Some(&lens_disjoint)
        ));

        // Legacy v2 summary (empty artifact_strip) must NOT falsely satisfy explicit artifact queries.
        let legacy_v2 =
            summary_with_buckets(vec![80], vec![75], vec![30], vec![10], vec![2], vec![2], 0);
        assert!(!matches_analysis(&clean_q, Some(&legacy_v2)));
        assert!(!matches_analysis(&analog_q, Some(&legacy_v2)));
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
