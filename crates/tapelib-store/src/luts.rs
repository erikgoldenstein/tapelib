//! Uploaded 3D LUTs (`.cube`) and project-scoped default camera/profile LUT mapping rules.
//!
//! Persisted under `<archive_root>/derived/luts/` (`files/<id>.cube` + atomic `index.json`),
//! outside the immutable custody journal so LUT libraries and grading defaults can be updated
//! freely without touching archive custody records.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tapelib_io::durable::{create_dir_all_durable, fsync_dir};
use tapelib_media::ColorProfileInfo;
use tapelib_organize::tags::{normalize_tag, tag_matches};

use crate::{Error, Result, io_at};

/// Maximum uploaded `.cube` LUT file size (16 MiB — comfortably fits 65×65×65 LUTs).
pub const MAX_LUT_BYTES: usize = 16 << 20;

/// One uploaded `.cube` 3D LUT stored in the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LutEntry {
    pub id: String,
    pub name: String,
    pub file_name: String,
    /// 3D LUT cube grid dimension `N` (`N×N×N` entries, e.g. 17, 33, 65).
    pub size: u32,
    pub byte_len: u64,
    pub created_at: String,
}

/// Default LUT mapping rule binding `(camera, color_profile)` optionally within a `project` tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LutRule {
    pub id: String,
    /// Project tag scope (`None` = global default; `Some("doc-part-10")` = project-scoped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Case-insensitive camera name pattern (e.g. `"Lumix S9"`, `"Sony ZV-1"`, `"DJI Osmo Nano"`,
    /// or `"*"` / `""` for any camera).
    pub camera: String,
    /// Normalized color profile slug (e.g. `"v-log"`, `"s-log3"`, `"s-log2"`, `"hlg2"`, `"d-log-m"`,
    /// or `"*"` for any profile).
    pub profile: String,
    /// Target [`LutEntry::id`].
    pub lut_id: String,
}

/// Complete LUT library & default rules snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LutCatalog {
    #[serde(default)]
    pub luts: Vec<LutEntry>,
    #[serde(default)]
    pub rules: Vec<LutRule>,
}

/// Result of resolving the default LUT for a clip in an optional browsing-project context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResolvedLut {
    pub lut: LutEntry,
    pub rule_id: String,
    /// Human-readable explanation of which rule won (e.g. `"browsing project #trip-day2"`,
    /// `"project #trip-day2"`, `"global default"`).
    pub matched_scope: String,
}

/// Validated `.cube` header metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct CubeSummary {
    pub title: Option<String>,
    pub size: u32,
    pub entries: usize,
}

/// Validates an Adobe/Resolve `.cube` 3D LUT file and returns its grid size and optional `TITLE`.
pub fn parse_cube_summary(bytes: &[u8]) -> std::result::Result<CubeSummary, String> {
    if bytes.is_empty() {
        return Err("LUT file is empty".into());
    }
    if bytes.len() > MAX_LUT_BYTES {
        return Err(format!(
            "LUT file exceeds {} MiB limit",
            MAX_LUT_BYTES >> 20
        ));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "LUT file must be UTF-8 .cube text")?;
    let mut title: Option<String> = None;
    let mut size: Option<u32> = None;
    let mut entries = 0usize;

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("TITLE")
            && rest.chars().next().is_none_or(char::is_whitespace)
        {
            let t = rest.trim().trim_matches('"').trim();
            if !t.is_empty() {
                title = Some(t.to_owned());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("LUT_3D_SIZE")
            && rest.chars().next().is_none_or(char::is_whitespace)
        {
            let n: u32 = rest
                .trim()
                .parse()
                .map_err(|_| "invalid LUT_3D_SIZE value")?;
            if !(2..=65).contains(&n) {
                return Err(format!("LUT_3D_SIZE {n} out of supported range 2..=65"));
            }
            size = Some(n);
            continue;
        }
        if line.starts_with("DOMAIN_MIN")
            || line.starts_with("DOMAIN_MAX")
            || line.starts_with("LUT_3D_INPUT_RANGE")
        {
            continue;
        }
        if line.starts_with("LUT_1D_SIZE") {
            return Err("1D .cube LUTs are not supported; upload a 3D .cube LUT".into());
        }
        let mut parts = line.split_whitespace();
        let (Some(a), Some(b), Some(c), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("unexpected line in .cube LUT: {line:?}"));
        };
        if a.parse::<f32>().is_err() || b.parse::<f32>().is_err() || c.parse::<f32>().is_err() {
            return Err(format!("non-numeric RGB triple in .cube LUT: {line:?}"));
        }
        entries += 1;
    }

    let size = size.ok_or_else(|| "missing LUT_3D_SIZE header in .cube file".to_owned())?;
    let expected = (size as usize) * (size as usize) * (size as usize);
    if entries != expected {
        return Err(format!(
            "LUT_3D_SIZE {size} expects {expected} RGB entries, found {entries}"
        ));
    }
    Ok(CubeSummary {
        title,
        size,
        entries,
    })
}

