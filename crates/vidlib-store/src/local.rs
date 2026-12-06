//! Ingest a [`Source`] into an [`Archive`] in the same process: the same steps the agent runs
//! over the network (travel store, tests, the CLI's folder import).

use std::collections::BTreeMap;

use vidlib_core::event::AgentClock;
use vidlib_core::id::ContentId;
use vidlib_io::hash_reader;
use vidlib_ports::Source;

use crate::{Archive, Error, Offered, Result, Sealed, SourceEvidence};

/// Paths that differ only in case or Unicode normalization collide on many filesystems (S1.4).
#[must_use]
pub fn collisions(paths: &[Vec<u8>]) -> Vec<Vec<Vec<u8>>> {
    let mut by: BTreeMap<String, Vec<Vec<u8>>> = BTreeMap::new();
    for p in paths {
        by.entry(String::from_utf8_lossy(p).to_lowercase())
            .or_default()
            .push(p.clone());
    }
    by.into_values().filter(|v| v.len() > 1).collect()
}

/// First read of every file: hashes plus errors (nothing is skipped).
pub fn first_read(source: &dyn Source, walk: &vidlib_ports::Walk) -> Vec<Offered> {
    let mut out = Vec::with_capacity(walk.files.len() + walk.errors.len());
    for f in &walk.files {
        let r = source.open(&f.path).and_then(hash_reader);
        match r {
            Ok(d) if d.id.size == f.size => out.push(Offered {
                path: f.path.clone(),
                size: f.size,
                mtime_ns: f.mtime_ns,
                digests: Some(d),
                error: None,
            }),
            Ok(d) => out.push(Offered {
                path: f.path.clone(),
                size: f.size,
                mtime_ns: f.mtime_ns,
                digests: None,
                error: Some(format!(
                    "size changed while reading: {} listed, {} read",
                    f.size, d.id.size
                )),
            }),
            Err(e) => out.push(Offered {
                path: f.path.clone(),
                size: f.size,
                mtime_ns: f.mtime_ns,
                digests: None,
                error: Some(e.to_string()),
            }),
        }
    }
    for (p, e) in &walk.errors {
        out.push(Offered {
            path: p.clone(),
            size: 0,
            mtime_ns: None,
            digests: None,
            error: Some(e.clone()),
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Second read of every readable file, from the medium (S2 `Verified` b).
#[must_use]
pub fn second_read(source: &dyn Source, offered: &[Offered]) -> SourceEvidence {
    let mut ev = SourceEvidence {
        uncached: true,
        ..SourceEvidence::default()
    };
    for o in offered.iter().filter(|o| o.digests.is_some()) {
        // An unreadable file is absent from the evidence: the check fails for that path.
        if let Ok(r) = source.reread_uncached(&o.path) {
            ev.uncached &= r.is_guaranteed();
            ev.reread.push((o.path.clone(), r.digests.id));
        }
    }
    ev
}

/// The whole ingest, start to seal.
pub fn ingest(archive: &mut Archive, source: &dyn Source, agent: &str) -> Result<Sealed> {
    let id = archive.begin(
        source.kind(),
        source.facts(),
        AgentClock {
            agent: agent.to_owned(),
            ..AgentClock::default()
        },
        source.read_only(),
    )?;
    let walk = source.walk().map_err(|e| Error::Io {
        path: "source".into(),
        source: e,
    })?;
    let paths: Vec<Vec<u8>> = walk.files.iter().map(|f| f.path.clone()).collect();
    archive.scanned(id, walk.accounting, collisions(&paths))?;
    proceed(archive, id, source, &walk)
}

/// Continues an open ingest from whatever state it was left in (after a crash or a removed
/// carrier that came back): the agent side of S2.3 and S2.5.
pub fn resume(
    archive: &mut Archive,
    id: vidlib_core::id::IngestId,
    source: &dyn Source,
) -> Result<Sealed> {
    let state = archive
        .open_ingests()
        .into_iter()
        .find(|(i, _)| *i == id)
        .map(|(_, s)| s);
    match state {
        Some("detected") => {
            let walk = source.walk().map_err(|e| Error::Io {
                path: "source".into(),
                source: e,
            })?;
            let paths: Vec<Vec<u8>> = walk.files.iter().map(|f| f.path.clone()).collect();
            archive.scanned(id, walk.accounting, collisions(&paths))?;
            proceed(archive, id, source, &walk)
        }
        Some("scanned") => {
            let walk = source.walk().map_err(|e| Error::Io {
                path: "source".into(),
                source: e,
            })?;
            proceed(archive, id, source, &walk)
        }
        Some("staged") => {
            let walk = source.walk().map_err(|e| Error::Io {
                path: "source".into(),
                source: e,
            })?;
            let offered = first_read(source, &walk);
            archive.verify(id, &second_read(source, &offered))?;
            archive.seal(id)
        }
        Some(_) => archive.seal(id),
        None => Err(Error::UnknownIngest(id)),
    }
}

fn proceed(
    archive: &mut Archive,
    id: vidlib_core::id::IngestId,
    source: &dyn Source,
    walk: &vidlib_ports::Walk,
) -> Result<Sealed> {
    let offered = first_read(source, walk);
    let missing = archive.offer(id, offered.clone())?;
    let by_content: BTreeMap<ContentId, Vec<u8>> = offered
        .iter()
        .filter_map(|o| o.digests.map(|d| (d.id, o.path.clone())))
        .collect();
    for c in missing {
        let path = &by_content[&c];
        let have = archive.staged_len(c);
        let mut r = source.open(path).map_err(|e| Error::Io {
            path: String::from_utf8_lossy(path).into_owned().into(),
            source: e,
        })?;
        std::io::copy(&mut std::io::Read::take(&mut r, have), &mut std::io::sink()).map_err(
            |e| Error::Io {
                path: "source".into(),
                source: e,
            },
        )?;
        archive.receive(c, have, r)?;
    }
    archive.staged(id)?;
    let ev = second_read(source, &offered);
    archive.verify(id, &ev)?;
    archive.seal(id)
}
