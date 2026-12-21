//! Local verified ingest engine using `tapelib-io` (`O_DIRECT` uncached re-reads) and
//! `tapelib-ingest`, supporting both arbitrary local file/folder selections and read-only
//! mounted SD cards, with optional simultaneous local proxy generation.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tapelib_core::event::AgentClock;
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::CarrierFacts;
use tapelib_core::protection::Level;
use tapelib_core::wire::Sealed;
use tapelib_ingest::Target as _;
use tapelib_io::{UncachedRead, hash_uncached};
use tapelib_ports::{Source, Walk, WalkFile};

use crate::proxy::{self, GeneratedProxy};
use crate::session::Session;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IngestPhase {
    Scanning,
    Hashing,
    Offering,
    Uploading,
    Verifying,
    Sealing,
    MakingProxies,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestProgress {
    pub phase: IngestPhase,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub current_file: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalProxyPlan {
    pub out_dir: PathBuf,
    pub recipe: String,
    pub upload_to_server: bool,
    /// Optional subset of local paths/folders to generate proxies for. `None` generates proxies
    /// for every ingested video file; `Some(list)` generates proxies ONLY for files matching or
    /// inside `list`.
    #[serde(default)]
    pub only_paths: Option<Vec<PathBuf>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestReport {
    pub ingest_id: IngestId,
    pub level: Level,
    pub dir: String,
    pub total_files: usize,
    pub uploaded_files: usize,
    pub deduplicated_files: usize,
    pub reduced_guarantee: Option<String>,
    pub proxies: Vec<GeneratedProxy>,
    pub proxy_warnings: Vec<String>,
}

/// A [`Source`] built from an arbitrary set of local files and/or folders chosen by the user.
/// Preserves relative paths inside folders and performs genuine `O_DIRECT` uncached re-reads.
#[derive(Debug, Clone)]
pub struct LocalSelectionSource {
    label: Option<String>,
    entries: Vec<(Vec<u8>, PathBuf)>,
    read_only: bool,
}

impl LocalSelectionSource {
    pub fn from_paths(
        paths: &[PathBuf],
        label: Option<String>,
        read_only: bool,
    ) -> io::Result<Self> {
        let mut entries = Vec::new();
        for p in paths {
            if p.is_dir() {
                let prefix = p
                    .file_name()
                    .map(|n| n.as_bytes().to_vec())
                    .unwrap_or_default();
                collect_dir(p, &prefix, &mut entries)?;
            } else if p.is_file() {
                let rel = p.file_name().map_or_else(
                    || p.as_os_str().as_bytes().to_vec(),
                    |n| n.as_bytes().to_vec(),
                );
                entries.push((rel, p.clone()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Self {
            label,
            entries,
            read_only,
        })
    }

    /// Resolves a relative manifest path back to its real local filesystem path (for local proxy generation).
    #[must_use]
    pub fn resolve(&self, rel: &[u8]) -> Option<&Path> {
        self.entries
            .iter()
            .find(|(r, _)| r.as_slice() == rel)
            .map(|(_, p)| p.as_path())
    }
}

fn collect_dir(dir: &Path, prefix: &[u8], out: &mut Vec<(Vec<u8>, PathBuf)>) -> io::Result<()> {
    for ent in std::fs::read_dir(dir)? {
        let ent = ent?;
        let path = ent.path();
        let meta = ent.metadata()?;
        let mut rel = prefix.to_vec();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(ent.file_name().as_bytes());
        if meta.is_dir() {
            collect_dir(&path, &rel, out)?;
        } else if meta.is_file() {
            out.push((rel, path));
        }
    }
    Ok(())
}

impl Source for LocalSelectionSource {
    fn kind(&self) -> &str {
        "desktop"
    }

    fn facts(&self) -> CarrierFacts {
        CarrierFacts {
            source_kind: "desktop".into(),
            filesystem: Some("local".into()),
            label: self.label.clone(),
            volume_serial: None,
            sd_cid: None,
        }
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn present(&self) -> bool {
        self.entries.iter().all(|(_, p)| p.exists())
    }

    fn walk(&self) -> io::Result<Walk> {
        let mut w = Walk::default();
        for (rel, full) in &self.entries {
            w.accounting.walked += 1;
            match std::fs::metadata(full) {
                Ok(m) if m.is_file() => {
                    let mtime_ns = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX));
                    w.files.push(WalkFile {
                        path: rel.clone(),
                        size: m.len(),
                        mtime_ns,
                    });
                    w.accounting.files += 1;
                }
                Ok(_) => {
                    w.errors.push((rel.clone(), "not a regular file".into()));
                    w.accounting.errors += 1;
                }
                Err(e) => {
                    w.errors.push((rel.clone(), e.to_string()));
                    w.accounting.errors += 1;
                }
            }
        }
        w.files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(w)
    }

    fn open(&self, path: &[u8]) -> io::Result<Box<dyn Read + Send>> {
        let full = self
            .resolve(path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "file not in selection"))?;
        Ok(Box::new(File::open(full)?))
    }

    fn reread_uncached(&self, path: &[u8]) -> io::Result<UncachedRead> {
        let full = self
            .resolve(path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "file not in selection"))?;
        hash_uncached(full)
    }
}

/// Runs a full verified ingest of user-selected local files/folders, reporting progress per phase.
/// Optional `tags` are applied to every ingested content after sealing (empty = untagged).
pub fn ingest_local_paths(
    session: &Session,
    paths: &[PathBuf],
    label: Option<String>,
    tags: &[String],
    also_proxy: Option<&LocalProxyPlan>,
    mut on_progress: impl FnMut(IngestProgress),
) -> anyhow::Result<IngestReport> {
    let source = LocalSelectionSource::from_paths(paths, label, true)?;
    let local_files: Vec<PathBuf> = source.entries.iter().map(|(_, p)| p.clone()).collect();
    run_verified_ingest(
        session,
        &source,
        &local_files,
        tags,
        also_proxy,
        &mut on_progress,
    )
}

/// Runs a full verified ingest from any [`Source`] (used for both local folders and read-only
/// mounted SD cards) with per-phase progress reporting, optional batch project tagging, and
/// optional selective local proxy generation.
pub fn run_verified_ingest(
    session: &Session,
    source: &dyn Source,
    video_sources_for_proxies: &[PathBuf],
    tags: &[String],
    also_proxy: Option<&LocalProxyPlan>,
    on_progress: &mut impl FnMut(IngestProgress),
) -> anyhow::Result<IngestReport> {
    let mut client = session.client_clone();
    let agent = AgentClock {
        agent: "tapelib-desktop".into(),
        synchronized: Some(true),
        offset_ms: None,
    };

    on_progress(IngestProgress {
        phase: IngestPhase::Scanning,
        files_done: 0,
        files_total: 0,
        bytes_done: 0,
        bytes_total: 0,
        current_file: String::new(),
        message: "Beginning ingest and scanning files…".into(),
    });

    let id = client.begin(source.kind(), source.facts(), agent, source.read_only())?;
    let walk = source.walk()?;
    let total_files = walk.files.len();
    let total_bytes: u64 = walk.files.iter().map(|f| f.size).sum();
    let paths_bytes: Vec<Vec<u8>> = walk.files.iter().map(|f| f.path.clone()).collect();
    let coll = tapelib_ingest::collisions(&paths_bytes);
    client.scanned(id, walk.accounting, coll)?;

    on_progress(IngestProgress {
        phase: IngestPhase::Hashing,
        files_done: 0,
        files_total: total_files,
        bytes_done: 0,
        bytes_total: total_bytes,
        current_file: String::new(),
        message: format!("Hashing {total_files} files (BLAKE3 + XXH64)…"),
    });

    let mut offered = Vec::with_capacity(walk.files.len() + walk.errors.len());
    let mut hashed_bytes = 0u64;
    for (idx, f) in walk.files.iter().enumerate() {
        let name = String::from_utf8_lossy(&f.path).into_owned();
        on_progress(IngestProgress {
            phase: IngestPhase::Hashing,
            files_done: idx,
            files_total: total_files,
            bytes_done: hashed_bytes,
            bytes_total: total_bytes,
            current_file: name,
            message: format!("Hashing file {} of {total_files}…", idx + 1),
        });
        let base = tapelib_core::wire::Offered {
            path: f.path.clone(),
            size: f.size,
            mtime_ns: f.mtime_ns,
            digests: None,
            error: None,
        };
        let o = match source.open(&f.path).and_then(tapelib_io::hash_reader) {
            Ok(d) if d.id.size == f.size => tapelib_core::wire::Offered {
                digests: Some(d),
                ..base
            },
            Ok(d) => tapelib_core::wire::Offered {
                error: Some(format!(
                    "size changed while reading: {} listed, {} read",
                    f.size, d.id.size
                )),
                ..base
            },
            Err(e) => tapelib_core::wire::Offered {
                error: Some(e.to_string()),
                ..base
            },
        };
        offered.push(o);
        hashed_bytes += f.size;
    }
    for (p, e) in &walk.errors {
        offered.push(tapelib_core::wire::Offered {
            path: p.clone(),
            size: 0,
            mtime_ns: None,
            digests: None,
            error: Some(e.clone()),
        });
    }
    offered.sort_by(|a, b| a.path.cmp(&b.path));

    on_progress(IngestProgress {
        phase: IngestPhase::Offering,
        files_done: total_files,
        files_total: total_files,
        bytes_done: total_bytes,
        bytes_total: total_bytes,
        current_file: String::new(),
        message: "Checking have-list with server…".into(),
    });

    let missing = client.offer(id, offered.clone())?;
    let by_content: BTreeMap<ContentId, &[u8]> = offered
        .iter()
        .filter_map(|o| o.digests.map(|d| (d.id, o.path.as_slice())))
        .collect();

    let missing_bytes: u64 = missing.iter().map(|c| c.size).sum();
    let mut sent_bytes = 0u64;
    for (idx, cid) in missing.iter().enumerate() {
        let Some(rel) = by_content.get(cid) else {
            continue;
        };
        let name = String::from_utf8_lossy(rel).into_owned();
        on_progress(IngestProgress {
            phase: IngestPhase::Uploading,
            files_done: idx,
            files_total: missing.len(),
            bytes_done: sent_bytes,
            bytes_total: missing_bytes,
            current_file: name.clone(),
            message: format!("Uploading {} ({}/{})…", name, idx + 1, missing.len()),
        });
        for _attempt in 0..3 {
            let have = client.staged_len(*cid)?;
            let mut r = source.open(rel)?;
            io::copy(&mut Read::take(&mut r, have), &mut io::sink())?;
            match client.receive(*cid, have, &mut r) {
                Ok(n) if n >= cid.size => break,
                Ok(_) | Err(tapelib_ingest::Error::Offset(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        sent_bytes += cid.size;
    }

    client.staged(id)?;

    on_progress(IngestProgress {
        phase: IngestPhase::Verifying,
        files_done: 0,
        files_total: total_files,
        bytes_done: 0,
        bytes_total: total_bytes,
        current_file: String::new(),
        message: "Re-reading source uncached (O_DIRECT) for verification…".into(),
    });

    let ev = tapelib_ingest::second_read(source, &offered);
    let reduced = client.verify(id, &ev)?;

    on_progress(IngestProgress {
        phase: IngestPhase::Sealing,
        files_done: total_files,
        files_total: total_files,
        bytes_done: total_bytes,
        bytes_total: total_bytes,
        current_file: String::new(),
        message: "Sealing ingest on server…".into(),
    });

    let Sealed {
        ingest, level, dir, ..
    } = client.seal(id)?;

    let mut proxy_warnings = Vec::new();
    if !tags.is_empty() {
        let all_cids: Vec<ContentId> = offered
            .iter()
            .filter_map(|o| o.digests.map(|d| d.id))
            .collect();
        if !all_cids.is_empty() {
            let change = tapelib_core::event::TagChange {
                contents: all_cids,
                add: tags.to_vec(),
                remove: Vec::new(),
            };
            if let Err(e) = session.update_tags(&change) {
                proxy_warnings.push(format!("sealed, but could not apply project tags: {e}"));
            }
        }
    }

    let mut proxies = Vec::new();
    if let Some(plan) = also_proxy {
        let media: Vec<PathBuf> = video_sources_for_proxies
            .iter()
            .filter(|p| is_video_path(p))
            .filter(|p| {
                plan.only_paths
                    .as_ref()
                    .is_none_or(|allowed| allowed.iter().any(|root| p.starts_with(root)))
            })
            .cloned()
            .collect();
        if !media.is_empty() {
            on_progress(IngestProgress {
                phase: IngestPhase::MakingProxies,
                files_done: 0,
                files_total: media.len(),
                bytes_done: 0,
                bytes_total: 0,
                current_file: String::new(),
                message: format!(
                    "Generating {} local proxies ({})…",
                    media.len(),
                    plan.recipe
                ),
            });
            match proxy::generate_for_local_files(
                Some(session),
                &media,
                &plan.out_dir,
                &plan.recipe,
                plan.upload_to_server,
                |pp| {
                    on_progress(IngestProgress {
                        phase: IngestPhase::MakingProxies,
                        files_done: pp.done,
                        files_total: pp.total,
                        bytes_done: 0,
                        bytes_total: 0,
                        current_file: pp.current,
                        message: pp.stage,
                    });
                },
            ) {
                Ok(p) => proxies = p,
                Err(e) => proxy_warnings.push(format!("local proxy generation failed: {e}")),
            }
        }
    }

    let uploaded_files = missing.len();
    let deduplicated_files = total_files.saturating_sub(uploaded_files);

    on_progress(IngestProgress {
        phase: IngestPhase::Done,
        files_done: total_files,
        files_total: total_files,
        bytes_done: total_bytes,
        bytes_total: total_bytes,
        current_file: String::new(),
        message: format!("Sealed {ingest} ({level:?})"),
    });

    Ok(IngestReport {
        ingest_id: ingest,
        level,
        dir,
        total_files,
        uploaded_files,
        deduplicated_files,
        reduced_guarantee: reduced,
        proxies,
        proxy_warnings,
    })
}

fn is_video_path(p: &Path) -> bool {
    let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4"
            | "mov"
            | "mts"
            | "m2ts"
            | "m2t"
            | "ts"
            | "mxf"
            | "avi"
            | "mkv"
            | "m4v"
            | "mpg"
            | "mpeg"
            | "3gp"
            | "insv"
            | "braw"
            | "r3d"
            | "webm"
    )
}
