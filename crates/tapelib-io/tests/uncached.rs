//! Correct hashes at every alignment edge; honest guarantees per filesystem.
#![allow(clippy::unwrap_used)]

use std::path::Path;

use tapelib_core::id::ContentId;
use tapelib_io::{UncachedRead, hash_uncached};

fn check(dir: &Path) -> Vec<UncachedRead> {
    let mut reads = Vec::new();
    for size in [
        0usize,
        1,
        511,
        512,
        4095,
        4096,
        4097,
        (1 << 20) - 1,
        1 << 20,
        (1 << 20) + 1,
        3 * (1 << 20) + 7,
    ] {
        let bytes: Vec<u8> = (0..size)
            .map(|i| u8::try_from(i * 31 % 251).unwrap())
            .collect();
        let p = dir.join(format!("f{size}"));
        std::fs::write(&p, &bytes).unwrap();
        let r = hash_uncached(&p).unwrap();
        assert_eq!(r.digests, tapelib_io::digests_of(&bytes), "size {size}");
        assert_eq!(r.digests.id, ContentId::of(&bytes));
        reads.push(r);
    }
    reads
}

#[test]
fn hashes_match_on_the_build_filesystem() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let reads = check(dir.path());
    assert!(
        reads
            .iter()
            .all(|r| (r.method, r.limitation) == (reads[0].method, reads[0].limitation))
    );
}

#[test]
fn memory_filesystems_are_never_a_guarantee() {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        return;
    }
    let dir = tempfile::tempdir_in(shm).unwrap();
    for r in check(dir.path()) {
        assert!(!r.is_guaranteed(), "{r:?}");
        assert!(r.limitation.unwrap().contains("memory"));
    }
}

#[test]
fn missing_files_are_errors() {
    assert!(hash_uncached(Path::new("/nonexistent/tapelib")).is_err());
}
