//! Three-level streaming validation for uploaded `observations.jsonl` artifacts:
//! 1. Envelope & streaming resource safety (bounded bytes/lines/records/nesting, duplicate-key rejection).
//! 2. Payload validation (built-in typed validators for reserved schemas + lightweight declarative checks).
//! 3. Coverage & temporal plausibility checks.

use std::collections::{BTreeMap, HashSet};
use std::io::BufRead;

use serde::Deserializer;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};

use crate::manifest::{AnalyzerManifest, FieldType, OutputSchemaSpec, is_builtin_schema};
use crate::observation::{
    AUDIO_ENERGY_SCHEMA, LENS_FOCAL_EQUIV_SCHEMA, MARKER_DETECTED_SCHEMA, ObservationEnvelope,
    QUALITY_IMPACT_SCHEMA, QUALITY_SEGMENT_SCHEMA, QUALITY_SEGMENT_V2_SCHEMA, SCENE_CUT_SCHEMA,
    SPEECH_SEGMENT_SCHEMA, VISUAL_EMBEDDING_SCHEMA, VISUAL_TAG_SCHEMA,
};

/// Operational safety limits enforced while streaming `observations.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidationLimits {
    pub max_line_bytes: usize,
    pub max_records: u64,
    pub max_artifact_bytes: u64,
    pub max_nesting_depth: usize,
    pub max_id_len: usize,
}

impl Default for ValidationLimits {
    fn default() -> Self {
        Self {
            max_line_bytes: 256 * 1024,
            max_records: 1_000_000,
            max_artifact_bytes: 512 * 1024 * 1024,
            max_nesting_depth: 32,
            max_id_len: 96,
        }
    }
}

/// Result of streaming and validating an `observations.jsonl` stream.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedStream {
    pub observations_blake3: String,
    pub observations_bytes: u64,
    pub observation_count: u64,
    pub kind_counts: BTreeMap<String, u64>,
}

/// Structured validation error identifying the offending 1-based JSONL line.
#[derive(Debug, thiserror::Error)]
pub enum ValidationError {
    #[error("I/O error while reading observations: {0}")]
    Io(#[from] std::io::Error),
    #[error("artifact exceeded maximum size of {max} bytes")]
    ArtifactTooLarge { max: u64 },
    #[error("line {line}: exceeded maximum line length of {max} bytes")]
    LineTooLong { line: u64, max: usize },
    #[error("exceeded maximum record count of {max}")]
    TooManyRecords { max: u64 },
    #[error("line {line}: invalid JSON: {reason}")]
    InvalidJson { line: u64, reason: String },
    #[error("line {line}: {reason}")]
    InvalidRecord { line: u64, reason: String },
}

/// Parses one JSON string while rejecting duplicate object keys and excessive nesting depth
/// BEFORE constructing a `serde_json::Value`.
pub fn parse_json_no_dupes(input: &str, max_depth: usize) -> Result<serde_json::Value, String> {
    let mut de = serde_json::Deserializer::from_str(input);
    let seed = StrictValueSeed {
        depth: 0,
        max_depth,
    };
    let val = seed.deserialize(&mut de).map_err(|e| e.to_string())?;
    de.end().map_err(|e| e.to_string())?;
    Ok(val)
}

struct StrictValueSeed {
    depth: usize,
    max_depth: usize,
}

impl<'de> DeserializeSeed<'de> for StrictValueSeed {
    type Value = serde_json::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if self.depth > self.max_depth {
            return Err(de::Error::custom(format!(
                "JSON nesting exceeds limit of {}",
                self.max_depth
            )));
        }
        deserializer.deserialize_any(StrictValueVisitor {
            depth: self.depth,
            max_depth: self.max_depth,
        })
    }
}

struct StrictValueVisitor {
    depth: usize,
    max_depth: usize,
}

