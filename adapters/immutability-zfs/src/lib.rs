//! ZFS snapshot + hold after every seal (ADR 0008), through `libzfs_core` — the stable,
//! documented C interface `OpenZFS` provides for programs (`lzc_snapshot`, `lzc_hold`).
//!
//! The library is loaded at runtime (`libloading`), so tapelib builds and runs without ZFS; a
//! store that asks for ZFS immutability where it is missing fails at start, loudly.
//!
//! The snapshot covers the whole `originals` dataset (`<dataset>@seal-<ingest-id>`), held with
//! the tag `tapelib`, so neither a `zfs destroy` nor a retention script can remove it.
#![allow(unsafe_code)]

use std::ffi::{CString, c_char, c_int, c_void};
use std::io;
use std::path::Path;

use libloading::{Library, Symbol};
use tapelib_ports::Immutability;

type NvList = c_void;

#[derive(Debug)]
pub struct Zfs {
    dataset: String,
    core: Library,
    nvpair: Library,
}

fn other(e: impl ToString) -> io::Error {
    io::Error::other(e.to_string())
}

/// The ZFS dataset mounted at or above `path`, from `/proc/self/mountinfo`.
pub fn dataset_of(path: &Path) -> io::Result<String> {
    let path = std::fs::canonicalize(path)?;
    let info = std::fs::read_to_string("/proc/self/mountinfo")?;
    let mut best: Option<(usize, String)> = None;
    for line in info.lines() {
        // id parent maj:min root mountpoint opts ... - fstype source superopts
        let mut it = line.split(" - ");
        let (Some(left), Some(right)) = (it.next(), it.next()) else {
            continue;
        };
        let mp = left.split(' ').nth(4).unwrap_or("").replace("\\040", " ");
        let mut r = right.split(' ');
        let (Some(fstype), Some(source)) = (r.next(), r.next()) else {
            continue;
        };
        if fstype == "zfs"
            && path.starts_with(&mp)
            && best.as_ref().is_none_or(|(l, _)| mp.len() > *l)
        {
            best = Some((mp.len(), source.to_owned()));
        }
    }
    best.map(|b| b.1)
        .ok_or_else(|| other(format!("{} is not on a ZFS dataset", path.display())))
}

impl Zfs {
    /// Loads `libzfs_core` and finds the dataset holding `path`.
    pub fn detect(path: &Path) -> io::Result<Self> {
        let dataset = dataset_of(path)?;
        let core = load("libzfs_core")?;
        let nvpair = load("libnvpair")?;
        // SAFETY: `int libzfs_core_init(void)`.
        let rc = unsafe {
            let init: Symbol<'_, unsafe extern "C" fn() -> c_int> =
                core.get(b"libzfs_core_init\0").map_err(other)?;
            init()
        };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        Ok(Self {
            dataset,
            core,
            nvpair,
        })
    }

    #[must_use]
    pub fn dataset(&self) -> &str {
        &self.dataset
    }

    /// Snapshot `<dataset>@<name>` and hold it with tag `tapelib`.
    pub fn snapshot_and_hold(&self, name: &str) -> io::Result<String> {
        let snap = format!("{}@{name}", self.dataset);
        let csnap = CString::new(snap.clone()).map_err(other)?;
        let tag = CString::new("tapelib").map_err(other)?;
        // SAFETY: the signatures below are libnvpair's and libzfs_core's public C API
        // (sys/nvpair.h, libzfs_core.h); every nvlist allocated here is freed here.
        unsafe {
            let alloc: Symbol<'_, unsafe extern "C" fn() -> *mut NvList> =
                self.nvpair.get(b"fnvlist_alloc\0").map_err(other)?;
            let free: Symbol<'_, unsafe extern "C" fn(*mut NvList)> =
                self.nvpair.get(b"fnvlist_free\0").map_err(other)?;
            let add_bool: Symbol<'_, unsafe extern "C" fn(*mut NvList, *const c_char)> =
                self.nvpair.get(b"fnvlist_add_boolean\0").map_err(other)?;
            let add_str: Symbol<
                '_,
                unsafe extern "C" fn(*mut NvList, *const c_char, *const c_char),
            > = self.nvpair.get(b"fnvlist_add_string\0").map_err(other)?;
            let lzc_snapshot: Symbol<
                '_,
                unsafe extern "C" fn(*mut NvList, *mut NvList, *mut *mut NvList) -> c_int,
            > = self.core.get(b"lzc_snapshot\0").map_err(other)?;
            let lzc_hold: Symbol<
                '_,
                unsafe extern "C" fn(*mut NvList, c_int, *mut *mut NvList) -> c_int,
            > = self.core.get(b"lzc_hold\0").map_err(other)?;

            let snaps = alloc();
            add_bool(snaps, csnap.as_ptr());
            let mut errs: *mut NvList = std::ptr::null_mut();
            let rc = lzc_snapshot(snaps, std::ptr::null_mut(), &raw mut errs);
            free(snaps);
            if !errs.is_null() {
                free(errs);
            }
            // EEXIST: taken before a crash (resume): fine, it is the same seal.
            if rc != 0 && rc != 17 {
                return Err(io::Error::from_raw_os_error(rc));
            }
            let holds = alloc();
            add_str(holds, csnap.as_ptr(), tag.as_ptr());
            let mut errs: *mut NvList = std::ptr::null_mut();
            let rc = lzc_hold(holds, -1, &raw mut errs);
            free(holds);
            if !errs.is_null() {
                free(errs);
            }
            if rc != 0 && rc != 17 {
                return Err(io::Error::from_raw_os_error(rc));
            }
        }
        Ok(snap)
    }
}

impl Immutability for Zfs {
    fn name(&self) -> &str {
        "zfs-snapshot-hold"
    }
    fn protect(&self, _dir: &Path, label: &str) -> io::Result<Option<String>> {
        self.snapshot_and_hold(label).map(Some)
    }
    fn effective(&self) -> bool {
        true
    }
}

/// Loads `<name>.so.3` (or `.so`) from `TAPELIB_LIBZFS_DIR` when set (NixOS keeps it out of
/// the default search path), else from the system's library path.
fn load(name: &str) -> io::Result<Library> {
    let dir = std::env::var_os("TAPELIB_LIBZFS_DIR").map(std::path::PathBuf::from);
    let mut last = None;
    for file in [format!("{name}.so.3"), format!("{name}.so")] {
        let path = dir
            .as_ref()
            .map_or_else(|| std::path::PathBuf::from(&file), |d| d.join(&file));
        // SAFETY: loading the system's libzfs_core/libnvpair runs their initializers only.
        match unsafe { Library::new(&path) } {
            Ok(l) => return Ok(l),
            Err(e) => last = Some(e),
        }
    }
    Err(other(
        last.map_or_else(|| "not found".to_owned(), |e| e.to_string()),
    ))
}
