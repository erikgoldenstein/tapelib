//! The catalog: a projection of the journal into SQLite (spec S2.1, S3.5; ADR 0005).
//!
//! - [`Catalog::apply`] takes journal entries in order, each in one transaction, and records
//!   the last applied `seq`: the catalog never runs ahead of the journal.
//! - [`Catalog::dump`] is canonical (sorted, no row IDs or apply times), so a catalog rebuilt
//!   from the journal can be compared with the live one byte for byte.
//! - Everything here can be deleted and rebuilt; only the journal and the archive are truth.

use std::path::Path;
use std::str::FromStr;

use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use tapelib_core::event::{self, CopyState, kind};
use tapelib_core::id::{ContentId, CopyId, IngestId};
use tapelib_core::ingest::{Manifest, ManifestFile, Stored};
use tapelib_core::protection::{Facts, FailureDomain, Location, Verification};
use tapelib_journal::Entry;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("catalog: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("catalog: bad payload in entry {seq} ({kind}): {source}")]
    Payload {
        seq: u64,
        kind: String,
        source: serde_json::Error,
    },
    #[error("catalog is at seq {catalog}, the entry is {entry}: entries must be applied in order")]
    OutOfOrder { catalog: u64, entry: u64 },
    #[error("catalog: unknown event kind {0:?}")]
    UnknownKind(String),
    #[error("catalog: {0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Bumped whenever the same journal would project to a different catalog. A catalog built by
/// another version is emptied on open and rebuilt from the journal (the journal is the truth).
/// 2: the latest sealed holder of a content wins (a re-ingest replaces a copy that failed).
/// 3: `asset_tags` table for hierarchical project tags.
/// 4: `annotation_decisions` table for durable `annotation.accepted` / `annotation.rejected` events.
/// 5: `verification_latest.seq` orders verification updates and reclaim withdrawals by durable journal sequence.
/// 6: `copies` lifecycle table (`CopyId`, `copy.retired`, generation binding; ADR 0017) replaces `verification_latest`.
pub const PROJECTION: u32 = 7;

const SCHEMA: &str = r"
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS locations (
  id TEXT PRIMARY KEY, device TEXT NOT NULL, domain TEXT NOT NULL, max_age_s INTEGER NOT NULL,
  store TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS ingests (
  id TEXT PRIMARY KEY, source_kind TEXT NOT NULL, carrier TEXT NOT NULL, agent TEXT NOT NULL,
  state TEXT NOT NULL, detected_at TEXT NOT NULL, updated_at TEXT NOT NULL, dir TEXT,
  manifest_blake3 TEXT, mhl_blake3 TEXT, snapshot TEXT, reason TEXT, resumable INTEGER,
  reduced_guarantee TEXT, walk TEXT) STRICT;
CREATE TABLE IF NOT EXISTS occurrences (
  ingest TEXT NOT NULL, path BLOB NOT NULL, size INTEGER NOT NULL, mtime_ns TEXT,
  content TEXT, xxh64 TEXT, stored_in TEXT, error TEXT, PRIMARY KEY (ingest, path)) STRICT;
CREATE INDEX IF NOT EXISTS occurrences_content ON occurrences(content);
CREATE TABLE IF NOT EXISTS contents (
  id TEXT PRIMARY KEY, size INTEGER NOT NULL, xxh64 TEXT, ingest TEXT NOT NULL, path BLOB NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS verifications (
  seq INTEGER NOT NULL, location TEXT NOT NULL, content TEXT NOT NULL, at TEXT NOT NULL,
  ok INTEGER NOT NULL, method TEXT NOT NULL, uncached INTEGER NOT NULL,
  copy_id TEXT, generation TEXT,
  PRIMARY KEY (seq, content)) STRICT;
CREATE TABLE IF NOT EXISTS copies (
  copy_id TEXT PRIMARY KEY,
  content TEXT NOT NULL,
  location TEXT NOT NULL,
  state TEXT NOT NULL,
  generation TEXT,
  verified_at TEXT NOT NULL,
  seq INTEGER NOT NULL,
  retired_at TEXT,
  retired_reason TEXT,
  authorization_id TEXT) STRICT;
CREATE INDEX IF NOT EXISTS copies_content_loc ON copies(content, location, state);
CREATE INDEX IF NOT EXISTS copies_loc_state ON copies(location, state);
CREATE TABLE IF NOT EXISTS declared_losses (
  content TEXT PRIMARY KEY,
  location TEXT NOT NULL,
  reason TEXT NOT NULL,
  actor TEXT NOT NULL,
  at TEXT NOT NULL,
  seq INTEGER NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS capabilities (location TEXT PRIMARY KEY, body TEXT NOT NULL, at TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS overrides (seq INTEGER PRIMARY KEY, ingest TEXT NOT NULL, by TEXT NOT NULL, level TEXT NOT NULL, at TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS probes (content TEXT PRIMARY KEY, tool TEXT NOT NULL, body TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS clock_periods (seq INTEGER PRIMARY KEY, device TEXT NOT NULL, body TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS shoot_decisions (seq INTEGER PRIMARY KEY, body TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS derivatives (content TEXT NOT NULL, recipe TEXT NOT NULL, version INTEGER NOT NULL, derived TEXT NOT NULL, path TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (content, recipe)) STRICT;
CREATE TABLE IF NOT EXISTS health (content TEXT PRIMARY KEY, ok INTEGER NOT NULL, tool TEXT NOT NULL, body TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS projects (project TEXT PRIMARY KEY, body TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS renders (project TEXT PRIMARY KEY, body TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS asset_tags (content TEXT NOT NULL, tag TEXT NOT NULL, PRIMARY KEY (content, tag)) STRICT;
CREATE INDEX IF NOT EXISTS asset_tags_tag ON asset_tags(tag);
CREATE TABLE IF NOT EXISTS sweeps (
  seq INTEGER PRIMARY KEY, location TEXT NOT NULL, at TEXT NOT NULL, covered INTEGER NOT NULL,
  digest TEXT NOT NULL, body TEXT NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS annotation_decisions (
  seq INTEGER PRIMARY KEY,
  decision TEXT NOT NULL,
  proposal_id TEXT NOT NULL,
  semantic_key TEXT NOT NULL,
  kind TEXT NOT NULL,
  at TEXT NOT NULL,
  body TEXT NOT NULL) STRICT;
CREATE INDEX IF NOT EXISTS annotation_decisions_proposal ON annotation_decisions(proposal_id);
CREATE INDEX IF NOT EXISTS annotation_decisions_semantic ON annotation_decisions(semantic_key);
CREATE INDEX IF NOT EXISTS sweeps_location_at ON sweeps(location, at);
CREATE INDEX IF NOT EXISTS verifications_content ON verifications(content, location);
";

#[derive(Debug)]
pub struct Catalog {
    db: Connection,
}

/// An ingest as the catalog knows it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct IngestRow {
    pub id: String,
    pub source_kind: String,
    pub state: String,
    pub detected_at: String,
    pub updated_at: String,
    pub dir: Option<String>,
    pub reason: Option<String>,
    pub resumable: Option<bool>,
    pub reduced_guarantee: Option<String>,
}

/// Where a content's bytes live in the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub ingest: IngestId,
    pub dir: String,
    pub path: Vec<u8>,
    pub xxh64: Option<u64>,
}

/// Content table row for a sealed original.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentRow {
    pub size: u64,
    pub xxh64: Option<String>,
    pub ingest: IngestId,
    pub path: Vec<u8>,
}

/// Detailed occurrence of a content inside an ingest manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OccurrenceRow {
    pub ingest: String,
    pub path: Vec<u8>,
    pub size: u64,
    pub mtime_ns: Option<String>,
    pub stored_in: Option<String>,
    pub error: Option<String>,
}

/// Latest verification record for one `(content, location)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationDetailRow {
    pub location: String,
    pub at: String,
    pub ok: bool,
    pub method: Option<String>,
    pub uncached: Option<bool>,
}

/// One projected physical copy incarnation from the `copies` lifecycle table (ADR 0017).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyRow {
    pub copy_id: CopyId,
    pub content: ContentId,
    pub location: String,
    pub state: CopyState,
    pub generation: Option<String>,
    pub verified_at: Timestamp,
    pub seq: u64,
    pub retired_at: Option<String>,
    pub retired_reason: Option<String>,
    pub authorization_id: Option<CopyId>,
}

fn row_to_copy(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<CopyRow>> {
    let copy_id_s: String = r.get(0)?;
    let content_s: String = r.get(1)?;
    let location: String = r.get(2)?;
    let state_s: String = r.get(3)?;
    let generation: Option<String> = r.get(4)?;
    let verified_at_s: String = r.get(5)?;
    let seq_i: i64 = r.get(6)?;
    let retired_at: Option<String> = r.get(7)?;
    let retired_reason: Option<String> = r.get(8)?;
    let auth_s: Option<String> = r.get(9)?;
    Ok((|| {
        let copy_id: CopyId = copy_id_s
            .parse()
            .map_err(|_| Error::Invalid(format!("bad copy_id {copy_id_s}")))?;
        let content: ContentId = content_s
            .parse()
            .map_err(|_| Error::Invalid(format!("bad content id {content_s}")))?;
        let state = CopyState::from_db(&state_s)
            .ok_or_else(|| Error::Invalid(format!("bad copy state {state_s}")))?;
        let verified_at: Timestamp = verified_at_s
            .parse()
            .map_err(|e: jiff::Error| Error::Invalid(e.to_string()))?;
        let seq = u64::try_from(seq_i).map_err(|_| Error::Invalid("negative seq".into()))?;
        let authorization_id = auth_s
            .map(|s| {
                s.parse::<CopyId>()
                    .map_err(|_| Error::Invalid(format!("bad authorization_id {s}")))
            })
            .transpose()?;
        Ok(CopyRow {
            copy_id,
            content,
            location,
            state,
            generation,
            verified_at,
            seq,
            retired_at,
            retired_reason,
            authorization_id,
        })
    })())
}

#[allow(clippy::too_many_arguments)]
fn retire_active_copies(
    tx: &Transaction<'_>,
    cid_s: &str,
    location: &str,
    at: &str,
    seq: i64,
    reason: &str,
    auth: Option<&str>,
    explicit_copy_id: Option<CopyId>,
) -> Result<()> {
    // Retire every active incarnation for `(content, location)` up to `seq`.
    let updated = tx.execute(
        "UPDATE copies
         SET state = 'retired', seq = ?4, retired_at = ?3, retired_reason = ?5,
             authorization_id = COALESCE(?6, authorization_id)
         WHERE content = ?1 AND location = ?2 AND state != 'retired' AND seq <= ?4",
        params![cid_s, location, at, seq, reason, auth],
    )?;
    if let Some(cid) = explicit_copy_id {
        let id_s = cid.to_string();
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM copies WHERE copy_id = ?1)",
            [&id_s],
            |r| r.get::<_, i64>(0),
        )? != 0;
        if exists {
            tx.execute(
                "UPDATE copies
                 SET state = 'retired', seq = CASE WHEN seq < ?2 THEN ?2 ELSE seq END,
                     retired_at = COALESCE(retired_at, ?3),
                     retired_reason = COALESCE(retired_reason, ?4),
                     authorization_id = COALESCE(?5, authorization_id)
                 WHERE copy_id = ?1",
                params![&id_s, seq, at, reason, auth],
            )?;
        } else {
            tx.execute(
                "INSERT INTO copies(copy_id, content, location, state, verified_at, seq, retired_at, retired_reason, authorization_id)
                 VALUES (?1, ?2, ?3, 'retired', ?4, ?5, ?4, ?6, ?7)",
                params![&id_s, cid_s, location, at, seq, reason, auth],
            )?;
        }
    } else if updated == 0 {
        let has_retired: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM copies WHERE content = ?1 AND location = ?2 AND state = 'retired')",
                params![cid_s, location],
                |r| r.get::<_, i64>(0),
            )?
            != 0;
        if !has_retired {
            let seed = format!("retire:{seq}:{location}:{cid_s}");
            let derived = CopyId::deterministic(seed.as_bytes()).to_string();
            tx.execute(
                "INSERT INTO copies(copy_id, content, location, state, verified_at, seq, retired_at, retired_reason, authorization_id)
                 VALUES (?1, ?2, ?3, 'retired', ?4, ?5, ?4, ?6, ?7)",
                params![&derived, cid_s, location, at, seq, reason, auth],
            )?;
        }
    }
    Ok(())
}

/// One projected `annotation.accepted` or `annotation.rejected` journal row.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotationDecisionRow {
    pub seq: u64,
    pub proposal_id: String,
    pub semantic_key: String,
    pub kind: String,
    pub at: String,
    pub body: AnnotationDecisionBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AnnotationDecisionBody {
    Accepted(event::AnnotationAccepted),
    Rejected(event::AnnotationRejected),
}

fn domain_str(d: FailureDomain) -> &'static str {
    match d {
        FailureDomain::Home => "home",
        FailureDomain::Travel => "travel",
        FailureDomain::Offsite => "offsite",
        FailureDomain::Offline => "offline",
    }
}

fn domain_from(s: &str) -> Result<FailureDomain> {
    Ok(match s {
        "home" => FailureDomain::Home,
        "travel" => FailureDomain::Travel,
        "offsite" => FailureDomain::Offsite,
        "offline" => FailureDomain::Offline,
        o => return Err(Error::Invalid(format!("unknown failure domain {o}"))),
    })
}

fn ts(t: Timestamp) -> String {
    // Fixed width, sortable.
    t.strftime("%Y-%m-%dT%H:%M:%S%.9fZ").to_string()
}

/// Failure stage of [`Catalog::apply_with_commit`].
#[derive(Debug)]
pub enum ApplyWithCommitError<E> {
    /// Applying the event inside the SQLite transaction failed before `persist` was called.
    /// The SQLite transaction was rolled back and the journal was not modified.
    BeforePersist(Error),
    /// Persisting the event to the journal failed; the SQLite transaction was rolled back.
    Persist(E),
    /// The journal persisted the event, but committing the SQLite transaction failed.
    Commit {
        appended: Box<tapelib_journal::Appended>,
        source: Error,
    },
}

impl Catalog {
    /// A read-only connection beside the writer (WAL: it sees every committed entry and never
    /// blocks the writer). Queries only; `apply` fails.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(Self { db })
    }

    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.execute_batch(SCHEMA)?;
        let c = Self { db };
        c.check_projection()?;
        Ok(c)
    }

    /// Opens an ephemeral in-memory catalog (used to project a pinned journal generation without
    /// touching disk).
    pub fn open_in_memory() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        let c = Self { db };
        c.check_projection()?;
        Ok(c)
    }

    /// Empties a catalog projected by another [`PROJECTION`]; the caller replays the journal.
    fn check_projection(&self) -> Result<()> {
        let v: Option<String> = self
            .db
            .query_row("SELECT value FROM meta WHERE key='projection'", [], |r| {
                r.get(0)
            })
            .optional()?;
        let want = PROJECTION.to_string();
        if v.as_deref() == Some(want.as_str()) {
            return Ok(());
        }
        // One transaction: a crash midway leaves the old catalog, which the next open redoes.
        let tx = self.db.unchecked_transaction()?;
        if v.is_some() || self.last_seq()? > 0 {
            let tables: Vec<String> = tx
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")?
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            for t in tables {
                tx.execute_batch(&format!("DROP TABLE IF EXISTS \"{t}\";"))?;
            }
            tx.execute_batch(SCHEMA)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('projection', ?1)",
            [want],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn in_memory() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(SCHEMA)?;
        Ok(Self { db })
    }

    pub fn last_seq(&self) -> Result<u64> {
        let v: Option<String> = self
            .db
            .query_row("SELECT value FROM meta WHERE key='seq'", [], |r| r.get(0))
            .optional()?;
        Ok(v.and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    /// Applies one journal entry in one transaction.
    pub fn apply(&mut self, e: &Entry) -> Result<()> {
        let last = self.last_seq()?;
        if e.seq != last + 1 {
            return Err(Error::OutOfOrder {
                catalog: last,
                entry: e.seq,
            });
        }
        let tx = self.db.transaction()?;
        apply_in(&tx, e)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('seq', ?1)",
            [e.seq.to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('hash', ?1)",
            [&e.hash],
        )?;
        let max_v: u32 = tx
            .query_row("SELECT value FROM meta WHERE key='max_v'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('max_v', ?1)",
            [max_v.max(e.v).to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('pos', ?1)",
            [json(&e.pos)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Validates and applies `tentative` inside an open SQLite transaction, then calls `persist`
    /// to durably append to the journal, writes checkpoint metadata using the persisted hash and
    /// position, and commits SQLite.
    ///
    /// If `apply_in` fails, SQLite rolls back and `persist` is never called, so an invalid event
    /// can never poison the append-only journal.
    pub fn apply_with_commit<E, F>(
        &mut self,
        tentative: &Entry,
        persist: F,
    ) -> std::result::Result<tapelib_journal::Appended, ApplyWithCommitError<E>>
    where
        F: FnOnce() -> std::result::Result<tapelib_journal::Appended, E>,
    {
        let last = self
            .last_seq()
            .map_err(ApplyWithCommitError::BeforePersist)?;
        if tentative.seq != last + 1 {
            return Err(ApplyWithCommitError::BeforePersist(Error::OutOfOrder {
                catalog: last,
                entry: tentative.seq,
            }));
        }
        let tx = self
            .db
            .transaction()
            .map_err(|e| ApplyWithCommitError::BeforePersist(e.into()))?;
        apply_in(&tx, tentative).map_err(ApplyWithCommitError::BeforePersist)?;

        let appended = persist().map_err(ApplyWithCommitError::Persist)?;

        let finish = || -> Result<()> {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('seq', ?1)",
                [appended.seq.to_string()],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('hash', ?1)",
                [&appended.hash],
            )?;
            let max_v: u32 = tx
                .query_row("SELECT value FROM meta WHERE key='max_v'", [], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('max_v', ?1)",
                [max_v.max(tentative.v).to_string()],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('pos', ?1)",
                [json(&appended.pos)?],
            )?;
            tx.commit()?;
            Ok(())
        };
        if let Err(source) = finish() {
            return Err(ApplyWithCommitError::Commit {
                appended: Box::new(appended),
                source,
            });
        }
        Ok(appended)
    }

    /// The journal position the catalog has applied up to, to open the journal from.
    pub fn checkpoint(&self) -> Result<Option<tapelib_journal::Checkpoint>> {
        let get = |k: &str| -> Result<Option<String>> {
            Ok(self
                .db
                .query_row("SELECT value FROM meta WHERE key=?1", [k], |r| r.get(0))
                .optional()?)
        };
        let (Some(hash), Some(pos)) = (get("hash")?, get("pos")?) else {
            return Ok(None);
        };
        let Ok(pos) = serde_json::from_str(&pos) else {
            return Ok(None);
        };
        Ok(Some(tapelib_journal::Checkpoint {
            seq: self.last_seq()?,
            hash,
            pos,
            max_v: get("max_v")?.and_then(|v| v.parse().ok()).unwrap_or(0),
        }))
    }

    /// Records where the journal stands when the catalog is already at its last entry (an
    /// older catalog without a checkpoint, after a full verification).
    pub fn set_checkpoint(&mut self, cp: &tapelib_journal::Checkpoint) -> Result<()> {
        if self.last_seq()? != cp.seq {
            return Err(Error::Invalid(format!(
                "checkpoint at seq {} but the catalog is at {}",
                cp.seq,
                self.last_seq()?
            )));
        }
        let tx = self.db.transaction()?;
        for (k, v) in [
            ("hash", cp.hash.clone()),
            ("pos", json(&cp.pos)?),
            ("max_v", cp.max_v.to_string()),
        ] {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                params![k, v],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The applier for a journal walk (`Journal::open_from`, `replay_from`): applies entries
    /// after the catalog's last one, checks that the walk passes the catalog's own last entry
    /// (a catalog from another journal is refused), and keeps the first error for the caller
    /// instead of aborting the walk.
    pub fn applier(&mut self) -> Result<Applier<'_>> {
        let from = self.last_seq()?;
        let hash: Option<String> = self
            .db
            .query_row("SELECT value FROM meta WHERE key='hash'", [], |r| r.get(0))
            .optional()?;
        Ok(Applier {
            catalog: self,
            from,
            hash,
            applied: 0,
            err: None,
        })
    }

    /// Applies every journal entry after the catalog's last one (S3.5 when the catalog is new),
    /// reading the journal from the catalog's checkpoint when it still matches.
    pub fn catch_up(&mut self, journal_dir: &Path) -> Result<u64> {
        let cp = self.checkpoint()?;
        let mut ap = self.applier()?;
        let r = match tapelib_journal::replay_from(journal_dir, cp.as_ref(), |e| {
            ap.apply(e);
            Ok(())
        }) {
            Err(tapelib_journal::Error::Checkpoint(_)) => {
                tapelib_journal::replay(journal_dir, |e| {
                    ap.apply(e);
                    Ok(())
                })
            }
            r => r,
        };
        let last = r.map_err(|e| Error::Invalid(e.to_string()))?;
        ap.finish(last)
    }

    /// Canonical text form: every table, rows sorted, for comparing live and rebuilt catalogs.
    pub fn dump(&self) -> Result<String> {
        use std::fmt::Write as _;
        let mut out = String::new();
        for (table, order) in [
            ("meta", "key"),
            ("locations", "id"),
            ("ingests", "id"),
            ("occurrences", "ingest, path"),
            ("contents", "id"),
            ("verifications", "seq, content"),
            ("copies", "copy_id"),
            ("declared_losses", "content"),
            ("capabilities", "location"),
            ("overrides", "seq"),
            ("probes", "content"),
            ("clock_periods", "seq"),
            ("shoot_decisions", "seq"),
            ("derivatives", "content, recipe"),
            ("health", "content"),
            ("projects", "project"),
            ("renders", "project"),
            ("asset_tags", "content, tag"),
            ("sweeps", "seq"),
            ("annotation_decisions", "seq"),
        ] {
            let _ = writeln!(out, "## {table}");
            let mut st = self
                .db
                .prepare(&format!("SELECT * FROM {table} ORDER BY {order}"))?;
            let cols = st.column_count();
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                let mut cells = Vec::with_capacity(cols);
                for i in 0..cols {
                    let v: rusqlite::types::Value = r.get(i)?;
                    cells.push(match v {
                        rusqlite::types::Value::Null => "∅".to_owned(),
                        rusqlite::types::Value::Integer(i) => i.to_string(),
                        rusqlite::types::Value::Real(f) => f.to_string(),
                        rusqlite::types::Value::Text(t) => t,
                        rusqlite::types::Value::Blob(b) => {
                            b.iter().fold(String::new(), |mut s, x| {
                                let _ = write!(s, "{x:02x}");
                                s
                            })
                        }
                    });
                }
                let _ = writeln!(out, "{}", cells.join("\t"));
            }
        }
        Ok(out)
    }

    pub fn locations(&self) -> Result<Vec<Location>> {
        let mut st = self
            .db
            .prepare("SELECT id, device, domain, max_age_s FROM locations ORDER BY id")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        rows.map(|r| {
            let (id, device, domain, age) = r?;
            Ok(Location {
                id,
                device,
                domain: domain_from(&domain)?,
                max_age: SignedDuration::from_secs(age),
            })
        })
        .collect()
    }

    /// Verification facts for the given contents (all when `None`), for level computation.
    pub fn facts(&self, contents: Option<&[ContentId]>) -> Result<Facts> {
        let mut f = Facts::new(self.locations()?);
        let mut add = |content: String, location: String, at: String, ok: bool| -> Result<()> {
            f.record(&Verification {
                location,
                content: ContentId::from_str(&content)
                    .map_err(|e| Error::Invalid(e.to_string()))?,
                at: at
                    .parse()
                    .map_err(|e: jiff::Error| Error::Invalid(e.to_string()))?,
                ok,
            });
            Ok(())
        };
        let mut st = self.db.prepare_cached(
            "SELECT content, location, verified_at, state FROM copies WHERE content = ?1 AND state != 'retired'",
        )?;
        if let Some(cs) = contents {
            for c in cs {
                let rows = st.query_map([c.to_string()], |r| {
                    let state: String = r.get(3)?;
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, state == "verified"))
                })?;
                for row in rows {
                    let (content, location, at, ok) = row?;
                    add(content, location, at, ok)?;
                }
            }
        } else {
            let mut all = self.db.prepare(
                "SELECT content, location, verified_at, state FROM copies WHERE state != 'retired'",
            )?;
            let rows = all.query_map([], |r| {
                let state: String = r.get(3)?;
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, state == "verified"))
            })?;
            for row in rows {
                let (content, location, at, ok) = row?;
                add(content, location, at, ok)?;
            }
        }
        Ok(f)
    }

    /// Where the bytes of a sealed content live, if any ingest holds them.
    pub fn holder(&self, c: ContentId) -> Result<Option<Holder>> {
        self.db
            .query_row(
                "SELECT c.ingest, i.dir, c.path, c.xxh64 FROM contents c JOIN ingests i ON i.id = c.ingest WHERE c.id = ?1 AND i.state = 'sealed'",
                [c.to_string()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?, r.get::<_, Option<String>>(3)?)),
            )
            .optional()?
            .map(|(i, dir, path, x)| {
                Ok(Holder {
                    ingest: i.parse().map_err(|_| Error::Invalid(format!("bad ingest id {i}")))?,
                    dir,
                    path,
                    xxh64: x.and_then(|x| u64::from_str_radix(&x, 16).ok()),
                })
            })
            .transpose()
    }

    pub fn ingest(&self, id: IngestId) -> Result<Option<IngestRow>> {
        Ok(self
            .db
            .query_row(
                "SELECT id, source_kind, state, detected_at, updated_at, dir, reason, resumable, reduced_guarantee FROM ingests WHERE id = ?1",
                [id.to_string()],
                row_ingest,
            )
            .optional()?)
    }

    pub fn ingests(&self) -> Result<Vec<IngestRow>> {
        let mut st = self.db.prepare(
            "SELECT id, source_kind, state, detected_at, updated_at, dir, reason, resumable, reduced_guarantee FROM ingests ORDER BY id",
        )?;
        let rows = st.query_map([], row_ingest)?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// The manifest of an ingest as staged (paths, contents, where bytes are).
    pub fn manifest(&self, id: IngestId) -> Result<Manifest> {
        let mut st = self.db.prepare(
            "SELECT path, size, mtime_ns, content, xxh64, stored_in, error FROM occurrences WHERE ingest = ?1 ORDER BY path",
        )?;
        let rows = st.query_map([id.to_string()], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut files = Vec::new();
        for row in rows {
            let (path, size, mtime, content, xxh, stored, error) = row?;
            let bad = |what: &str| Error::Invalid(format!("bad {what} in occurrences"));
            files.push(ManifestFile {
                path,
                size: u64::try_from(size).map_err(|_| bad("size"))?,
                mtime_ns: mtime
                    .map(|m| m.parse())
                    .transpose()
                    .map_err(|_| bad("mtime"))?,
                content: content
                    .map(|c| c.parse())
                    .transpose()
                    .map_err(|_| bad("content"))?,
                xxh64: xxh
                    .map(|x| u64::from_str_radix(&x, 16))
                    .transpose()
                    .map_err(|_| bad("xxh64"))?,
                stored: stored
                    .map(|s| {
                        if s == id.to_string() {
                            Ok(Stored::Here)
                        } else {
                            s.parse().map(Stored::In)
                        }
                    })
                    .transpose()
                    .map_err(|_| bad("stored"))?,
                error,
            });
        }
        Ok(Manifest { files })
    }

    /// Every (ingest, path) that holds `content`: `whereis`.
    pub fn occurrences_of(&self, c: ContentId) -> Result<Vec<(String, Vec<u8>)>> {
        let mut st = self.db.prepare(
            "SELECT ingest, path FROM occurrences WHERE content = ?1 ORDER BY ingest, path",
        )?;
        let rows = st.query_map([c.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Detailed content record from the `contents` table.
    pub fn content_row(&self, c: ContentId) -> Result<Option<ContentRow>> {
        self.db
            .query_row(
                "SELECT size, xxh64, ingest, path FROM contents WHERE id = ?1",
                [c.to_string()],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                },
            )
            .optional()?
            .map(|(size, xxh64, ingest, path)| {
                Ok(ContentRow {
                    size: u64::try_from(size)
                        .map_err(|_| Error::Invalid("negative content size".into()))?,
                    xxh64,
                    ingest: ingest
                        .parse()
                        .map_err(|_| Error::Invalid(format!("bad ingest id {ingest}")))?,
                    path,
                })
            })
            .transpose()
    }

    /// Detailed occurrences of a content across every ingest.
    pub fn occurrences_detailed(&self, c: ContentId) -> Result<Vec<OccurrenceRow>> {
        let mut st = self.db.prepare(
            "SELECT ingest, path, size, mtime_ns, stored_in, error FROM occurrences WHERE content = ?1 ORDER BY ingest, path",
        )?;
        let rows = st.query_map([c.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (ingest, path, size, mtime_ns, stored_in, error) = row?;
            out.push(OccurrenceRow {
                ingest,
                path,
                size: u64::try_from(size)
                    .map_err(|_| Error::Invalid("negative occurrence size".into()))?,
                mtime_ns,
                stored_in,
                error,
            });
        }
        Ok(out)
    }

    /// Latest verification detail per location for a single content.
    pub fn verifications_for(&self, c: ContentId) -> Result<Vec<VerificationDetailRow>> {
        let mut st = self.db.prepare(
            "SELECT cp.location, cp.verified_at, cp.state,
                    COALESCE((SELECT v.method FROM verifications v
                     WHERE v.content = cp.content AND v.location = cp.location AND v.at = cp.verified_at
                     ORDER BY v.seq DESC LIMIT 1),
                     (SELECT '\"seal-check\"' FROM sweeps s WHERE s.location = cp.location AND s.at = cp.verified_at LIMIT 1)),
                    COALESCE((SELECT v.uncached FROM verifications v
                     WHERE v.content = cp.content AND v.location = cp.location AND v.at = cp.verified_at
                     ORDER BY v.seq DESC LIMIT 1),
                     (SELECT 1 FROM sweeps s WHERE s.location = cp.location AND s.at = cp.verified_at LIMIT 1))
             FROM copies cp
             WHERE cp.content = ?1 AND cp.state != 'retired'
             ORDER BY cp.location",
        )?;
        let rows = st.query_map([c.to_string()], |r| {
            let state: String = r.get(2)?;
            Ok(VerificationDetailRow {
                location: r.get(0)?,
                at: r.get(1)?,
                ok: state == "verified",
                method: r.get(3)?,
                uncached: r.get::<_, Option<i64>>(4)?.map(|v| v != 0),
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Journaled probe for a single content.
    pub fn probe_for(&self, c: ContentId) -> Result<Option<(String, serde_json::Value)>> {
        self.db
            .query_row(
                "SELECT tool, body FROM probes WHERE content = ?1",
                [c.to_string()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
            .map(|(tool, body)| {
                let v = serde_json::from_str(&body)
                    .map_err(|e| Error::Invalid(format!("bad probe json: {e}")))?;
                Ok((tool, v))
            })
            .transpose()
    }

    /// Every derivative recorded for a single content.
    pub fn derivatives_for(&self, c: ContentId) -> Result<Vec<event::Derived>> {
        let mut st = self
            .db
            .prepare("SELECT body FROM derivatives WHERE content = ?1 ORDER BY recipe")?;
        let rows = st.query_map([c.to_string()], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for b in rows {
            if let Ok(d) = serde_json::from_str::<event::Derived>(&b?) {
                out.push(d);
            }
        }
        Ok(out)
    }

    /// Single-row indexed lookup for one `(content, recipe)` derivative.
    pub fn derivative_for(&self, c: ContentId, recipe: &str) -> Result<Option<event::Derived>> {
        let body: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM derivatives WHERE content = ?1 AND recipe = ?2",
                params![c.to_string(), recipe],
                |r| r.get(0),
            )
            .optional()?;
        Ok(body.and_then(|b| serde_json::from_str(&b).ok()))
    }

    /// Decode health recorded for a single content.
    pub fn health_for(&self, c: ContentId) -> Result<Option<event::Health>> {
        let body: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM health WHERE content = ?1",
                [c.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(body.and_then(|b| serde_json::from_str(&b).ok()))
    }

    /// The owning agent name recorded on an ingest's `detected` event.
    pub fn ingest_agent(&self, id: IngestId) -> Result<Option<String>> {
        let raw: Option<String> = self
            .db
            .query_row(
                "SELECT agent FROM ingests WHERE id = ?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw.and_then(|s| {
            serde_json::from_str::<event::AgentClock>(&s)
                .map(|c| c.agent)
                .ok()
                .or(Some(s))
        }))
    }

    /// Direct project tags assigned to a single content (sorted).
    pub fn tags_for(&self, c: ContentId) -> Result<Vec<String>> {
        let mut st = self
            .db
            .prepare("SELECT tag FROM asset_tags WHERE content = ?1 ORDER BY tag")?;
        let rows = st.query_map([c.to_string()], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Every content's direct project tags: `ContentId` → sorted tags.
    pub fn tags_by_content(&self) -> Result<std::collections::BTreeMap<ContentId, Vec<String>>> {
        let mut st = self
            .db
            .prepare("SELECT content, tag FROM asset_tags ORDER BY content, tag")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out: std::collections::BTreeMap<ContentId, Vec<String>> =
            std::collections::BTreeMap::new();
        for row in rows {
            let (c, tag) = row?;
            if let Ok(cid) = c.parse() {
                out.entry(cid).or_default().push(tag);
            }
        }
        Ok(out)
    }

    /// Every sealed content with where it lives (fixity, export).
    /// Every sealed content's primary holder, ordered by content ID.
    pub fn sealed_contents(&self) -> Result<Vec<(ContentId, Holder)>> {
        let mut st = self.db.prepare(
            "SELECT c.id, c.ingest, i.dir, c.path, c.xxh64 FROM contents c JOIN ingests i ON i.id = c.ingest WHERE i.state = 'sealed' ORDER BY c.id",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (c, i, dir, path, x) = row?;
            out.push((
                c.parse()
                    .map_err(|_| Error::Invalid(format!("bad content id {c}")))?,
                Holder {
                    ingest: i
                        .parse()
                        .map_err(|_| Error::Invalid(format!("bad ingest id {i}")))?,
                    dir,
                    path,
                    xxh64: x.and_then(|x| u64::from_str_radix(&x, 16).ok()),
                },
            ));
        }
        Ok(out)
    }

    /// Every stored path of every active sealed content (`stored_in = ingest`, matching the
    /// content's current holder ingest — including identical hard-linked duplicates inside that
    /// ingest, while excluding superseded copies after a re-ingest), ordered by `(content, ingest, path)`.
    pub fn sealed_stored_paths(&self) -> Result<Vec<(ContentId, Holder)>> {
        let mut st = self.db.prepare(
            "SELECT o.content, o.ingest, i.dir, o.path, o.xxh64 \
             FROM occurrences o \
             JOIN contents c ON c.id = o.content AND c.ingest = o.ingest \
             JOIN ingests i ON i.id = o.ingest \
             WHERE i.state = 'sealed' AND o.stored_in = o.ingest \
             ORDER BY o.content, o.ingest, o.path",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (c, i, dir, path, x) = row?;
            out.push((
                c.parse()
                    .map_err(|_| Error::Invalid(format!("bad content id {c}")))?,
                Holder {
                    ingest: i
                        .parse()
                        .map_err(|_| Error::Invalid(format!("bad ingest id {i}")))?,
                    dir,
                    path,
                    xxh64: x.and_then(|x| u64::from_str_radix(&x, 16).ok()),
                },
            ));
        }
        Ok(out)
    }

    /// Every active sealed stored path for a single content `c` inside its holder ingest.
    pub fn stored_paths_of(&self, c: ContentId) -> Result<Vec<Holder>> {
        let mut st = self.db.prepare(
            "SELECT o.ingest, i.dir, o.path, o.xxh64 \
             FROM occurrences o \
             JOIN contents c ON c.id = o.content AND c.ingest = o.ingest \
             JOIN ingests i ON i.id = o.ingest \
             WHERE i.state = 'sealed' AND o.content = ?1 AND o.stored_in = o.ingest \
             ORDER BY o.ingest, o.path",
        )?;
        let rows = st.query_map([c.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (i, dir, path, x) = row?;
            out.push(Holder {
                ingest: i
                    .parse()
                    .map_err(|_| Error::Invalid(format!("bad ingest id {i}")))?,
                dir,
                path,
                xxh64: x.and_then(|x| u64::from_str_radix(&x, 16).ok()),
            });
        }
        Ok(out)
    }

    /// Every sealed stored path for `c` across ALL sealed ingests (including historical superseded
    /// ingests that still physically hold a stored copy on disk).
    pub fn all_sealed_stored_paths_of(&self, c: ContentId) -> Result<Vec<Holder>> {
        let mut st = self.db.prepare(
            "SELECT o.ingest, i.dir, o.path, o.xxh64 \
             FROM occurrences o \
             JOIN ingests i ON i.id = o.ingest \
             WHERE i.state = 'sealed' AND o.content = ?1 AND o.stored_in = o.ingest \
             ORDER BY o.ingest, o.path",
        )?;
        let rows = st.query_map([c.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (i, dir, path, x) = row?;
            out.push(Holder {
                ingest: i
                    .parse()
                    .map_err(|_| Error::Invalid(format!("bad ingest id {i}")))?,
                dir,
                path,
                xxh64: x.and_then(|x| u64::from_str_radix(&x, 16).ok()),
            });
        }
        Ok(out)
    }

    /// Every sealed stored path across ALL sealed ingests (including historical superseded
    /// ingests), ordered by `(content, ingest, path)`.
    pub fn all_sealed_stored_paths(&self) -> Result<Vec<(ContentId, Holder)>> {
        let mut st = self.db.prepare(
            "SELECT o.content, o.ingest, i.dir, o.path, o.xxh64 \
             FROM occurrences o \
             JOIN ingests i ON i.id = o.ingest \
             WHERE i.state = 'sealed' AND o.stored_in = o.ingest AND o.content IS NOT NULL \
             ORDER BY o.content, o.ingest, o.path",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (c, i, dir, path, x) = row?;
            out.push((
                c.parse()
                    .map_err(|_| Error::Invalid(format!("bad content id {c}")))?,
                Holder {
                    ingest: i
                        .parse()
                        .map_err(|_| Error::Invalid(format!("bad ingest id {i}")))?,
                    dir,
                    path,
                    xxh64: x.and_then(|x| u64::from_str_radix(&x, 16).ok()),
                },
            ));
        }
        Ok(out)
    }

    /// Latest verification time per content at a location (fixity scheduling).
    /// Excludes retired physical copies.
    pub fn last_verified(&self, location: &str) -> Result<Vec<(ContentId, Timestamp, bool)>> {
        let mut st = self.db.prepare(
            "SELECT content, verified_at, state FROM copies WHERE location = ?1 AND state != 'retired' ORDER BY verified_at, content",
        )?;
        let rows = st.query_map([location], |r| {
            let state: String = r.get(2)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                state == "verified",
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (c, at, ok) = row?;
            out.push((
                c.parse()
                    .map_err(|_| Error::Invalid(format!("bad content id {c}")))?,
                at.parse()
                    .map_err(|e: jiff::Error| Error::Invalid(e.to_string()))?,
                ok,
            ));
        }
        Ok(out)
    }

    /// Physical copy incarnation record for a specific `CopyId`.
    pub fn copy_by_id(&self, copy_id: CopyId) -> Result<Option<CopyRow>> {
        self.db
            .query_row(
                "SELECT copy_id, content, location, state, generation, verified_at, seq, retired_at, retired_reason, authorization_id
                 FROM copies WHERE copy_id = ?1",
                [copy_id.to_string()],
                row_to_copy,
            )
            .optional()?
            .transpose()
    }

    /// Active (non-retired) physical copy incarnations for one content across all locations.
    pub fn active_copies_of(&self, content: ContentId) -> Result<Vec<CopyRow>> {
        let mut st = self.db.prepare(
            "SELECT copy_id, content, location, state, generation, verified_at, seq, retired_at, retired_reason, authorization_id
             FROM copies WHERE content = ?1 AND state != 'retired' ORDER BY location, copy_id",
        )?;
        let rows = st.query_map([content.to_string()], row_to_copy)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r??);
        }
        Ok(out)
    }

    /// All content IDs explicitly declared permanently lost (`content.lost`).
    pub fn declared_losses(&self) -> Result<std::collections::BTreeSet<ContentId>> {
        let mut st = self
            .db
            .prepare("SELECT content FROM declared_losses ORDER BY content")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = std::collections::BTreeSet::new();
        for row in rows {
            let s = row?;
            let c: ContentId = s
                .parse()
                .map_err(|_| Error::Invalid(format!("bad content id {s}")))?;
            out.insert(c);
        }
        Ok(out)
    }

    /// All copy incarnations (active and retired) for `location`.
    pub fn copies_at_location(&self, location: &str) -> Result<Vec<CopyRow>> {
        let mut st = self.db.prepare(
            "SELECT copy_id, content, location, state, generation, verified_at, seq, retired_at, retired_reason, authorization_id
             FROM copies WHERE location = ?1 ORDER BY content, seq",
        )?;
        let rows = st.query_map([location], row_to_copy)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r??);
        }
        Ok(out)
    }

    /// Every journaled probe: content → (tool, probe JSON).
    pub fn probes(
        &self,
    ) -> Result<std::collections::BTreeMap<ContentId, (String, serde_json::Value)>> {
        let mut st = self.db.prepare("SELECT content, tool, body FROM probes")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = std::collections::BTreeMap::new();
        for row in rows {
            let (c, tool, body) = row?;
            if let (Ok(c), Ok(v)) = (c.parse(), serde_json::from_str(&body)) {
                out.insert(c, (tool, v));
            }
        }
        Ok(out)
    }

    /// Every derivative, keyed by (original, recipe).
    pub fn derivatives(
        &self,
    ) -> Result<std::collections::BTreeMap<(ContentId, String), event::Derived>> {
        let mut st = self.db.prepare("SELECT body FROM derivatives")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = std::collections::BTreeMap::new();
        for b in rows {
            if let Ok(d) = serde_json::from_str::<event::Derived>(&b?) {
                out.insert((d.content, d.recipe.clone()), d);
            }
        }
        Ok(out)
    }

    /// Latest decode health per original.
    pub fn health(&self) -> Result<std::collections::BTreeMap<ContentId, event::Health>> {
        let mut st = self.db.prepare("SELECT body FROM health")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = std::collections::BTreeMap::new();
        for b in rows {
            if let Ok(h) = serde_json::from_str::<event::Health>(&b?) {
                out.insert(h.content, h);
            }
        }
        Ok(out)
    }

    /// Projects sent, by project ID.
    pub fn projects(&self) -> Result<std::collections::BTreeMap<ContentId, event::ProjectSent>> {
        self.bodies("SELECT body FROM projects", |p: &event::ProjectSent| {
            p.project
        })
    }

    /// Renders, by project ID.
    pub fn renders(&self) -> Result<std::collections::BTreeMap<ContentId, event::RenderCreated>> {
        self.bodies("SELECT body FROM renders", |r: &event::RenderCreated| {
            r.project
        })
    }

    fn bodies<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
        key: impl Fn(&T) -> ContentId,
    ) -> Result<std::collections::BTreeMap<ContentId, T>> {
        let mut st = self.db.prepare(sql)?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = std::collections::BTreeMap::new();
        for b in rows {
            if let Ok(v) = serde_json::from_str::<T>(&b?) {
                out.insert(key(&v), v);
            }
        }
        Ok(out)
    }

    /// Shoot decisions in journal order.
    pub fn shoot_decisions(&self) -> Result<Vec<event::ShootDecision>> {
        let mut st = self
            .db
            .prepare("SELECT body FROM shoot_decisions ORDER BY seq")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for b in rows {
            if let Ok(d) = serde_json::from_str(&b?) {
                out.push(d);
            }
        }
        Ok(out)
    }

    /// Clock periods in journal order (a later period for the same range wins).
    pub fn clock_periods(&self) -> Result<Vec<event::ClockPeriod>> {
        let mut st = self
            .db
            .prepare("SELECT body FROM clock_periods ORDER BY seq")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for b in rows {
            if let Ok(p) = serde_json::from_str(&b?) {
                out.push(p);
            }
        }
        Ok(out)
    }

    /// Durable annotation decisions (`annotation.accepted` / `annotation.rejected`) in journal order.
    pub fn annotation_decisions(&self) -> Result<Vec<AnnotationDecisionRow>> {
        let mut st = self.db.prepare(
            "SELECT seq, decision, proposal_id, semantic_key, kind, at, body
             FROM annotation_decisions ORDER BY seq",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, decision, proposal_id, semantic_key, kind_, at, body) = row?;
            let parsed = match decision.as_str() {
                "accepted" => AnnotationDecisionBody::Accepted(
                    serde_json::from_str(&body)
                        .map_err(|e| Error::Invalid(format!("annotation.accepted {seq}: {e}")))?,
                ),
                "rejected" => AnnotationDecisionBody::Rejected(
                    serde_json::from_str(&body)
                        .map_err(|e| Error::Invalid(format!("annotation.rejected {seq}: {e}")))?,
                ),
                other => {
                    return Err(Error::Invalid(format!(
                        "unknown annotation decision {other}"
                    )));
                }
            };
            out.push(AnnotationDecisionRow {
                seq: u64::try_from(seq).unwrap_or(0),
                proposal_id,
                semantic_key,
                kind: kind_,
                at,
                body: parsed,
            });
        }
        Ok(out)
    }

    /// The carrier facts recorded when an ingest was detected.
    pub fn carrier(&self, id: IngestId) -> Result<Option<tapelib_core::ingest::CarrierFacts>> {
        let s: Option<String> = self
            .db
            .query_row(
                "SELECT carrier FROM ingests WHERE id = ?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(s.and_then(|s| serde_json::from_str(&s).ok()))
    }

    /// Read-only SQL access for reports and the API's list views.
    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.db
    }
}

fn row_ingest(r: &rusqlite::Row<'_>) -> rusqlite::Result<IngestRow> {
    Ok(IngestRow {
        id: r.get(0)?,
        source_kind: r.get(1)?,
        state: r.get(2)?,
        detected_at: r.get(3)?,
        updated_at: r.get(4)?,
        dir: r.get(5)?,
        reason: r.get(6)?,
        resumable: r.get::<_, Option<i64>>(7)?.map(|v| v != 0),
        reduced_guarantee: r.get(8)?,
    })
}

fn payload<T: serde::de::DeserializeOwned>(e: &Entry) -> Result<T> {
    serde_json::from_str(e.payload.get()).map_err(|source| Error::Payload {
        seq: e.seq,
        kind: e.kind.clone(),
        source,
    })
}

fn set_state(tx: &Transaction<'_>, id: IngestId, state: &str, at: Timestamp) -> Result<()> {
    let n = tx.execute(
        "UPDATE ingests SET state = ?2, updated_at = ?3 WHERE id = ?1",
        params![id.to_string(), state, ts(at)],
    )?;
    if n == 0 {
        return Err(Error::Invalid(format!("event for unknown ingest {id}")));
    }
    Ok(())
}

fn parse_gen_seq(id: &str) -> Option<u64> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

fn json<T: serde::Serialize>(v: &T) -> Result<String> {
    serde_json::to_string(v).map_err(|e| Error::Invalid(e.to_string()))
}

#[allow(clippy::too_many_lines)]
fn apply_in(tx: &Transaction<'_>, e: &Entry) -> Result<()> {
    match e.kind.as_str() {
        kind::LOCATION => {
            let p: event::LocationDeclared = payload(e)?;
            tx.execute(
                "INSERT OR REPLACE INTO locations(id, device, domain, max_age_s, store) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![p.location.id, p.location.device, domain_str(p.location.domain), p.location.max_age.as_secs(), p.store],
            )?;
        }
        kind::DETECTED => {
            let p: event::Detected = payload(e)?;
            tx.execute(
                "INSERT INTO ingests(id, source_kind, carrier, agent, state, detected_at, updated_at) VALUES (?1, ?2, ?3, ?4, 'detected', ?5, ?5)",
                params![p.ingest.to_string(), p.source_kind, json(&p.carrier)?, json(&p.agent)?, ts(e.ts)],
            )?;
        }
        kind::SCANNED => {
            let p: event::Scanned = payload(e)?;
            set_state(tx, p.ingest, "scanned", e.ts)?;
            tx.execute(
                "UPDATE ingests SET walk = ?2 WHERE id = ?1",
                params![p.ingest.to_string(), json(&p.walk)?],
            )?;
        }
        kind::STAGED => {
            let p: event::Staged = payload(e)?;
            set_state(tx, p.ingest, "staged", e.ts)?;
            let id = p.ingest.to_string();
            tx.execute("DELETE FROM occurrences WHERE ingest = ?1", [&id])?;
            let mut ins = tx.prepare_cached(
                "INSERT INTO occurrences(ingest, path, size, mtime_ns, content, xxh64, stored_in, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for f in &p.manifest.files {
                ins.execute(params![
                    id,
                    f.path,
                    i64::try_from(f.size).map_err(|_| Error::Invalid("size".into()))?,
                    f.mtime_ns.map(|m| m.to_string()),
                    f.content.map(|c| c.to_string()),
                    f.xxh64.map(|x| format!("{x:016x}")),
                    f.stored.map(|s| match s {
                        Stored::Here => id.clone(),
                        Stored::In(o) => o.to_string(),
                    }),
                    f.error,
                ])?;
            }
        }
        kind::VERIFIED => {
            let p: event::Verified = payload(e)?;
            set_state(tx, p.ingest, "verified", e.ts)?;
            tx.execute(
                "UPDATE ingests SET reduced_guarantee = ?2 WHERE id = ?1",
                params![p.ingest.to_string(), p.reduced_guarantee],
            )?;
        }
        kind::SEAL => {
            let p: event::Seal = payload(e)?;
            set_state(tx, p.ingest, "sealed", e.ts)?;
            let id = p.ingest.to_string();
            tx.execute(
                "UPDATE ingests SET dir = ?2, manifest_blake3 = ?3, mhl_blake3 = ?4, snapshot = ?5, reason = NULL, resumable = NULL WHERE id = ?1",
                params![id, p.dir, p.manifest_blake3, p.mhl_blake3, p.snapshot],
            )?;
            // The contents whose bytes this ingest holds. The latest seal wins: an ingest
            // stores a content already held only when that copy is no longer good (failed
            // fixity, expired), so the new copy is the one to read, check and restore from.
            tx.execute(
                "INSERT INTO contents(id, size, xxh64, ingest, path)
                 SELECT content, size, xxh64, ingest, MIN(path) FROM occurrences
                 WHERE ingest = ?1 AND stored_in = ?1 AND content IS NOT NULL GROUP BY content
                 ON CONFLICT(id) DO UPDATE SET size = excluded.size, xxh64 = excluded.xxh64,
                   ingest = excluded.ingest, path = excluded.path",
                [&id],
            )?;
        }
        kind::FAILED => {
            let p: event::Failed = payload(e)?;
            set_state(tx, p.ingest, "failed", e.ts)?;
            tx.execute(
                "UPDATE ingests SET reason = ?2, resumable = ?3 WHERE id = ?1",
                params![p.ingest.to_string(), p.reason, i64::from(p.resumable)],
            )?;
        }
        kind::VERIFICATION => {
            let p: event::Verification = payload(e)?;
            let at = ts(e.ts);
            let method = json(&p.method)?;
            let seq = i64::try_from(e.seq).map_err(|_| Error::Invalid("seq".into()))?;
            let mut hist = tx.prepare_cached(
                "INSERT OR REPLACE INTO verifications(seq, location, content, at, ok, method, uncached, copy_id, generation)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            let is_legacy_reclaim = (p.tool.ends_with(" reclaim")
                || p.tool.ends_with(" reclaim-gone"))
                && p.ok.is_empty();
            let copy_id_str = p.copy_id.map(|id| id.to_string());
            for (c, ok) in
                p.ok.iter()
                    .map(|c| (c, 1))
                    .chain(p.failed.iter().map(|c| (c, 0)))
            {
                let cid_s = c.to_string();
                hist.execute(params![
                    seq,
                    p.location,
                    &cid_s,
                    &at,
                    ok,
                    &method,
                    i64::from(p.uncached),
                    &copy_id_str,
                    &p.generation,
                ])?;
                if is_legacy_reclaim && ok == 0 {
                    retire_active_copies(
                        tx,
                        &cid_s,
                        &p.location,
                        &at,
                        seq,
                        "reclaim",
                        None,
                        p.copy_id,
                    )?;
                    continue;
                }
                let next_state = if ok == 1 {
                    CopyState::Verified.as_str()
                } else {
                    CopyState::Damaged.as_str()
                };
                if let Some(in_seq) = p.generation.as_deref().and_then(parse_gen_seq) {
                    let mut st_gen = tx.prepare(
                        "SELECT generation FROM copies WHERE content = ?1 AND location = ?2 AND generation IS NOT NULL",
                    )?;
                    let gens: Vec<String> = st_gen
                        .query_map(params![&cid_s, &p.location], |r| r.get(0))?
                        .collect::<std::result::Result<_, _>>()?;
                    if gens
                        .iter()
                        .filter_map(|g| parse_gen_seq(g))
                        .any(|prev| prev > in_seq)
                    {
                        // Stale report from an earlier generation cannot override a newer one.
                        continue;
                    }
                }
                if let Some(explicit_id) = p.copy_id {
                    let eid = explicit_id.to_string();
                    let existing: Option<(String, i64)> = tx
                        .query_row(
                            "SELECT state, seq FROM copies WHERE copy_id = ?1",
                            [&eid],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?;
                    match existing {
                        Some((st, prev_seq)) if st == "retired" => {
                            // I5: a retired physical copy incarnation is terminal and can never
                            // be reactivated by a delayed report.
                            let _ = prev_seq;
                        }
                        Some((_, prev_seq)) => {
                            if seq > prev_seq || (seq == prev_seq && ok == 0) {
                                tx.execute(
                                    "UPDATE copies SET state = ?2, verified_at = ?3, seq = ?4,
                                            generation = COALESCE(?5, generation)
                                     WHERE copy_id = ?1",
                                    params![&eid, next_state, &at, seq, &p.generation],
                                )?;
                            }
                        }
                        None => {
                            let has_retired: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM copies WHERE content = ?1 AND location = ?2 AND state = 'retired')",
                                    params![&cid_s, &p.location],
                                    |r| r.get::<_, i64>(0),
                                )?
                                != 0;
                            let has_active: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM copies WHERE content = ?1 AND location = ?2 AND state != 'retired')",
                                    params![&cid_s, &p.location],
                                    |r| r.get::<_, i64>(0),
                                )?
                                != 0;
                            if ok == 1
                                && p.method == event::Method::Copy
                                && has_retired
                                && !has_active
                            {
                                // Delayed copy report cannot resurrect a retired location without
                                // fresh cryptographic verification (`Full`/`Drill`/`ReadBack`).
                                continue;
                            }
                            // Supersede any earlier active incarnation at `(content, location)`.
                            tx.execute(
                                "UPDATE copies SET state = 'retired', retired_at = ?3, retired_reason = 'superseded'
                                 WHERE content = ?1 AND location = ?2 AND state != 'retired' AND seq <= ?4",
                                params![&cid_s, &p.location, &at, seq],
                            )?;
                            tx.execute(
                                "INSERT INTO copies(copy_id, content, location, state, generation, verified_at, seq)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                                params![&eid, &cid_s, &p.location, next_state, &p.generation, &at, seq],
                            )?;
                        }
                    }
                } else {
                    let active: Option<(String, i64)> = tx
                        .query_row(
                            "SELECT copy_id, seq FROM copies WHERE content = ?1 AND location = ?2 AND state != 'retired' ORDER BY seq DESC LIMIT 1",
                            params![&cid_s, &p.location],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?;
                    if let Some((active_id, prev_seq)) = active {
                        if seq > prev_seq || (seq == prev_seq && ok == 0) {
                            tx.execute(
                                "UPDATE copies SET state = ?2, verified_at = ?3, seq = ?4,
                                        generation = COALESCE(?5, generation)
                                 WHERE copy_id = ?1",
                                params![&active_id, next_state, &at, seq, &p.generation],
                            )?;
                        }
                    } else {
                        let has_retired: bool = tx
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM copies WHERE content = ?1 AND location = ?2 AND state = 'retired')",
                                params![&cid_s, &p.location],
                                |r| r.get::<_, i64>(0),
                            )?
                            != 0;
                        if ok == 1 && has_retired {
                            // I5: anonymous positive reports (without a fresh explicit copy_id)
                            // can never reactivate a retired location.
                            continue;
                        }
                        let seed = format!("copy:{seq}:{}:{cid_s}", p.location);
                        let derived_id = CopyId::deterministic(seed.as_bytes()).to_string();
                        tx.execute(
                            "INSERT OR REPLACE INTO copies(copy_id, content, location, state, generation, verified_at, seq)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                            params![&derived_id, &cid_s, &p.location, next_state, &p.generation, &at, seq],
                        )?;
                    }
                }
            }
        }
        kind::COPY_RETIRED => {
            let p: event::CopyRetired = payload(e)?;
            let at = ts(e.ts);
            let seq = i64::try_from(e.seq).map_err(|_| Error::Invalid("seq".into()))?;
            let auth = p.authorization_id.to_string();
            for rc in &p.copies {
                let cid_s = rc.content.to_string();
                retire_active_copies(
                    tx,
                    &cid_s,
                    &p.location,
                    &at,
                    seq,
                    &p.reason,
                    Some(&auth),
                    Some(rc.copy_id),
                )?;
            }
        }
        kind::CONTENT_LOST => {
            let p: event::ContentLost = payload(e)?;
            let at = ts(e.ts);
            let seq = i64::try_from(e.seq).map_err(|_| Error::Invalid("seq".into()))?;
            let cid_s = p.content.to_string();
            tx.execute(
                "INSERT OR REPLACE INTO declared_losses(content, location, reason, actor, at, seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![&cid_s, &p.location, &p.reason, &p.actor, &at, seq],
            )?;
            retire_active_copies(
                tx,
                &cid_s,
                &p.location,
                &at,
                seq,
                "declared-loss",
                None,
                None,
            )?;
        }
        kind::CAPABILITIES => {
            let p: event::Capabilities = payload(e)?;
            tx.execute(
                "INSERT OR REPLACE INTO capabilities(location, body, at) VALUES (?1, ?2, ?3)",
                params![p.location, json(&p)?, ts(e.ts)],
            )?;
        }
        kind::OVERRIDE => {
            let p: event::FormatOverride = payload(e)?;
            tx.execute(
                "INSERT INTO overrides(seq, ingest, by, level, at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    i64::try_from(e.seq).unwrap_or(i64::MAX),
                    p.ingest.to_string(),
                    p.by,
                    json(&p.level_at_override)?,
                    ts(e.ts)
                ],
            )?;
        }
        kind::RECLAIMED => {
            let p: event::Reclaimed = payload(e)?;
            set_state(tx, p.ingest, "reclaimed", e.ts)?;
            tx.execute(
                "DELETE FROM contents WHERE ingest = ?1",
                [p.ingest.to_string()],
            )?;
        }
        kind::PROBED => {
            let p: event::Probed = payload(e)?;
            tx.execute(
                "INSERT OR REPLACE INTO probes(content, tool, body) VALUES (?1, ?2, ?3)",
                params![p.content.to_string(), p.tool, json(&p.probe)?],
            )?;
        }
        kind::DERIVED => {
            let p: event::Derived = payload(e)?;
            tx.execute(
                "INSERT OR REPLACE INTO derivatives(content, recipe, version, derived, path, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![p.content.to_string(), p.recipe, p.recipes_version, p.derived.to_string(), p.path, json(&p)?],
            )?;
        }
        kind::HEALTH => {
            let p: event::Health = payload(e)?;
            tx.execute(
                "INSERT OR REPLACE INTO health(content, ok, tool, body) VALUES (?1, ?2, ?3, ?4)",
                params![p.content.to_string(), p.ok, p.tool, json(&p)?],
            )?;
        }
        kind::PROJECT => {
            let p: event::ProjectSent = payload(e)?;
            tx.execute(
                "INSERT OR REPLACE INTO projects(project, body) VALUES (?1, ?2)",
                params![p.project.to_string(), json(&p)?],
            )?;
        }
        kind::RENDER => {
            let p: event::RenderCreated = payload(e)?;
            tx.execute(
                "INSERT OR REPLACE INTO renders(project, body) VALUES (?1, ?2)",
                params![p.project.to_string(), json(&p)?],
            )?;
        }
        kind::SHOOT => {
            let d: event::ShootDecision = payload(e)?;
            tx.execute(
                "INSERT INTO shoot_decisions(seq, body) VALUES (?1, ?2)",
                params![i64::try_from(e.seq).unwrap_or(i64::MAX), json(&d)?],
            )?;
        }
        kind::CLOCK => {
            let p: event::ClockPeriod = payload(e)?;
            tx.execute(
                "INSERT INTO clock_periods(seq, device, body) VALUES (?1, ?2, ?3)",
                params![
                    i64::try_from(e.seq).unwrap_or(i64::MAX),
                    p.device,
                    json(&p)?
                ],
            )?;
        }
        kind::TAGS => {
            let p: event::TagChange = payload(e)?;
            let mut ins = tx
                .prepare_cached("INSERT OR IGNORE INTO asset_tags(content, tag) VALUES (?1, ?2)")?;
            let mut del =
                tx.prepare_cached("DELETE FROM asset_tags WHERE content = ?1 AND tag = ?2")?;
            for c in &p.contents {
                let cid = c.to_string();
                for t in &p.add {
                    let t = t.trim();
                    if !t.is_empty() {
                        ins.execute(params![&cid, t])?;
                    }
                }
                for t in &p.remove {
                    let t = t.trim();
                    if !t.is_empty() {
                        del.execute(params![&cid, t])?;
                    }
                }
            }
        }
        kind::SWEEP => {
            let p: event::Sweep = payload(e)?;
            let excluded: std::collections::BTreeSet<String> =
                p.excluded.iter().map(ToString::to_string).collect();
            let covered: Vec<ContentId> = {
                let mut st = tx.prepare_cached(
                    "SELECT c.id FROM contents c JOIN ingests i ON i.id = c.ingest
                     WHERE i.state = 'sealed' ORDER BY c.id",
                )?;
                let ids = st.query_map([], |r| r.get::<_, String>(0))?;
                let mut out = Vec::new();
                for id in ids {
                    let id = id?;
                    if !excluded.contains(&id) {
                        out.push(
                            id.parse()
                                .map_err(|_| Error::Invalid(format!("bad content id {id}")))?,
                        );
                    }
                }
                out
            };
            // The writer and the projection must agree on the renewed set (Inv. 13).
            let digest = event::sweep_digest(&covered);
            if covered.len() as u64 != p.covered || digest != p.digest {
                return Err(Error::Invalid(format!(
                    "fixity.sweep at seq {}: entry covers {} contents ({}), the catalog holds {} ({digest})",
                    e.seq,
                    p.covered,
                    p.digest,
                    covered.len()
                )));
            }
            let at = ts(e.ts);
            tx.execute(
                "INSERT INTO sweeps(seq, location, at, covered, digest, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    i64::try_from(e.seq).map_err(|_| Error::Invalid("seq".into()))?,
                    p.location,
                    at,
                    i64::try_from(p.covered).map_err(|_| Error::Invalid("covered".into()))?,
                    p.digest,
                    json(&p)?
                ],
            )?;
            // Never let a stat-only sweep clear an existing fixity failure (`damaged`) or
            // reactivate a `retired` copy: only renew currently `verified` active copies!
            let sweep_seq = i64::try_from(e.seq).map_err(|_| Error::Invalid("seq".into()))?;
            let mut renew = tx.prepare_cached(
                "UPDATE copies SET verified_at = ?3, seq = ?4
                 WHERE content = ?1 AND location = ?2 AND state = 'verified' AND seq < ?4",
            )?;
            for c in &covered {
                let cid_s = c.to_string();
                let updated = renew.execute(params![&cid_s, &p.location, &at, sweep_seq])?;
                if updated == 0 {
                    let exists: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM copies WHERE content = ?1 AND location = ?2)",
                        params![&cid_s, &p.location],
                        |r| r.get::<_, i64>(0),
                    )? != 0;
                    if !exists {
                        let seed = format!("sweep:{sweep_seq}:{}:{cid_s}", p.location);
                        let derived_id = CopyId::deterministic(seed.as_bytes()).to_string();
                        tx.execute(
                            "INSERT INTO copies(copy_id, content, location, state, verified_at, seq)
                             VALUES (?1, ?2, ?3, 'verified', ?4, ?5)",
                            params![&derived_id, &cid_s, &p.location, &at, sweep_seq],
                        )?;
                    }
                }
            }
        }
        kind::ANNOTATION_ACCEPTED => {
            let p: event::AnnotationAccepted = payload(e)?;
            tx.execute(
                "INSERT INTO annotation_decisions(seq, decision, proposal_id, semantic_key, kind, at, body)
                 VALUES (?1, 'accepted', ?2, ?3, ?4, ?5, ?6)",
                params![
                    i64::try_from(e.seq).map_err(|_| Error::Invalid("seq".into()))?,
                    p.proposal_id,
                    p.semantic_key,
                    p.kind,
                    ts(e.ts),
                    json(&p)?,
                ],
            )?;
        }
        kind::ANNOTATION_REJECTED => {
            let p: event::AnnotationRejected = payload(e)?;
            tx.execute(
                "INSERT INTO annotation_decisions(seq, decision, proposal_id, semantic_key, kind, at, body)
                 VALUES (?1, 'rejected', ?2, ?3, ?4, ?5, ?6)",
                params![
                    i64::try_from(e.seq).map_err(|_| Error::Invalid("seq".into()))?,
                    p.proposal_id,
                    p.semantic_key,
                    p.kind,
                    ts(e.ts),
                    json(&p)?,
                ],
            )?;
        }
        other => return Err(Error::UnknownKind(other.to_owned())),
    }
    Ok(())
}

/// Applies journal entries to a catalog during a walk (see [`Catalog::applier`]).
#[derive(Debug)]
pub struct Applier<'a> {
    catalog: &'a mut Catalog,
    from: u64,
    hash: Option<String>,
    applied: u64,
    err: Option<Error>,
}

impl Applier<'_> {
    /// Feeds one verified entry (in order).
    pub fn apply(&mut self, e: &Entry) {
        if self.err.is_some() {
            return;
        }
        if e.seq == self.from
            && let Some(h) = &self.hash
            && *h != e.hash
        {
            self.err = Some(Error::Invalid(format!(
                "the catalog's entry {} has hash {h}, the journal's {}: the catalog belongs to another journal; rebuild it",
                e.seq, e.hash
            )));
            return;
        }
        if e.seq > self.from {
            match self.catalog.apply(e) {
                Ok(()) => self.applied += 1,
                Err(x) => self.err = Some(x),
            }
        }
    }

    /// The outcome once the walk ended at journal seq `last`: entries applied, or the first
    /// error.
    pub fn finish(self, last: u64) -> Result<u64> {
        if let Some(e) = self.err {
            return Err(e);
        }
        if self.from > last {
            return Err(Error::Invalid(format!(
                "catalog at seq {} is ahead of the journal at {last}",
                self.from
            )));
        }
        Ok(self.applied)
    }
}
