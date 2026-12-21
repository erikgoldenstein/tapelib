//! Hierarchical project tags with inheritance.
//!
//! A clip can belong to `0..N` projects via tags. A tag `child` is an element of `parent`
//! whenever `child == parent` or `child` starts with `parent` followed by a segment boundary
//! (`'-'`, `'/'`, or `':'`). For example:
//! - `animal-documentary-part-10` is an element of `animal-documentary`
//! - `animal-documentary/part-10` is an element of `animal-documentary`
//! - `animal-documentary-part-10` is NOT an element of `animal-documentary-part-1`

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;

/// Normalizes a user-entered tag to a clean lowercase hierarchical slug.
#[must_use]
pub fn normalize_tag(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut last_sep = true;
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
            last_sep = false;
        } else if matches!(c, '-' | '/' | ':' | ' ' | '\t') && !last_sep {
            out.push(if c == '/' || c == ':' { c } else { '-' });
            last_sep = true;
        }
    }
    while out.ends_with(['-', '/', ':']) {
        out.pop();
    }
    (!out.is_empty()).then_some(out)
}

/// Parses a comma- or newline-separated list of tags into normalized, deduplicated slugs.
#[must_use]
pub fn parse_tag_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split([',', ';', '\n']) {
        if let Some(t) = normalize_tag(part)
            && !out.contains(&t)
        {
            out.push(t);
        }
    }
    out
}

/// Returns `true` when `clip_tag` equals `query_tag` or is a hierarchical descendant of it
/// across a `-`, `/`, or `:` segment boundary.
#[must_use]
pub fn tag_matches(clip_tag: &str, query_tag: &str) -> bool {
    let Some(ct) = normalize_tag(clip_tag) else {
        return false;
    };
    let Some(qt) = normalize_tag(query_tag) else {
        return false;
    };
    if ct == qt {
        return true;
    }
    ct.strip_prefix(&qt)
        .is_some_and(|rest| rest.starts_with(['-', '/', ':']))
}

/// Structural child-segment markers that imply a parent project even before any clip is tagged
/// directly with the parent (e.g. `animal-documentary-part-10` → `animal-documentary`).
const STRUCTURAL_CHILD_MARKERS: &[&str] = &[
    "-part-",
    "-ep-",
    "-episode-",
    "-chapter-",
    "-scene-",
    "-day-",
    "-reel-",
    "-cut-",
    "-broll",
    "-interview",
    "-selects",
    "-cam-",
];

/// Infers ancestor project tags for `tag` from `/` / `:` paths and structural `-part-N` style
/// suffixes.
#[must_use]
pub fn inferred_ancestors(tag: &str) -> Vec<String> {
    let Some(t) = normalize_tag(tag) else {
        return Vec::new();
    };
    let mut ancestors = BTreeSet::new();
    // 1. Slash / colon hierarchy: `a/b/c` -> `a`, `a/b`
    for (idx, ch) in t.char_indices() {
        if matches!(ch, '/' | ':') && idx > 0 {
            ancestors.insert(t[..idx].to_owned());
        }
    }
    // 2. Structural hyphen suffixes: `animal-documentary-part-10` -> `animal-documentary`
    let mut cur = t.as_str();
    loop {
        let mut found = None;
        for marker in STRUCTURAL_CHILD_MARKERS {
            if let Some(pos) = cur.rfind(marker)
                && pos > 0
            {
                let prefix = &cur[..pos];
                if found.is_none_or(|best: &str| prefix.len() > best.len()) {
                    found = Some(prefix);
                }
            }
        }
        if let Some(parent) = found {
            ancestors.insert(parent.to_owned());
            cur = parent;
        } else {
            break;
        }
    }
    ancestors.into_iter().collect()
}

/// Summary of one project tag in the hierarchy, including inherited clips from descendant tags.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSummary {
    pub tag: String,
    pub parent: Option<String>,
    pub depth: usize,
    pub direct_count: usize,
    pub total_count: usize,
    pub contents: Vec<ContentId>,
}

