//! One read, every hash tapelib keeps: BLAKE3 (content ID) and XXH64 (MHL interchange).

use std::io::{self, Read};

use tapelib_core::id::ContentId;
use xxhash_rust::xxh64::Xxh64;

pub use tapelib_core::id::Digests;

/// Both hashes of a byte slice.
#[must_use]
pub fn digests_of(bytes: &[u8]) -> Digests {
    let mut h = MultiHasher::new();
    h.update(bytes);
    h.finish()
}

pub struct MultiHasher {
    blake3: blake3::Hasher,
    xxh64: Xxh64,
    size: u64,
}

impl std::fmt::Debug for MultiHasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MultiHasher")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl Default for MultiHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiHasher {
    #[must_use]
    pub fn new() -> Self {
        Self {
            blake3: blake3::Hasher::new(),
            xxh64: Xxh64::new(0),
            size: 0,
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.blake3.update(bytes);
        self.xxh64.update(bytes);
        self.size += bytes.len() as u64;
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    #[must_use]
    pub fn finish(&self) -> Digests {
        Digests {
            id: ContentId::from_hasher(&self.blake3, self.size),
            xxh64: self.xxh64.digest(),
        }
    }
}

/// Hashes a reader to its end (a normal, possibly cached read: first reads and streams).
pub fn hash_reader(mut r: impl Read) -> io::Result<Digests> {
    let mut h = MultiHasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(h.finish()),
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}