impl<'de> Visitor<'de> for StrictValueVisitor {
    type Value = serde_json::Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any valid JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::from(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::from(v))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        serde_json::Number::from_f64(v)
            .map(serde_json::Value::Number)
            .ok_or_else(|| de::Error::custom("non-finite floating point number"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(serde_json::Value::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(serde_json::Value::String(v))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut arr = Vec::new();
        while let Some(elem) = seq.next_element_seed(StrictValueSeed {
            depth: self.depth + 1,
            max_depth: self.max_depth,
        })? {
            arr.push(elem);
        }
        Ok(serde_json::Value::Array(arr))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut obj = serde_json::Map::new();
        let mut seen = HashSet::new();
        while let Some(k) = map.next_key::<String>()? {
            if !seen.insert(k.clone()) {
                return Err(de::Error::custom(format!(
                    "duplicate JSON object key {k:?}"
                )));
            }
            let v = map.next_value_seed(StrictValueSeed {
                depth: self.depth + 1,
                max_depth: self.max_depth,
            })?;
            obj.insert(k, v);
        }
        Ok(serde_json::Value::Object(obj))
    }
}

/// Streams, hashes, and validates an `observations.jsonl` reader against an [`AnalyzerManifest`].
///
/// Reads line-by-line with a hard per-line byte ceiling so malicious inputs cannot OOM the server.
pub fn validate_jsonl_stream<R: BufRead>(
    mut reader: R,
    manifest: &AnalyzerManifest,
    max_duration_us: Option<i64>,
    limits: ValidationLimits,
) -> Result<ValidatedStream, ValidationError> {
    let mut hasher = blake3::Hasher::new();
    let mut total_bytes: u64 = 0;
    let mut record_count: u64 = 0;
    let mut line_no: u64 = 0;
    let mut kind_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut buf = Vec::with_capacity(4096);

    loop {
        buf.clear();
        let read = read_bounded_line(&mut reader, &mut buf, limits.max_line_bytes + 1)?;
        if read == 0 {
            break;
        }
        line_no += 1;
        total_bytes = total_bytes.saturating_add(read as u64);
        if total_bytes > limits.max_artifact_bytes {
            return Err(ValidationError::ArtifactTooLarge {
                max: limits.max_artifact_bytes,
            });
        }
        if read > limits.max_line_bytes {
            return Err(ValidationError::LineTooLong {
                line: line_no,
                max: limits.max_line_bytes,
            });
        }
        hasher.update(&buf);

        let line_str = std::str::from_utf8(&buf).map_err(|e| ValidationError::InvalidJson {
            line: line_no,
            reason: format!("non-UTF-8 bytes: {e}"),
        })?;
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }

        record_count += 1;
        if record_count > limits.max_records {
            return Err(ValidationError::TooManyRecords {
                max: limits.max_records,
            });
        }

        let raw = parse_json_no_dupes(trimmed, limits.max_nesting_depth).map_err(|reason| {
            ValidationError::InvalidJson {
                line: line_no,
                reason,
            }
        })?;
        let env: ObservationEnvelope =
            serde_json::from_value(raw).map_err(|e| ValidationError::InvalidRecord {
                line: line_no,
                reason: format!("envelope mismatch: {e}"),
            })?;

        validate_envelope(&env, manifest, max_duration_us, limits).map_err(|reason| {
            ValidationError::InvalidRecord {
                line: line_no,
                reason,
            }
        })?;

        let schema_key = format!("{}@{}", env.kind, env.schema);
        *kind_counts.entry(schema_key).or_insert(0) += 1;
    }

    Ok(ValidatedStream {
        observations_blake3: hasher.finalize().to_hex().to_string(),
        observations_bytes: total_bytes,
        observation_count: record_count,
        kind_counts,
    })
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let newline_pos = available.iter().position(|&b| b == b'\n');
        let take = match newline_pos {
            Some(pos) => pos + 1,
            None => available.len(),
        };
        let remaining = max_bytes.saturating_sub(total);
        let to_copy = take.min(remaining);
        out.extend_from_slice(&available[..to_copy]);
        reader.consume(to_copy);
        total += to_copy;
        if newline_pos.is_some() && to_copy == take {
            break;
        }
        if total >= max_bytes {
            break;
        }
    }
    Ok(total)
}

