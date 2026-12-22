//! Canonical idempotence keys and deterministic parameter hashing (`docs/content-analysis.md`).
//!
//! Uses an explicit canonical JSON representation (sorted object keys, normalized numbers,
//! rejecting non-finite floats) hashed with BLAKE3 so Rust and Python workers agree byte-for-byte.

use std::fmt;

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;

use crate::manifest::AnalyzerManifest;

/// Logical computation key for one analyzer configuration on one immutable original.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AnalysisKey {
    pub content_id: ContentId,
    pub analyzer_id: String,
    pub analyzer_version: u32,
    /// Hex BLAKE3 prefix (32 lowercase hex chars = 128 bits) of canonical effective parameters.
    pub params_hash: String,
}

impl AnalysisKey {
    #[must_use]
    pub fn storage_key(&self) -> String {
        format!(
            "{}:{}:v{}:{}",
            self.content_id, self.analyzer_id, self.analyzer_version, self.params_hash
        )
    }

    /// Relative path below archive root:
    /// `derived/analysis/<content_id>/<analyzer_id>/v<version>/<params_hash>`.
    #[must_use]
    pub fn relative_dir(&self) -> String {
        format!(
            "derived/analysis/{}/{}/v{}/{}",
            self.content_id, self.analyzer_id, self.analyzer_version, self.params_hash
        )
    }
}

impl fmt::Display for AnalysisKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.storage_key())
    }
}

/// Errors from canonical parameter serialization.
#[derive(Debug, thiserror::Error)]
pub enum CanonicalError {
    #[error("non-finite floating point number in canonical parameters")]
    NonFiniteNumber,
}

/// Serializes any JSON value into a deterministic canonical UTF-8 JSON string:
/// - Object keys sorted lexicographically by UTF-8 bytes
/// - No insignificant whitespace
/// - `-0.0` normalized to `0`; integral floats like `16000.0` normalized to `16000`
pub fn canonical_json(value: &serde_json::Value) -> Result<String, CanonicalError> {
    let mut out = String::new();
    write_canonical(value, &mut out)?;
    Ok(out)
}

fn write_canonical(v: &serde_json::Value, out: &mut String) -> Result<(), CanonicalError> {
    match v {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(CanonicalError::NonFiniteNumber);
                }
                if f == 0.0 {
                    out.push('0');
                } else if f.fract() == 0.0
                    && (-9_007_199_254_740_992.0..=9_007_199_254_740_992.0).contains(&f)
                {
                    #[allow(clippy::cast_possible_truncation)]
                    out.push_str(&(f as i64).to_string());
                } else {
                    out.push_str(&f.to_string());
                }
            } else {
                return Err(CanonicalError::NonFiniteNumber);
            }
        }
        serde_json::Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()));
        }
        serde_json::Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                out.push(':');
                write_canonical(&map[k], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Computes the deterministic 32-hex-char BLAKE3 parameter hash for an [`AnalyzerManifest`]
/// plus optional runtime overrides (already merged with defaults).
///
/// Includes:
/// - `input` specification (stream, rendition, selection, sample_rate, channels, require_exact_pts)
/// - `outputs` schema IDs (sorted)
/// - `model_revision`
/// - `parameters`
///
/// Explicitly excludes worker hostname, retry attempts, priority, and wall-clock timestamps.
pub fn compute_params_hash(
    manifest: &AnalyzerManifest,
    param_overrides: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<String, CanonicalError> {
    let mut effective_params = serde_json::Map::new();
    for (k, v) in &manifest.parameters {
        effective_params.insert(k.clone(), v.clone());
    }
    if let Some(ov) = param_overrides {
        for (k, v) in ov {
            effective_params.insert(k.clone(), v.clone());
        }
    }
    let mut schemas = manifest.output_schema_ids();
    schemas.sort();
    let payload = serde_json::json!({
        "input": manifest.input,
        "model_revision": manifest.model_revision,
        "outputs": schemas,
        "parameters": serde_json::Value::Object(effective_params),
    });
    let canonical = canonical_json(&payload)?;
    let digest = blake3::hash(canonical.as_bytes()).to_hex();
    Ok(digest[..32].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::clip_quality_manifest;

    #[test]
    fn canonical_json_is_order_independent_and_normalizes_numbers() {
        let a = serde_json::json!({"b": 16000.0, "a": [-0.0, 1.5, true]});
        let b = serde_json::json!({"a": [0, 1.5, true], "b": 16000});
        assert_eq!(
            canonical_json(&a).unwrap(),
            r#"{"a":[0,1.5,true],"b":16000}"#
        );
        assert_eq!(canonical_json(&a).unwrap(), canonical_json(&b).unwrap());
    }

    #[test]
    fn params_hash_is_stable_and_sensitive_to_parameters() {
        let m = clip_quality_manifest();
        let h1 = compute_params_hash(&m, None).unwrap();
        let h2 = compute_params_hash(&m, None).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 32);

        let mut ov = serde_json::Map::new();
        ov.insert("max_segments".into(), serde_json::json!(128));
        let h3 = compute_params_hash(&m, Some(&ov)).unwrap();
        assert_ne!(h1, h3);
    }
}
