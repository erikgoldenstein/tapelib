//! A mounted tree as a [`Source`]: card mounts, folders, ZFS snapshots.
//!
//! Read-only is taken from the mount (`statvfs` `ST_RDONLY`) or from a `.zfs/snapshot/` path;
//! anything else is writable and refused by the ingest (unless the caller explicitly accepts
//! it as a reduced guarantee, e.g. in unit tests).

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use tapelib_core::ingest::{CarrierFacts, WalkAccounting};
use tapelib_io::{UncachedRead, hash_uncached};
use tapelib_ports::{Source, Walk, WalkFile};

#[derive(Debug, Clone)]
pub struct FolderSource {
    root: PathBuf,
    kind: String,
    facts: CarrierFacts,
    assume_read_only: bool,
}

impl FolderSource {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, kind: &str) -> Self {
        let root = root.into();
        let facts = CarrierFacts {
            source_kind: kind.to_owned(),
            filesystem: fs_name(&root),
            label: root.file_name().map(|n| n.to_string_lossy().into_owned()),
            volume_serial: None,
            sd_cid: None,
        };
        Self {
            root,
            kind: kind.to_owned(),
            facts,
            assume_read_only: false,
        }
    }

    /// Adds carrier facts known from elsewhere (`UDisks`: label, serial, CID).
    #[must_use]
    pub fn with_facts(mut self, facts: CarrierFacts) -> Self {
        self.facts = facts;
        self
    }

    /// Treat a writable tree as read-only (tests; never in production paths).
    #[must_use]
    pub fn assume_read_only(mut self) -> Self {
        self.assume_read_only = true;
        self
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn full(&self, rel: &[u8]) -> io::Result<PathBuf> {
        let p = Path::new(std::ffi::OsStr::from_bytes(rel));
        if p.is_absolute()
            || p.components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path leaves the source",
            ));
        }
        Ok(self.root.join(p))
    }
}

#[cfg(target_os = "linux")]
fn fs_name(p: &Path) -> Option<String> {
    let t = rustix::fs::statfs(p).ok()?.f_type;
    #[allow(clippy::useless_conversion)]
    let t = i64::try_from(t).ok()?;
    Some(
        match t {
            0x4d44 => "vfat",
            0x2011_bab0 => "exfat",
            0xef53 => "ext4",
            0x2fc1_2fc1 => "zfs",
            0x0102_1994 => "tmpfs",
            0x5346_544e => "ntfs",
            0x9123_683e => "btrfs",
            0x5846_5342 => "xfs",
            0x6573_5546 => "fuse",
            _ => return Some(format!("0x{t:x}")),
        }
        .to_owned(),
    )
}

#[cfg(not(target_os = "linux"))]
fn fs_name(p: &Path) -> Option<String> {
    // On macOS/BSD, query `stat -f %T` / `df -T` or fall back to `"apfs"`/unknown cleanly.
    let out = std::process::Command::new("df")
        .arg("-T")
        .arg(p)
        .output()
        .ok()?;
    if out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(line) = text.lines().nth(1) {
            let fs = line.split_whitespace().nth(1)?;
            if !fs.is_empty() {
                return Some(fs.to_ascii_lowercase());
            }
        }
    }
    None
}

fn is_read_only_mount(p: &Path) -> bool {
    rustix::fs::statvfs(p).is_ok_and(|s| s.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY))
        || p.to_string_lossy().contains("/.zfs/snapshot/")
}

impl Source for FolderSource {
    fn kind(&self) -> &str {
        &self.kind
    }
    fn facts(&self) -> CarrierFacts {
        self.facts.clone()
    }
    fn read_only(&self) -> bool {
        self.assume_read_only || is_read_only_mount(&self.root)
    }
    fn present(&self) -> bool {
        self.root.is_dir()
    }

    fn walk(&self) -> io::Result<Walk> {
        let mut w = Walk::default();
        // The root itself must be readable; below it, every problem is an accounted error.
        fs::read_dir(&self.root)?;
        let mut stack: Vec<Vec<u8>> = vec![Vec::new()];
        while let Some(rel) = stack.pop() {
            let dir = if rel.is_empty() {
                self.root.clone()
            } else {
                self.full(&rel)?
            };
            let rd = match fs::read_dir(&dir) {
                Ok(r) => r,
                Err(e) => {
                    w.errors.push((rel, e.to_string()));
                    w.accounting.errors += 1;
                    w.accounting.dirs = w.accounting.dirs.saturating_sub(1);
                    continue;
                }
            };
            for ent in rd {
                w.accounting.walked += 1;
                let ent = match ent {
                    Ok(e) => e,
                    Err(e) => {
                        w.errors.push((rel.clone(), e.to_string()));
                        w.accounting.errors += 1;
                        continue;
                    }
                };
                let mut child = rel.clone();
                if !child.is_empty() {
                    child.push(b'/');
                }
                child.extend_from_slice(&ent.file_name().into_vec());
                match ent.metadata() {
                    Err(e) => {
                        w.errors.push((child, e.to_string()));
                        w.accounting.errors += 1;
                    }
                    Ok(m) if m.is_symlink() => {
                        w.symlinks.push(child);
                        w.accounting.symlinks += 1;
                    }
                    Ok(m) if m.is_dir() => {
                        w.accounting.dirs += 1;
                        stack.push(child);
                    }
                    Ok(m) if m.is_file() => {
                        let mtime_ns = m
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX));
                        w.files.push(WalkFile {
                            path: child,
                            size: m.len(),
                            mtime_ns,
                        });
                        w.accounting.files += 1;
                    }
                    Ok(_) => {
                        // Devices, sockets, FIFOs: not media; accounted as errors so nothing vanishes.
                        w.errors
                            .push((child, "not a regular file, directory or symlink".into()));
                        w.accounting.errors += 1;
                    }
                }
            }
        }
        w.files.sort_by(|a, b| a.path.cmp(&b.path));
        w.symlinks.sort();
        w.errors.sort();
        Ok(w)
    }

    fn open(&self, path: &[u8]) -> io::Result<Box<dyn Read + Send>> {
        if !self.present() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "source removed"));
        }
        Ok(Box::new(File::open(self.full(path)?)?))
    }

    fn reread_uncached(&self, path: &[u8]) -> io::Result<UncachedRead> {
        if !self.present() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "source removed"));
        }
        hash_uncached(&self.full(path)?)
    }
}

/// Accounting check helper used by tests and the conformance suite.
#[must_use]
pub fn accounted(a: &WalkAccounting) -> bool {
    a.files + a.dirs + a.symlinks + a.errors == a.walked
}