/// Validates a single [`ObservationEnvelope`] against the analyzer manifest and schema rules.
pub fn validate_envelope(
    env: &ObservationEnvelope,
    manifest: &AnalyzerManifest,
    max_duration_us: Option<i64>,
    limits: ValidationLimits,
) -> Result<(), String> {
    if env.kind.is_empty()
        || env.kind.len() > limits.max_id_len
        || !env.kind.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
        })
    {
        return Err(format!("invalid observation kind {:?}", env.kind));
    }
    if env.schema == 0 {
        return Err("schema version must be >= 1".into());
    }
    if !manifest.allows_output(&env.kind, env.schema) {
        return Err(format!(
            "analyzer {:?} is not authorized to emit {}@{}",
            manifest.id, env.kind, env.schema
        ));
    }

    match (env.start_us, env.end_us) {
        (None, None) => {}
        (Some(s), Some(e)) => {
            if s < 0 || e < 0 {
                return Err(format!("negative media timestamp ({s}..{e})"));
            }
            if e < s {
                return Err(format!("end_us ({e}) < start_us ({s})"));
            }
            if let Some(dur) = max_duration_us {
                // Allow a small 5-second container rounding slack over probed duration.
                let ceiling = dur.saturating_add(5_000_000);
                if s > ceiling || e > ceiling {
                    return Err(format!(
                        "observation interval [{s}, {e}) exceeds clip duration {dur}us"
                    ));
                }
            }
        }
        _ => {
            return Err("start_us and end_us must either both be null or both be present".into());
        }
    }

    if let Some(c) = env.confidence
        && (!c.is_finite() || !(0.0..=1.0).contains(&c))
    {
        return Err(format!("confidence must be finite in [0, 1], got {c}"));
    }

    let obj = env
        .payload
        .as_object()
        .ok_or_else(|| "observation payload must be a JSON object".to_owned())?;

    // Built-in schemas ALWAYS enforce their strict typed Rust validators (cannot be overridden).
    if is_builtin_schema(&env.kind, env.schema) {
        validate_builtin_payload(&env.kind, env.schema, obj)?;
    } else if let Some(spec) = manifest
        .outputs
        .iter()
        .find(|o| o.kind == env.kind && o.schema == env.schema)
    {
        validate_declarative_payload(spec, obj)?;
    }

    Ok(())
}

