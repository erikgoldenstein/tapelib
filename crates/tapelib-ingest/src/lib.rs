//! The agent side of an ingest (spec §2), independent of where the bytes go: an in-process
//! archive (travel store, CLI import) or the server over HTTPS implement [`Target`].
//!
//! The source is read twice in total, whatever the number of targets: once streamed and hashed
//! (and sent where needed), once uncached for the comparison (S2 `Verified` b).

use std::collections::BTreeMap;
use std::io::{self, Read};

use tapelib_core::event::AgentClock;
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::{CarrierFacts, Failure, WalkAccounting};
use tapelib_core::wire::{Offered, Sealed, SourceEvidence};
use tapelib_io::hash_reader;
use tapelib_ports::{Source, Walk};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("source: {0}")]
    Source(#[source] io::Error),
    #[error(transparent)]
    Failed(Failure),
    #[error("upload offset mismatch: the target has {0} bytes")]
    Offset(u64),
    #[error("{0}")]
    Target(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where an ingest goes. Every call is idempotent or fails cleanly, so a dropped connection or
/// a crash can be resumed with [`resume`].
pub trait Target {
    fn name(&self) -> String;
    fn begin(
        &mut self,
        source_kind: &str,
        carrier: CarrierFacts,
        agent: AgentClock,
        read_only: bool,
    ) -> Result<IngestId>;
    fn scanned(
        &mut self,
        id: IngestId,
        walk: WalkAccounting,
        collisions: Vec<Vec<Vec<u8>>>,
    ) -> Result<()>;
    /// The have-list exchange: returns the contents the target needs.
    fn offer(&mut self, id: IngestId, files: Vec<Offered>) -> Result<Vec<ContentId>>;
    /// Bytes of `c` the target already has staged.
    fn staged_len(&mut self, c: ContentId) -> Result<u64>;
    fn receive(&mut self, c: ContentId, offset: u64, body: &mut dyn Read) -> Result<u64>;
    fn staged(&mut self, id: IngestId) -> Result<()>;
    fn verify(&mut self, id: IngestId, ev: &SourceEvidence) -> Result<Option<String>>;
    fn seal(&mut self, id: IngestId) -> Result<Sealed>;
    /// The ingest's state at the target (`detected` … `sealed`, `failed`), if known.
    fn state(&mut self, id: IngestId) -> Result<Option<String>>;
}

/// Paths that differ only in case collide on many filesystems (S1.4).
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

/// First read of every file: hashes, or the error (nothing is skipped).
pub fn first_read(source: &dyn Source, walk: &Walk) -> Vec<Offered> {
    let mut out = Vec::with_capacity(walk.files.len() + walk.errors.len());
    for f in &walk.files {
        let base = Offered {
            path: f.path.clone(),
            size: f.size,
            mtime_ns: f.mtime_ns,
            digests: None,
            error: None,
        };
        out.push(match source.open(&f.path).and_then(hash_reader) {
            Ok(d) if d.id.size == f.size => Offered {
                digests: Some(d),
                ..base
            },
            Ok(d) => Offered {
                error: Some(format!(
                    "size changed while reading: {} listed, {} read",
                    f.size, d.id.size
                )),
                ..base
            },
            Err(e) => Offered {
                error: Some(e.to_string()),
                ..base
            },
        });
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

/// Second read of every readable file, from the medium.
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

fn still_there(source: &dyn Source) -> Result<()> {
    if source.present() {
        Ok(())
    } else {
        Err(Error::Source(io::Error::new(
            io::ErrorKind::NotFound,
            "source removed",
        )))
    }
}

fn walk(source: &dyn Source) -> Result<Walk> {
    still_there(source)?;
    source.walk().map_err(Error::Source)
}

/// Uploads what `target` is missing, resuming partial uploads at their offset.
fn upload(
    target: &mut dyn Target,
    source: &dyn Source,
    offered: &[Offered],
    missing: &[ContentId],
) -> Result<()> {
    let by_content: BTreeMap<ContentId, &[u8]> = offered
        .iter()
        .filter_map(|o| o.digests.map(|d| (d.id, o.path.as_slice())))
        .collect();
    for c in missing {
        let Some(path) = by_content.get(c) else {
            continue;
        };
        for _attempt in 0..3 {
            // Always ask the target, even when it already has every byte: a complete `.part`
            // left by a crash before its rename is finished (hashed, renamed) only by a
            // `receive` at its end; a finished object answers at once.
            let have = target.staged_len(*c)?;
            let mut r = source.open(path).map_err(Error::Source)?;
            io::copy(&mut Read::take(&mut r, have), &mut io::sink()).map_err(Error::Source)?;
            match target.receive(*c, have, &mut r) {
                Ok(n) if n >= c.size => break,
                Ok(_) | Err(Error::Offset(_)) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// The whole ingest into every target, from detection to seal.
pub fn ingest(
    targets: &mut [&mut dyn Target],
    source: &dyn Source,
    agent: &AgentClock,
) -> Result<Vec<Sealed>> {
    let mut ids = Vec::with_capacity(targets.len());
    for t in targets.iter_mut() {
        ids.push(t.begin(
            source.kind(),
            source.facts(),
            agent.clone(),
            source.read_only(),
        )?);
    }
    let w = walk(source)?;
    let paths: Vec<Vec<u8>> = w.files.iter().map(|f| f.path.clone()).collect();
    let coll = collisions(&paths);
    for (t, id) in targets.iter_mut().zip(&ids) {
        t.scanned(*id, w.accounting, coll.clone())?;
    }
    finish(targets, &ids, source, &w)
}

fn finish(
    targets: &mut [&mut dyn Target],
    ids: &[IngestId],
    source: &dyn Source,
    w: &Walk,
) -> Result<Vec<Sealed>> {
    let offered = first_read(source, w);
    // Read errors from a card that was pulled out are not unreadable files: stop, so the
    // ingest resumes when the card is back instead of sealing with holes.
    still_there(source)?;
    for (t, id) in targets.iter_mut().zip(ids) {
        let missing = t.offer(*id, offered.clone())?;
        upload(&mut **t, source, &offered, &missing)?;
        t.staged(*id)?;
    }
    let ev = second_read(source, &offered);
    still_there(source)?;
    let mut out = Vec::with_capacity(targets.len());
    for (t, id) in targets.iter_mut().zip(ids) {
        t.verify(*id, &ev)?;
        out.push(t.seal(*id)?);
    }
    Ok(out)
}

/// Continues one target's open ingest from the state it was left in (S2.3, S2.5).
pub fn resume(target: &mut dyn Target, id: IngestId, source: &dyn Source) -> Result<Sealed> {
    match target.state(id)?.as_deref() {
        Some("detected") => {
            let w = walk(source)?;
            let paths: Vec<Vec<u8>> = w.files.iter().map(|f| f.path.clone()).collect();
            target.scanned(id, w.accounting, collisions(&paths))?;
            finish(&mut [target], &[id], source, &w).map(|mut v| v.remove(0))
        }
        Some("scanned") => {
            let w = walk(source)?;
            finish(&mut [target], &[id], source, &w).map(|mut v| v.remove(0))
        }
        Some("staged") => {
            let w = walk(source)?;
            let offered = first_read(source, &w);
            let ev = second_read(source, &offered);
            still_there(source)?;
            target.verify(id, &ev)?;
            target.seal(id)
        }
        Some("verified") => target.seal(id),
        other => Err(Error::Target(format!(
            "ingest {id} cannot be resumed from {other:?}"
        ))),
    }
}
