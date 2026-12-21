//! Native SD card & removable drive detection, read-only custody checking, verified ingest,
//! and safe ejection via `UDisks2` (`tapelib-source-udisks`).

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;
use tapelib_core::protection::Level;
use tapelib_ports::Source as _;
use tapelib_source_udisks::{Volume, Volumes};

use crate::ingest::{IngestProgress, IngestReport, LocalProxyPlan, run_verified_ingest};
use crate::session::Session;

/// Summary of a detected removable filesystem (SD card, CFexpress, USB SSD).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardInfo {
    pub object: String,
    pub device: String,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub fs_type: Option<String>,
    pub mount_points: Vec<String>,
    pub sd_cid: Option<String>,
}

impl CardInfo {
    #[must_use]
    pub fn display_name(&self) -> String {
        self.label
            .as_deref()
            .filter(|s| !s.is_empty())
            .map_or_else(|| self.device.clone(), str::to_owned)
    }

    fn to_volume(&self) -> Volume {
        Volume {
            object: self.object.clone(),
            device: self.device.clone(),
            label: self.label.clone(),
            uuid: self.uuid.clone(),
            fs_type: self.fs_type.clone(),
            mount_points: self.mount_points.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardFileCheck {
    pub path: String,
    pub size: u64,
    pub content: Option<ContentId>,
    pub level: Level,
    pub copies: Vec<String>,
    pub error: Option<String>,
}

/// Custody audit of a plugged-in SD card against the tapelib server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardCheckReport {
    pub card: CardInfo,
    pub mount_point: PathBuf,
    pub read_only: bool,
    pub total_files: usize,
    pub total_bytes: u64,
    pub new_files: usize,
    pub one_copy_files: usize,
    pub safe_to_format_files: usize,
    pub unreadable_files: usize,
    pub overall_level: Level,
    pub safe_to_format: bool,
    pub files: Vec<CardFileCheck>,
}

/// Lists all removable volumes currently visible to `UDisks2`.
pub fn list_cards() -> anyhow::Result<Vec<CardInfo>> {
    let vols = Volumes::system()?;
    let list = vols.poll()?;
    Ok(list
        .into_iter()
        .map(|v| {
            let sd_cid = sd_cid_for(&v.device);
            CardInfo {
                object: v.object,
                device: v.device,
                label: v.label,
                uuid: v.uuid,
                fs_type: v.fs_type,
                mount_points: v.mount_points,
                sd_cid,
            }
        })
        .collect())
}

fn sd_cid_for(device: &str) -> Option<String> {
    let name = device.rsplit('/').next()?;
    let disk = name.split_once('p').map_or(name, |(d, _)| d);
    std::fs::read_to_string(format!("/sys/class/block/{disk}/device/cid"))
        .ok()
        .map(|s| s.trim().to_owned())
}

/// Mounts the card read-only (if not already mounted), walks every file, hashes it uncached,
/// and checks protection level against the tapelib server (`POST /v1/have` + `whereis`).
pub fn check_card(
    session: &Session,
    card: &CardInfo,
    mut on_progress: impl FnMut(usize, usize, String),
) -> anyhow::Result<CardCheckReport> {
    let vols = Volumes::system()?;
    let src = vols.mount_read_only(&card.to_volume())?;
    let walk = src.walk()?;
    let total_files = walk.files.len();
    let total_bytes: u64 = walk.files.iter().map(|f| f.size).sum();

    let mut hashed = Vec::with_capacity(total_files);
    let mut ids = Vec::new();

    for (idx, f) in walk.files.iter().enumerate() {
        let rel = String::from_utf8_lossy(&f.path).into_owned();
        on_progress(idx, total_files, rel.clone());
        match src.reread_uncached(&f.path) {
            Ok(r) => {
                ids.push(r.digests.id);
                hashed.push((rel, f.size, Some(r.digests.id), None));
            }
            Err(e) => {
                hashed.push((rel, f.size, None, Some(e.to_string())));
            }
        }
    }

    let held: BTreeSet<ContentId> = if ids.is_empty() {
        BTreeSet::new()
    } else {
        session.have(&ids)?.into_iter().collect()
    };

    let mut files = Vec::with_capacity(hashed.len() + walk.errors.len());
    let mut new_files = 0usize;
    let mut one_copy_files = 0usize;
    let mut safe_to_format_files = 0usize;
    let mut unreadable_files = 0usize;
    let mut min_level = Level::Archived;

    for (rel, size, cid, err) in hashed {
        if let Some(e) = err {
            unreadable_files += 1;
            min_level = Level::None;
            files.push(CardFileCheck {
                path: rel,
                size,
                content: None,
                level: Level::None,
                copies: vec![],
                error: Some(e),
            });
            continue;
        }
        let Some(cid) = cid else { continue };
        if !held.contains(&cid) {
            new_files += 1;
            min_level = min_level.min(Level::None);
            files.push(CardFileCheck {
                path: rel,
                size,
                content: Some(cid),
                level: Level::None,
                copies: vec![],
                error: None,
            });
            continue;
        }
        match session.whereis(cid) {
            Ok(w) => {
                if w.level >= Level::SafeToFormat {
                    safe_to_format_files += 1;
                } else {
                    one_copy_files += 1;
                }
                min_level = min_level.min(w.level);
                files.push(CardFileCheck {
                    path: rel,
                    size,
                    content: Some(cid),
                    level: w.level,
                    copies: w.current_copies,
                    error: None,
                });
            }
            Err(e) => {
                one_copy_files += 1;
                min_level = min_level.min(Level::Ingested);
                files.push(CardFileCheck {
                    path: rel,
                    size,
                    content: Some(cid),
                    level: Level::Ingested,
                    copies: vec![],
                    error: Some(e.to_string()),
                });
            }
        }
    }

    for (p, e) in walk.errors {
        unreadable_files += 1;
        min_level = Level::None;
        files.push(CardFileCheck {
            path: String::from_utf8_lossy(&p).into_owned(),
            size: 0,
            content: None,
            level: Level::None,
            copies: vec![],
            error: Some(e),
        });
    }

    let overall_level = if files.is_empty() {
        Level::Archived
    } else {
        min_level
    };
    let safe_to_format = overall_level >= Level::SafeToFormat && unreadable_files == 0;

    Ok(CardCheckReport {
        card: card.clone(),
        mount_point: src.root().to_path_buf(),
        read_only: src.read_only(),
        total_files,
        total_bytes,
        new_files,
        one_copy_files,
        safe_to_format_files,
        unreadable_files,
        overall_level,
        safe_to_format,
        files,
    })
}

/// Mounts the card read-only via `UDisks2` and runs a full verified ingest (with optional
/// simultaneous local proxy generation).
pub fn ingest_card(
    session: &Session,
    card: &CardInfo,
    tags: &[String],
    also_proxy: Option<&LocalProxyPlan>,
    mut on_progress: impl FnMut(IngestProgress),
) -> anyhow::Result<IngestReport> {
    let vols = Volumes::system()?;
    let src = vols.mount_read_only(&card.to_volume())?;
    let walk = src.walk()?;
    let full_paths: Vec<PathBuf> = walk
        .files
        .iter()
        .map(|f| {
            use std::os::unix::ffi::OsStrExt as _;
            src.root()
                .join(std::path::Path::new(std::ffi::OsStr::from_bytes(&f.path)))
        })
        .collect();
    run_verified_ingest(
        session,
        &src,
        &full_paths,
        tags,
        also_proxy,
        &mut on_progress,
    )
}

/// Unmounts the card cleanly via `UDisks2`.
pub fn eject_card(card: &CardInfo) -> anyhow::Result<()> {
    let vols = Volumes::system()?;
    vols.unmount(&card.to_volume())?;
    Ok(())
}
