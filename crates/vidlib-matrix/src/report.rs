//! Markdown matrix from probe records: ✅/⚠/❌ per device (label) and field, a per-reader
//! breakdown, and reader errors.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::field::{Cmp, FIELDS, compare};
use crate::probe::{NATIVE, ORACLES, Record, Status};

#[allow(clippy::too_many_lines)] // three tables, written out in order
#[must_use]
pub fn render(records: &[Record]) -> String {
    let labels: BTreeSet<&str> = records.iter().map(|r| r.label.as_str()).collect();
    let mut md = String::new();
    let _ = writeln!(md, "# Native-vs-oracle matrix (Phase 0.9)\n");
    let _ = writeln!(
        md,
        "Native readers: {}. Oracles: {}. Files: {}.\n",
        NATIVE.join(", "),
        ORACLES.join(", "),
        records.len()
    );
    let _ = writeln!(
        md,
        "✅ a native reader agrees with every oracle on every file · ⚠ partly (some files \
         missing natively, oracles disagree, UTC offset lost, or native-only and unverified) · \
         ❌ native disagrees on some file, or never has a field the oracles have.\n"
    );

    // Field × label.
    let _ = write!(md, "| field |");
    for l in &labels {
        let _ = write!(md, " {l} |");
    }
    let _ = write!(md, "\n|---|");
    for _ in &labels {
        let _ = write!(md, "---|");
    }
    md.push('\n');
    for f in FIELDS {
        let cells: Vec<String> = labels
            .iter()
            .map(|l| {
                let st: Vec<Status> = records
                    .iter()
                    .filter(|r| r.label == *l)
                    .filter_map(|r| r.fields.get(*f).map(|x| x.status))
                    .collect();
                cell(&st)
            })
            .collect();
        if cells.iter().all(String::is_empty) {
            continue;
        }
        let _ = writeln!(md, "| `{f}` | {} |", cells.join(" | "));
    }

    // Native reader × field: how often each reader's own value agrees with all oracles.
    let _ = writeln!(md, "\n## Per native reader\n");
    let _ = writeln!(
        md,
        "agree / disagree with the oracles (files where both have the field)\n"
    );
    let _ = write!(md, "| field |");
    for n in NATIVE {
        let _ = write!(md, " {n} |");
    }
    let _ = write!(md, "\n|---|");
    for _ in NATIVE {
        let _ = write!(md, "---|");
    }
    md.push('\n');
    for f in FIELDS {
        let mut row = Vec::new();
        let mut any = false;
        for n in NATIVE {
            let (mut agree, mut disagree) = (0, 0);
            for r in records {
                let Some(fr) = r.fields.get(*f) else { continue };
                let Some(v) = fr.native.get(*n) else { continue };
                if fr.oracle.is_empty() {
                    continue;
                }
                if fr.oracle.values().all(|o| compare(f, v, o) == Cmp::Equal) {
                    agree += 1;
                } else {
                    disagree += 1;
                }
            }
            any |= agree + disagree > 0;
            row.push(if agree + disagree == 0 {
                String::new()
            } else {
                format!("{agree} / {disagree}")
            });
        }
        if any {
            let _ = writeln!(md, "| `{f}` | {} |", row.join(" | "));
        }
    }

    // Reader errors.
    let mut errs: BTreeMap<(&str, &str), (usize, &str)> = BTreeMap::new();
    for r in records {
        for (name, run) in &r.readers {
            if let Some(e) = run.errors.first() {
                let entry = errs
                    .entry((r.label.as_str(), name.as_str()))
                    .or_insert((0, e));
                entry.0 += 1;
            }
        }
    }
    if !errs.is_empty() {
        let _ = writeln!(
            md,
            "\n## Reader errors\n\n| device | reader | files | first error |\n|---|---|---|---|"
        );
        for ((l, n), (c, e)) in errs {
            let e: String = e
                .chars()
                .take(160)
                .collect::<String>()
                .replace('|', "\\|")
                .replace('\n', " ");
            let _ = writeln!(md, "| {l} | {n} | {c} | {e} |");
        }
    }
    md
}

fn cell(st: &[Status]) -> String {
    if st.is_empty() {
        return String::new();
    }
    let count = |s: Status| st.iter().filter(|x| **x == s).count();
    let (m, p, d, mi, no) = (
        count(Status::Match),
        count(Status::Partial),
        count(Status::Differs),
        count(Status::Missing),
        count(Status::NativeOnly),
    );
    let sym = if d > 0 || mi == st.len() {
        "❌"
    } else if m == st.len() {
        "✅"
    } else {
        "⚠"
    };
    let mut parts = vec![format!("{m}/{}", st.len())];
    for (n, what) in [
        (p, "partial"),
        (d, "differs"),
        (mi, "missing"),
        (no, "native-only"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    }
    format!("{sym} {}", parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells() {
        assert_eq!(cell(&[Status::Match, Status::Match]), "✅ 2/2");
        assert_eq!(cell(&[Status::Match, Status::Missing]), "⚠ 1/2, 1 missing");
        assert_eq!(cell(&[Status::Missing]), "❌ 0/1, 1 missing");
        assert_eq!(cell(&[Status::Match, Status::Differs]), "❌ 1/2, 1 differs");
        assert_eq!(cell(&[]), "");
    }
}