fn validate_builtin_payload(
    kind: &str,
    schema: u32,
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let req_unit_f64 = |k: &str| -> Result<(), String> {
        let v = obj
            .get(k)
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| format!("missing numeric field {k:?}"))?;
        if !v.is_finite() || !(0.0..=1.0).contains(&v) {
            return Err(format!("field {k:?} must be in [0, 1], got {v}"));
        }
        Ok(())
    };
    let req_num = |k: &str| -> Result<f64, String> {
        let v = obj
            .get(k)
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| format!("missing numeric field {k:?}"))?;
        if !v.is_finite() {
            return Err(format!("field {k:?} must be finite"));
        }
        Ok(v)
    };

    let opt_unit_f64 = |k: &str| -> Result<(), String> {
        if let Some(raw) = obj.get(k)
            && !raw.is_null()
        {
            let v = raw
                .as_f64()
                .ok_or_else(|| format!("optional field {k:?} must be numeric"))?;
            if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                return Err(format!("field {k:?} must be in [0, 1], got {v}"));
            }
        }
        Ok(())
    };

    match (kind, schema) {
        (k, s) if (k, s) == QUALITY_SEGMENT_V2_SCHEMA => {
            for field in [
                "sharpness",
                "exposure",
                "motion",
                "shake",
                "jerk",
                "mean_luma",
                "shadow_clip",
                "highlight_clip",
                "contrast",
            ] {
                req_unit_f64(field)?;
            }
            Ok(())
        }
        (k, s) if (k, s) == QUALITY_SEGMENT_SCHEMA => {
            for field in [
                "sharpness",
                "exposure",
                "motion",
                "shake",
                "jerk",
                "artifacts",
                "analog_artifacts",
                "digital_artifacts",
                "mean_luma",
                "shadow_clip",
                "highlight_clip",
                "contrast",
            ] {
                req_unit_f64(field)?;
            }
            opt_unit_f64("valid_fraction")?;
            if let Some(conf) = obj.get("confidence").and_then(serde_json::Value::as_object) {
                for ck in ["sharpness", "exposure", "motion", "shake", "artifacts"] {
                    if let Some(v) = conf.get(ck).and_then(serde_json::Value::as_f64)
                        && (!v.is_finite() || !(0.0..=1.0).contains(&v))
                    {
                        return Err(format!("confidence.{ck} must be in [0, 1], got {v}"));
                    }
                }
            }
            Ok(())
        }
        (k, s) if (k, s) == QUALITY_IMPACT_SCHEMA => {
            req_unit_f64("severity")?;
            Ok(())
        }
        (k, s) if (k, s) == SCENE_CUT_SCHEMA => {
            req_unit_f64("strength")?;
            Ok(())
        }
        (k, s) if (k, s) == SPEECH_SEGMENT_SCHEMA => {
            let text = obj
                .get("text")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "speech.segment@1 requires string field \"text\"".to_owned())?;
            if text.len() > 64 * 1024 {
                return Err("speech.segment@1 text exceeds 64 KiB".into());
            }
            Ok(())
        }
        (k, s) if (k, s) == VISUAL_EMBEDDING_SCHEMA => {
            let model = obj
                .get("model")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "visual.embedding@1 requires string field \"model\"".to_owned())?;
            if model.is_empty() || model.len() > 128 {
                return Err("visual.embedding@1 model must be 1..=128 bytes".into());
            }
            let dim = obj
                .get("dim")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| "visual.embedding@1 requires integer field \"dim\"".to_owned())?;
            if !(16..=4096).contains(&dim) {
                return Err(format!(
                    "visual.embedding@1 dim must be in 16..=4096, got {dim}"
                ));
            }
            let vec = obj
                .get("vector")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| "visual.embedding@1 requires array field \"vector\"".to_owned())?;
            if vec.len() as u64 != dim {
                return Err(format!(
                    "visual.embedding@1 vector length {} does not match dim {dim}",
                    vec.len()
                ));
            }
            for v in vec {
                let Some(f) = v.as_f64() else {
                    return Err("visual.embedding@1 vector entries must be numbers".into());
                };
                if !f.is_finite() {
                    return Err("visual.embedding@1 vector entries must be finite".into());
                }
            }
            if let Some(cap) = obj.get("caption").and_then(serde_json::Value::as_str)
                && cap.len() > 4096
            {
                return Err("visual.embedding@1 caption exceeds 4 KiB".into());
            }
            if let Some(tags) = obj.get("tags").and_then(serde_json::Value::as_array) {
                if tags.len() > 64 {
                    return Err("visual.embedding@1 tags exceeds 64 items".into());
                }
                for t in tags {
                    if t.as_str().is_none_or(|s| s.is_empty() || s.len() > 128) {
                        return Err(
                            "visual.embedding@1 tags must be non-empty strings <= 128 bytes".into(),
                        );
                    }
                }
            }
            Ok(())
        }
        (k, s) if (k, s) == VISUAL_TAG_SCHEMA => {
            let label = obj
                .get("label")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "visual.tag@1 requires string field \"label\"".to_owned())?;
            if label.is_empty() || label.len() > 128 {
                return Err("visual.tag@1 label must be 1..=128 bytes".into());
            }
            req_unit_f64("score")?;
            Ok(())
        }
        (k, s) if (k, s) == MARKER_DETECTED_SCHEMA => {
            let raw = obj
                .get("raw")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "marker.detected@1 requires string field \"raw\"".to_owned())?;
            if raw.is_empty() || raw.len() > 2048 {
                return Err("marker.detected@1 raw payload out of bounds".into());
            }
            let carrier = obj
                .get("carrier")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "marker.detected@1 requires string field \"carrier\"".to_owned())?;
            if !matches!(carrier, "qr" | "audio" | "light") {
                return Err(format!("unknown marker carrier {carrier:?}"));
            }
            Ok(())
        }
        (k, s) if (k, s) == AUDIO_ENERGY_SCHEMA => {
            let _ = req_num("rms_db")?;
            let _ = req_num("peak_db")?;
            Ok(())
        }
        (k, s) if (k, s) == LENS_FOCAL_EQUIV_SCHEMA => {
            let f = req_num("focal_mm_ff")?;
            if !(6.0..=1500.0).contains(&f) {
                return Err(format!("focal_mm_ff out of range: {f}"));
            }
            let f_min = req_num("focal_min_mm_ff")?;
            let f_max = req_num("focal_max_mm_ff")?;
            if f_min <= 0.0 || f_max < f_min {
                return Err(format!("invalid focal bounds [{f_min}, {f_max}]"));
            }
            req_unit_f64("confidence")?;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_declarative_payload(
    spec: &OutputSchemaSpec,
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    for req in &spec.required_fields {
        if !obj.contains_key(req) {
            return Err(format!(
                "schema {}@{} missing required field {req:?}",
                spec.kind, spec.schema
            ));
        }
    }
    for (field, expected) in &spec.allowed_types {
        if let Some(val) = obj.get(field) {
            let ok = match expected {
                FieldType::String => val.is_string(),
                FieldType::Number => val.as_f64().is_some_and(f64::is_finite),
                FieldType::Integer => val.is_i64() || val.is_u64(),
                FieldType::Boolean => val.is_boolean(),
                FieldType::Array => val.is_array(),
                FieldType::Object => val.is_object(),
            };
            if !ok {
                return Err(format!(
                    "schema {}@{} field {field:?} expected {:?}",
                    spec.kind, spec.schema, expected
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::clip_quality_manifest;

    #[test]
    fn duplicate_keys_are_rejected() {
        let err = parse_json_no_dupes(r#"{"a":1,"a":2}"#, 16).unwrap_err();
        assert!(err.contains("duplicate"), "got {err}");
    }

    #[test]
    fn validates_streaming_quality_jsonl_and_rejects_unauthorized_kind() {
        let m = clip_quality_manifest();
        let ok_line = r#"{"kind":"scene.cut","schema":1,"start_us":2500000,"end_us":2500000,"confidence":0.9,"payload":{"strength":0.85}}"#;
        let res = validate_jsonl_stream(
            ok_line.as_bytes(),
            &m,
            Some(10_000_000),
            ValidationLimits::default(),
        )
        .unwrap();
        assert_eq!(res.observation_count, 1);
        assert_eq!(res.kind_counts.get("scene.cut@1"), Some(&1));

        let bad_kind = r#"{"kind":"speech.segment","schema":1,"start_us":0,"end_us":1000,"payload":{"text":"hi"}}"#;
        let err = validate_jsonl_stream(
            bad_kind.as_bytes(),
            &m,
            Some(10_000_000),
            ValidationLimits::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not authorized"), "got {err}");
    }

    #[test]
    fn enforces_line_byte_limits_before_allocating() {
        let m = clip_quality_manifest();
        let big = format!(
            r#"{{"kind":"scene.cut","schema":1,"payload":{{"pad":"{}"}}}}"#,
            "x".repeat(512)
        );
        let limits = ValidationLimits {
            max_line_bytes: 128,
            ..ValidationLimits::default()
        };
        let err = validate_jsonl_stream(big.as_bytes(), &m, None, limits).unwrap_err();
        assert!(matches!(err, ValidationError::LineTooLong { .. }));
    }
}
