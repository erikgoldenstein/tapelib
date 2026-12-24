//! Verification reads that come from the medium, not from a cache (`docs/spec.md` S1.1,
//! FMEA T11). A re-read served from the page cache compares RAM with RAM: a bad read from the
//! card or a bad write to the store would pass.
//!
//! 1. `O_DIRECT` with an aligned buffer: the kernel bypasses the page cache (ext4, xfs, vfat,
//!    exFAT; `OpenZFS` ≥ 2.3 with `direct=standard`).
//! 2. Where the filesystem refuses `O_DIRECT`: evict the file's clean pages (`fsync` +
//!    `POSIX_FADV_DONTNEED`), then read. Reported as [`Method::Evicted`] — best effort, because
//!    the kernel may keep pages it cannot drop.
//!
//! The flag alone proves nothing on filesystems without their own medium: tmpfs accepts
//! `O_DIRECT` (Linux ≥ 6.6) but is memory; FUSE (gocryptfs) and network filesystems pass it on,
//! yet a lower filesystem or the server may still answer from its cache. Those reads carry a
//! [`UncachedRead::limitation`] and are never a full guarantee.
//!
//! ZFS caveat: the ARC is not the page cache. Stores on ZFS keep staging on a dataset with
//! `primarycache=metadata`, so its data is never in the ARC (spec §4).
//!
//! No `unsafe`: the aligned buffer is a `bytemuck` cast, `O_DIRECT` an open flag.

use std::fs::File;
#[cfg(target_os = "linux")]
use std::fs::OpenOptions;
use std::io::{self, Read};
#[cfg(target_os = "linux")]
use std::num::NonZeroU64;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub mod digest;
pub mod durable;

pub use digest::{Digests, MultiHasher, digests_of, hash_reader};

/// How a read avoided the page cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `O_DIRECT`.
    Direct,
    /// Pages evicted before reading; a reduced guarantee.
    Evicted,
}

/// The result of a verification read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UncachedRead {
    pub digests: Digests,
    pub method: Method,
    /// Why the read may still not reflect the medium, from the filesystem type.
    pub limitation: Option<&'static str>,
}

impl UncachedRead {
    /// From the medium, with nothing in between that could answer instead.
    #[must_use]
    pub fn is_guaranteed(&self) -> bool {
        self.method == Method::Direct && self.limitation.is_none()
    }
}

/// Filesystems where bypassing the page cache does not mean reading the medium.
#[cfg(target_os = "linux")]
fn limitation(f: &File) -> Option<&'static str> {
    const TMPFS: i64 = 0x0102_1994;
    const RAMFS: i64 = 0x8584_58f6;
    const FUSE: i64 = 0x6573_5546;
    const NFS: i64 = 0x6969;
    const SMB2: i64 = 0xfe53_4d42;
    const CIFS: i64 = 0xff53_4d42;
    // `f_type` is i64 on x86_64 but narrower elsewhere.
    #[allow(clippy::useless_conversion)]
    let t = i64::try_from(rustix::fs::fstatfs(f).ok()?.f_type).unwrap_or(-1);
    match t {
        TMPFS | RAMFS => {
            Some("memory filesystem (tmpfs/ramfs): there is no medium to verify against")
        }
        FUSE => Some("FUSE: the filesystem below may answer from its cache"),
        NFS | SMB2 | CIFS => Some("network filesystem: the server may answer from its cache"),
        _ => None,
    }
}

#[cfg(not(target_os = "linux"))]
fn limitation(_f: &File) -> Option<&'static str> {
    None
}

/// Alignment and block size for `O_DIRECT` (covers 512-byte and 4 KiB logical sectors).
#[cfg(target_os = "linux")]
const ALIGN: usize = 4096;
/// Bytes per read.
const CHUNK: usize = 1 << 20;

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C, align(4096))]
struct Block([u8; ALIGN]);

#[cfg(target_os = "linux")]
struct AlignedBuf(Vec<Block>);

#[cfg(target_os = "linux")]
impl AlignedBuf {
    fn new(bytes: usize) -> Self {
        Self(vec![Block([0; ALIGN]); bytes.div_ceil(ALIGN)])
    }
    fn bytes(&mut self) -> &mut [u8] {
        bytemuck::cast_slice_mut(&mut self.0)
    }
}

/// Hashes `path` from the medium.
#[cfg(target_os = "linux")]
pub fn hash_uncached(path: &Path) -> io::Result<UncachedRead> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)
    {
        Ok(f) => {
            let limitation = limitation(&f);
            match hash_direct(f) {
                Ok(digests) => Ok(UncachedRead {
                    digests,
                    method: Method::Direct,
                    limitation,
                }),
                // Some filesystems accept the flag at open and refuse the read.
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => hash_evicted(path),
                Err(e) => Err(e),
            }
        }
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => hash_evicted(path),
        Err(e) => Err(e),
    }
}

/// Hashes `path` on non-Linux Unix platforms (e.g. macOS): syncs clean pages and reads sequentially,
/// honestly reporting [`Method::Evicted`] (reduced guarantee compared to Linux `O_DIRECT`).
#[cfg(not(target_os = "linux"))]
pub fn hash_uncached(path: &Path) -> io::Result<UncachedRead> {
    let mut f = File::open(path)?;
    let limitation = limitation(&f);
    let _ = rustix::fs::fsync(&f);
    let mut buf = vec![0u8; CHUNK];
    let mut h = MultiHasher::new();
    loop {
        let n = match f.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(UncachedRead {
        digests: h.finish(),
        method: Method::Evicted,
        limitation,
    })
}

#[cfg(target_os = "linux")]
fn hash_direct(mut f: File) -> io::Result<Digests> {
    let mut buf = AlignedBuf::new(CHUNK);
    let buf = buf.bytes();
    let mut h = MultiHasher::new();
    loop {
        // Every read starts at an aligned offset with an aligned length; only the last one
        // (at end of file) comes back short.
        let n = read_full(&mut f, buf)?;
        h.update(&buf[..n]);
        if n < buf.len() {
            break;
        }
    }
    Ok(h.finish())
}

/// Reads until `buf` is full or the file ends.
#[cfg(target_os = "linux")]
fn read_full(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => {
                n += k;
                // With O_DIRECT a read that is not block-aligned means end of file.
                if k % ALIGN != 0 {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(target_os = "linux")]
fn hash_evicted(path: &Path) -> io::Result<UncachedRead> {
    let mut f = File::open(path)?;
    let limitation = limitation(&f);
    // Dirty pages cannot be dropped; write them out first (a no-op for clean files).
    let _ = rustix::fs::fsync(&f);
    rustix::fs::fadvise(&f, 0, None::<NonZeroU64>, rustix::fs::Advice::DontNeed)?;
    let mut buf = vec![0u8; CHUNK];
    let mut h = MultiHasher::new();
    loop {
        let n = match f.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    // Leave nothing behind for the next verification either.
    let _ = rustix::fs::fadvise(&f, 0, None::<NonZeroU64>, rustix::fs::Advice::DontNeed);
    Ok(UncachedRead {
        digests: h.finish(),
        method: Method::Evicted,
        limitation,
    })
}