/// Directory holding uploaded LUTs and `index.json`.
#[must_use]
pub fn luts_dir(root: &Path) -> PathBuf {
    root.join("derived").join("luts")
}

/// Path to one stored `.cube` file.
#[must_use]
pub fn lut_file_path(root: &Path, id: &str) -> Option<PathBuf> {
    if !safe_id(id) {
        return None;
    }
    Some(luts_dir(root).join("files").join(format!("{id}.cube")))
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Reads the current LUT catalog (empty default if none uploaded yet).
pub fn load_catalog(root: &Path) -> Result<LutCatalog> {
    let idx = luts_dir(root).join("index.json");
    if !idx.exists() {
        return Ok(LutCatalog::default());
    }
    let bytes = fs::read(&idx).map_err(io_at(&idx))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::BadPath(format!("corrupt LUT index {}: {e}", idx.display())))
}

/// Atomically persists the LUT catalog (`index.json.tmp` -> fsync -> rename -> fsync dir).
pub fn save_catalog(root: &Path, cat: &LutCatalog) -> Result<()> {
    let dir = luts_dir(root);
    create_dir_all_durable(&dir).map_err(io_at(&dir))?;
    let target = dir.join("index.json");
    let tmp = dir.join(format!("index.json.tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(cat)
        .map_err(|e| Error::BadPath(format!("serialize LUT catalog: {e}")))?;
    {
        let mut f = fs::File::create(&tmp).map_err(io_at(&tmp))?;
        f.write_all(&bytes).map_err(io_at(&tmp))?;
        f.sync_all().map_err(io_at(&tmp))?;
    }
    fs::rename(&tmp, &target).map_err(io_at(&target))?;
    fsync_dir(&dir).map_err(io_at(&dir))?;
    Ok(())
}

/// Uploads and registers a validated `.cube` 3D LUT file.
pub fn add_lut(
    root: &Path,
    file_name: &str,
    display_name: Option<&str>,
    bytes: &[u8],
) -> Result<LutEntry> {
    let summary = parse_cube_summary(bytes).map_err(Error::BadPath)?;
    let cid = tapelib_core::id::ContentId::of(bytes);
    let hex: String = cid
        .to_string()
        .rsplit('-')
        .next()
        .unwrap_or("lut")
        .chars()
        .take(12)
        .collect();
    let id = format!("lut-{hex}");
    let clean_file = Path::new(file_name)
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| format!("{id}.cube"), str::to_owned);
    let stem = clean_file
        .strip_suffix(".cube")
        .or_else(|| clean_file.strip_suffix(".CUBE"))
        .unwrap_or(&clean_file);
    let name = display_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(summary.title)
        .unwrap_or_else(|| stem.to_owned());

    let files_dir = luts_dir(root).join("files");
    create_dir_all_durable(&files_dir).map_err(io_at(&files_dir))?;
    let dest = files_dir.join(format!("{id}.cube"));
    let tmp = files_dir.join(format!("{id}.cube.tmp.{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp).map_err(io_at(&tmp))?;
        f.write_all(bytes).map_err(io_at(&tmp))?;
        f.sync_all().map_err(io_at(&tmp))?;
    }
    fs::rename(&tmp, &dest).map_err(io_at(&dest))?;
    fsync_dir(&files_dir).map_err(io_at(&files_dir))?;

    let mut cat = load_catalog(root)?;
    let entry = LutEntry {
        id: id.clone(),
        name,
        file_name: clean_file,
        size: summary.size,
        byte_len: bytes.len() as u64,
        created_at: jiff::Timestamp::now().to_string(),
    };
    if let Some(existing) = cat.luts.iter_mut().find(|l| l.id == id) {
        *existing = entry.clone();
    } else {
        cat.luts.push(entry.clone());
    }
    save_catalog(root, &cat)?;
    Ok(entry)
}

/// Deletes an uploaded LUT and any rules referencing it.
pub fn delete_lut(root: &Path, id: &str) -> Result<bool> {
    if !safe_id(id) {
        return Err(Error::BadPath(format!("invalid LUT id {id:?}")));
    }
    let mut cat = load_catalog(root)?;
    let before = cat.luts.len();
    cat.luts.retain(|l| l.id != id);
    cat.rules.retain(|r| r.lut_id != id);
    if let Some(path) = lut_file_path(root, id)
        && path.exists()
    {
        let _ = fs::remove_file(&path);
    }
    if cat.luts.len() == before {
        Ok(false)
    } else {
        save_catalog(root, &cat)?;
        Ok(true)
    }
}

/// Creates or updates a default LUT rule for `(project, camera, profile)`.
/// Updating an existing rule with the exact same `(project, camera, profile)` replaces its `lut_id`.
pub fn upsert_rule(
    root: &Path,
    project: Option<&str>,
    camera: &str,
    profile: &str,
    lut_id: &str,
) -> Result<LutRule> {
    let mut cat = load_catalog(root)?;
    if !cat.luts.iter().any(|l| l.id == lut_id) {
        return Err(Error::BadPath(format!("unknown LUT id {lut_id:?}")));
    }
    let norm_project = project
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(normalize_tag);
    let norm_camera = camera.trim().to_owned();
    let norm_profile = normalize_profile_key(profile);
    if norm_profile.is_empty() {
        return Err(Error::BadPath(
            "color profile must not be empty (use '*' for any)".into(),
        ));
    }

    if let Some(existing) = cat.rules.iter_mut().find(|r| {
        r.project == norm_project
            && r.camera.eq_ignore_ascii_case(&norm_camera)
            && r.profile.eq_ignore_ascii_case(&norm_profile)
    }) {
        lut_id.clone_into(&mut existing.lut_id);
        let out = existing.clone();
        save_catalog(root, &cat)?;
        return Ok(out);
    }

    let key_str = format!(
        "{}|{}|{}",
        norm_project.as_deref().unwrap_or("*"),
        norm_camera.to_ascii_lowercase(),
        norm_profile
    );
    let hash = tapelib_core::id::ContentId::of(key_str.as_bytes()).to_string();
    let suffix: String = hash
        .rsplit('-')
        .next()
        .unwrap_or("rule")
        .chars()
        .take(10)
        .collect();
    let rule = LutRule {
        id: format!("rule-{suffix}"),
        project: norm_project,
        camera: norm_camera,
        profile: norm_profile,
        lut_id: lut_id.to_owned(),
    };
    cat.rules.push(rule.clone());
    save_catalog(root, &cat)?;
    Ok(rule)
}

/// Removes a LUT rule by ID.
pub fn delete_rule(root: &Path, rule_id: &str) -> Result<bool> {
    let mut cat = load_catalog(root)?;
    let before = cat.rules.len();
    cat.rules.retain(|r| r.id != rule_id);
    if cat.rules.len() == before {
        Ok(false)
    } else {
        save_catalog(root, &cat)?;
        Ok(true)
    }
}

fn normalize_profile_key(raw: &str) -> String {
    let t = raw.trim().to_ascii_lowercase();
    if t == "*" || t == "any" {
        return "*".into();
    }
    match t.as_str() {
        "slog2" | "s-log2" | "pp7" => "s-log2".into(),
        "slog3" | "s-log3" | "s-log3-cine" | "pp8" | "pp9" => "s-log3".into(),
        "hlg2" | "pp10" => "hlg2".into(),
        "vlog" | "v-log" | "v-log l" => "v-log".into(),
        "dlogm" | "d-log m" | "d-log-m" | "dlog-m" => "d-log-m".into(),
        _ => t,
    }
}

fn normalize_camera_haystack(raw: &str) -> String {
    raw.to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn camera_matches(rule_camera: &str, clip_camera: Option<&str>) -> Option<usize> {
    let rc = rule_camera.trim();
    if rc.is_empty() || rc == "*" {
        return Some(0);
    }
    let clip_cam = clip_camera?;
    let hay = normalize_camera_haystack(clip_cam);
    let needle = normalize_camera_haystack(rc);
    if needle.is_empty() {
        return Some(0);
    }
    // Direct token-normalized substring match (handles "Sony ZV-1" vs "SONY ZV1", "DC-S9" vs "Lumix S9")
    let hay_compact: String = hay.chars().filter(|c| !c.is_whitespace()).collect();
    let needle_compact: String = needle.chars().filter(|c| !c.is_whitespace()).collect();
    let tokens_match = needle.split_whitespace().all(|tok| {
        hay.contains(tok)
            || hay_compact.contains(tok)
            // Alias Lumix S9 <-> DC-S9
            || (tok == "lumix" && hay.contains("panasonic"))
            || (tok == "s9" && hay_compact.contains("dcs9"))
    });
    if hay.contains(&needle) || hay_compact.contains(&needle_compact) || tokens_match {
        Some(needle.len())
    } else {
        None
    }
}

fn profile_matches(rule_profile: &str, clip_profile: Option<&ColorProfileInfo>) -> Option<usize> {
    let rp = normalize_profile_key(rule_profile);
    if rp == "*" {
        return Some(0);
    }
    let cp = clip_profile?;
    // Never match a generic `v-log` rule against a baked-in Real Time LUT (`v-log-rtl`).
    if cp.baked_lut && rp == "v-log" {
        return None;
    }
    if normalize_profile_key(&cp.profile) == rp {
        Some(rp.len() + 10)
    } else {
        None
    }
}

/// Resolves the default LUT for a clip with precedence:
/// 1. Currently browsed project (walking up its hierarchical parents if needed, deepest match wins),
/// 2. Most specific project among the clip's assigned `clip_tags` (deepest/longest matching tag wins),
/// 3. Global default rule (`project == None`).
///
/// Within the same project tier, exact color profile beats `*` and more specific camera patterns
/// beat generic/wildcard patterns.
#[must_use]
pub fn resolve_lut(
    catalog: &LutCatalog,
    camera_name: Option<&str>,
    color_profile: Option<&ColorProfileInfo>,
    clip_tags: &[String],
    browsing_project: Option<&str>,
) -> Option<ResolvedLut> {
    let norm_browsing = browsing_project
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(normalize_tag);

    let mut best: Option<((u8, usize, usize, usize), &LutRule, String)> = None;

    for rule in &catalog.rules {
        let Some(cam_score) = camera_matches(&rule.camera, camera_name) else {
            continue;
        };
        let Some(prof_score) = profile_matches(&rule.profile, color_profile) else {
            continue;
        };

        let (tier, proj_specificity, scope_label) = match &rule.project {
            Some(rp) => {
                if let Some(bp) = &norm_browsing
                    && tag_matches(bp, rp)
                {
                    (3u8, rp.len(), format!("browsing project #{rp}"))
                } else if clip_tags.iter().any(|ct| tag_matches(ct, rp)) {
                    (2u8, rp.len(), format!("project #{rp}"))
                } else {
                    continue;
                }
            }
            None => (1u8, 0usize, "global default".to_owned()),
        };

        let rank = (tier, proj_specificity, prof_score, cam_score);
        if best.as_ref().is_none_or(|(b, _, _)| rank > *b) {
            best = Some((rank, rule, scope_label));
        }
    }

    let (_, rule, matched_scope) = best?;
    let lut = catalog.luts.iter().find(|l| l.id == rule.lut_id)?.clone();
    Some(ResolvedLut {
        lut,
        rule_id: rule.id.clone(),
        matched_scope,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_cube(title: &str) -> Vec<u8> {
        use std::fmt::Write as _;
        let mut s = format!("TITLE \"{title}\"\nLUT_3D_SIZE 2\n");
        for b in [0.0, 1.0] {
            for g in [0.0, 1.0] {
                for r in [0.0, 1.0] {
                    let _ = writeln!(s, "{r:.4} {g:.4} {b:.4}");
                }
            }
        }
        s.into_bytes()
    }

    #[test]
    fn cube_upload_and_project_specificity_and_browsing_precedence() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let lut_global =
            add_lut(root, "vlog-rec709.cube", None, &identity_cube("V-Log Base")).unwrap();
        let lut_parent = add_lut(root, "vlog-doc.cube", None, &identity_cube("Doc Grade")).unwrap();
        let lut_child = add_lut(
            root,
            "vlog-part10.cube",
            None,
            &identity_cube("Part 10 Grade"),
        )
        .unwrap();
        let lut_other = add_lut(
            root,
            "vlog-client.cube",
            None,
            &identity_cube("Client Grade"),
        )
        .unwrap();

        upsert_rule(root, None, "Lumix S9", "v-log", &lut_global.id).unwrap();
        upsert_rule(root, Some("doc"), "Lumix S9", "v-log", &lut_parent.id).unwrap();
        upsert_rule(
            root,
            Some("doc-part-10"),
            "Lumix S9",
            "v-log",
            &lut_child.id,
        )
        .unwrap();
        upsert_rule(root, Some("client-a"), "Lumix S9", "v-log", &lut_other.id).unwrap();

        let cat = load_catalog(root).unwrap();
        let vlog = ColorProfileInfo {
            profile: "v-log".into(),
            label: "V-Log (ungraded)".into(),
            primaries: Some("V-Gamut".into()),
            is_log: true,
            baked_lut: false,
            baked_lut_name: None,
            baked_lut_opacity: None,
            evidence: "test".into(),
        };

        // 1. No tags, no browsing project -> global default wins (matches Panasonic DC-S9 too!).
        let r0 = resolve_lut(&cat, Some("Panasonic DC-S9"), Some(&vlog), &[], None).unwrap();
        assert_eq!(r0.lut.id, lut_global.id);

        // 2. Clip tagged with both `doc` and `doc-part-10` -> most specific project wins!
        let tags = vec!["doc".into(), "doc-part-10".into(), "client-a".into()];
        let r1 = resolve_lut(&cat, Some("Panasonic Lumix S9"), Some(&vlog), &tags, None).unwrap();
        assert_eq!(r1.lut.id, lut_child.id);
        assert!(r1.matched_scope.contains("doc-part-10"));

        // 3. Currently browsing `client-a` -> browsing project wins over the clip's more-specific `doc-part-10`!
        let r2 = resolve_lut(
            &cat,
            Some("Panasonic Lumix S9"),
            Some(&vlog),
            &tags,
            Some("client-a"),
        )
        .unwrap();
        assert_eq!(r2.lut.id, lut_other.id);
        assert!(r2.matched_scope.contains("browsing project #client-a"));

        // 4. Baked Real Time LUT on Lumix S9 (`v-log-rtl`) must NOT receive the ungraded `v-log` LUT!
        let rtl = ColorProfileInfo {
            profile: "v-log-rtl".into(),
            label: "V-Log + Real Time LUT (CineTeal, 100%)".into(),
            primaries: Some("V-Gamut".into()),
            is_log: false,
            baked_lut: true,
            baked_lut_name: Some("CineTeal.cube".into()),
            baked_lut_opacity: Some(100),
            evidence: "test".into(),
        };
        assert!(resolve_lut(&cat, Some("Panasonic Lumix S9"), Some(&rtl), &tags, None).is_none());
    }
}