/// Builds the full hierarchical tag tree across all tagged contents, including virtual ancestor
/// projects (such as `animal-documentary` when clips are tagged `animal-documentary-part-10`).
#[must_use]
pub fn build_tag_tree(by_content: &BTreeMap<ContentId, Vec<String>>) -> Vec<TagSummary> {
    let mut direct: BTreeMap<String, BTreeSet<ContentId>> = BTreeMap::new();
    let mut all_tags: BTreeSet<String> = BTreeSet::new();

    for (&cid, tags) in by_content {
        for raw in tags {
            if let Some(t) = normalize_tag(raw) {
                direct.entry(t.clone()).or_default().insert(cid);
                all_tags.insert(t.clone());
                for anc in inferred_ancestors(&t) {
                    all_tags.insert(anc);
                }
            }
        }
    }

    // Compute closest parent for every tag in `all_tags` (longest strict ancestor in `all_tags`).
    let mut parent_of: BTreeMap<String, Option<String>> = BTreeMap::new();
    for t in &all_tags {
        let best = all_tags
            .iter()
            .filter(|cand| *cand != t && tag_matches(t, cand))
            .max_by_key(|cand| cand.len())
            .cloned();
        parent_of.insert(t.clone(), best);
    }

    // Compute depth and inherited content set for every tag.
    let mut summaries: BTreeMap<String, TagSummary> = BTreeMap::new();
    for t in &all_tags {
        let mut depth = 0usize;
        let mut cur = parent_of.get(t).and_then(Clone::clone);
        while let Some(p) = cur {
            depth += 1;
            cur = parent_of.get(&p).and_then(Clone::clone);
        }
        let direct_set = direct.get(t);
        let direct_count = direct_set.map_or(0, BTreeSet::len);
        let mut inherited: BTreeSet<ContentId> = BTreeSet::new();
        for (&cid, tags) in by_content {
            if tags.iter().any(|ct| tag_matches(ct, t)) {
                inherited.insert(cid);
            }
        }
        summaries.insert(
            t.clone(),
            TagSummary {
                tag: t.clone(),
                parent: parent_of.get(t).cloned().flatten(),
                depth,
                direct_count,
                total_count: inherited.len(),
                contents: inherited.into_iter().collect(),
            },
        );
    }

    // Emit in deterministic pre-order DFS so children always appear right under their parent.
    let mut children: BTreeMap<Option<String>, Vec<String>> = BTreeMap::new();
    for s in summaries.values() {
        children
            .entry(s.parent.clone())
            .or_default()
            .push(s.tag.clone());
    }
    for list in children.values_mut() {
        list.sort();
    }

    let mut out = Vec::with_capacity(summaries.len());
    walk_tag_tree(None, &children, &summaries, &mut out);
    out
}

fn walk_tag_tree(
    parent: Option<String>,
    children: &BTreeMap<Option<String>, Vec<String>>,
    summaries: &BTreeMap<String, TagSummary>,
    out: &mut Vec<TagSummary>,
) {
    if let Some(list) = children.get(&parent) {
        for tag in list {
            if let Some(s) = summaries.get(tag) {
                out.push(s.clone());
            }
            walk_tag_tree(Some(tag.clone()), children, summaries, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hierarchical_inheritance_matches_boundaries_only() {
        assert!(tag_matches(
            "animal-documentary-part-10",
            "animal-documentary"
        ));
        assert!(tag_matches(
            "animal-documentary/part-10",
            "animal-documentary"
        ));
        assert!(tag_matches(
            "animal-documentary-part-10-broll",
            "animal-documentary-part-10"
        ));
        assert!(!tag_matches(
            "animal-documentary-part-10",
            "animal-documentary-part-1"
        ));
    }

    #[test]
    fn tree_infers_parent_project_and_aggregates_clips() {
        let c1 = ContentId::of(b"clip-1");
        let c2 = ContentId::of(b"clip-2");
        let c3 = ContentId::of(b"clip-3");
        let mut map = BTreeMap::new();
        map.insert(c1, vec!["animal-documentary-part-10".into()]);
        map.insert(
            c2,
            vec!["animal-documentary-part-11".into(), "best-of-2026".into()],
        );
        map.insert(c3, vec!["animal-documentary".into()]);

        let tree = build_tag_tree(&map);
        let root = tree.iter().find(|t| t.tag == "animal-documentary").unwrap();
        assert_eq!(root.depth, 0);
        assert_eq!(root.direct_count, 1);
        assert_eq!(root.total_count, 3);
        assert!(root.contents.contains(&c1));
        assert!(root.contents.contains(&c2));
        assert!(root.contents.contains(&c3));

        let p10 = tree
            .iter()
            .find(|t| t.tag == "animal-documentary-part-10")
            .unwrap();
        assert_eq!(p10.parent.as_deref(), Some("animal-documentary"));
        assert_eq!(p10.depth, 1);
        assert_eq!(p10.total_count, 1);
    }
}
