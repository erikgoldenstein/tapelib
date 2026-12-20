//! The send drop folder (J5, PLAN 4.3): an edit saved into the folder is sent for rendering
//! without opening anything. The project is stored and journaled by the server with its hash.
//!
//! - Sent: moved to `sent/` next to the server's receipt (`<name>.json`).
//! - Refused (unresolved or ambiguous references, unknown format): moved to `rejected/` with
//!   the reason (`<name>.txt`), so it is not sent again until the user saves a fixed copy.
//! - Home unreachable or a server fault: left in place and tried again on the next tick.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use tapelib_api::Client;

use crate::config::Send;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Dropped {
    Sent { file: String, receipt: PathBuf },
    Rejected { file: String, why: String },
}

/// The server's format parameter for a project file, or why it cannot be sent.
pub fn format_of(name: &str, edl_rate: Option<f64>) -> Result<String, String> {
    let p = Path::new(name);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("otio") => Ok("otio".into()),
        Some("xml" | "fcpxml7") => Ok("fcp7".into()),
        Some("edl") => {
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let named = stem
                .rsplit_once('@')
                .and_then(|(_, r)| r.parse::<f64>().ok())
                .filter(|r| *r > 0.0 && *r <= 1000.0);
            named
                .or(edl_rate)
                .map(|r| format!("edl:{r}"))
                .ok_or_else(|| {
                    "an EDL does not state its frame rate: name it like cut@25.edl".into()
                })
        }
        e => Err(format!(
            "unsupported project format {e:?} (.otio, FCP7 .xml, .edl)"
        )),
    }
}

/// Project name for the server: the file stem without a rate suffix, URL-safe.
fn project_name(name: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("project");
    let stem = stem.rsplit_once('@').map_or(stem, |(s, _)| s);
    stem.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "_")
}

/// A free path in `dir` for `name` (`name`, then `name-2`, `name-3`, … before the extension).
fn free(dir: &Path, name: &str) -> PathBuf {
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = p.extension().and_then(|e| e.to_str());
    (1..10_000)
        .map(|i| {
            let n = match (i, ext) {
                (1, _) => name.to_owned(),
                (i, Some(e)) => format!("{stem}-{i}.{e}"),
                (i, None) => format!("{stem}-{i}"),
            };
            dir.join(n)
        })
        .find(|p| !p.exists())
        .unwrap_or_else(|| dir.join(name))
}

/// Moves `file` into `sub/` with a note beside it.
fn file_away(
    drop: &Path,
    sub: &str,
    file: &Path,
    note_ext: &str,
    note: &[u8],
) -> std::io::Result<PathBuf> {
    let dir = drop.join(sub);
    std::fs::create_dir_all(&dir)?;
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project");
    let to = free(&dir, name);
    std::fs::rename(file, &to)?;
    let note_path = to.with_extension(format!(
        "{}{note_ext}",
        to.extension()
            .and_then(|e| e.to_str())
            .map(|e| format!("{e}."))
            .unwrap_or_default()
    ));
    std::fs::write(&note_path, note)?;
    Ok(note_path)
}

/// Whether a refusal is the project's fault (4xx: do not send it again) rather than the
/// link's or the server's (try again later).
fn refused(e: &tapelib_ingest::Error) -> bool {
    matches!(e, tapelib_ingest::Error::Target(m) if m.starts_with('4'))
}

/// One look at the drop folder: every settled project file is sent (or set aside).
pub fn scan(cfg: &Send, home: Option<&Client>) -> std::io::Result<Vec<Dropped>> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&cfg.drop) else {
        std::fs::create_dir_all(&cfg.drop)?;
        return Ok(out);
    };
    let mut files: Vec<_> = rd
        .filter_map(std::result::Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .collect();
    files.sort_by_key(std::fs::DirEntry::file_name);
    let settle = Duration::from_secs(cfg.settle_s);
    for e in files {
        let path = e.path();
        let Some(name) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        // Editors' temporary and lock files, and hidden files, are not projects.
        if name.starts_with('.')
            || name.starts_with('~')
            || name.ends_with('~')
            || Path::new(&name)
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("tmp") || x.eq_ignore_ascii_case("part"))
        {
            continue;
        }
        let age = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| SystemTime::now().duration_since(m).ok());
        if age.is_none_or(|a| a < settle) {
            continue;
        }
        let format = match format_of(&name, cfg.edl_rate) {
            Ok(f) => f,
            Err(why) => {
                file_away(&cfg.drop, "rejected", &path, "txt", why.as_bytes())?;
                out.push(Dropped::Rejected { file: name, why });
                continue;
            }
        };
        let Some(c) = home else { continue };
        let bytes = std::fs::read(&path)?;
        let sent: Result<serde_json::Value, _> = c.post_bytes(
            &format!("/v1/projects?format={format}&name={}", project_name(&name)),
            bytes,
        );
        match sent {
            Ok(v) => {
                let receipt = file_away(
                    &cfg.drop,
                    "sent",
                    &path,
                    "json",
                    &serde_json::to_vec_pretty(&v).unwrap_or_default(),
                )?;
                out.push(Dropped::Sent {
                    file: name,
                    receipt,
                });
            }
            Err(e) if refused(&e) => {
                let why = e.to_string();
                file_away(&cfg.drop, "rejected", &path, "txt", why.as_bytes())?;
                out.push(Dropped::Rejected { file: name, why });
            }
            Err(_) => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_names() {
        assert_eq!(format_of("Cut 1.otio", None).unwrap(), "otio");
        assert_eq!(format_of("a.XML", None).unwrap(), "fcp7");
        assert_eq!(format_of("cut@29.97.edl", None).unwrap(), "edl:29.97");
        assert_eq!(format_of("cut.edl", Some(25.0)).unwrap(), "edl:25");
        assert!(
            format_of("cut.edl", None)
                .unwrap_err()
                .contains("cut@25.edl")
        );
        assert!(format_of("notes.txt", None).is_err());
        assert_eq!(project_name("cut@29.97.edl"), "cut");
        assert_eq!(project_name("Trip edit (v2).otio"), "Trip_edit__v2_");
    }

    #[test]
    fn unsendable_files_are_set_aside_and_temp_files_ignored() {
        let t = tempfile::tempdir().unwrap();
        let cfg = Send {
            drop: t.path().join("drop"),
            edl_rate: None,
            settle_s: 0,
        };
        assert!(scan(&cfg, None).unwrap().is_empty(), "creates the folder");
        for n in ["cut.edl", ".~lock.cut.otio#", "half.otio.part", "x.otio"] {
            std::fs::write(cfg.drop.join(n), b"x").unwrap();
        }
        // Home is unreachable: the EDL without a rate is set aside, the OTIO waits.
        let r = scan(&cfg, None).unwrap();
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(matches!(&r[0], Dropped::Rejected { file, .. } if file == "cut.edl"));
        assert!(cfg.drop.join("rejected/cut.edl").is_file());
        assert!(
            std::fs::read_to_string(cfg.drop.join("rejected/cut.edl.txt"))
                .unwrap()
                .contains("frame rate")
        );
        assert!(cfg.drop.join("x.otio").is_file());
        // A second refusal of the same name does not overwrite the first.
        std::fs::write(cfg.drop.join("cut.edl"), b"y").unwrap();
        scan(&cfg, None).unwrap();
        assert!(cfg.drop.join("rejected/cut-2.edl").is_file());
        assert_eq!(
            std::fs::read(cfg.drop.join("rejected/cut.edl")).unwrap(),
            b"x"
        );
    }
}
