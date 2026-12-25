//! Identifiers: content IDs (PLAN.md Invariant 4) and time-sortable ingest IDs.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// `blake3-s<size>-<hash>`: identity by content; the size makes truncation visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ContentId {
    pub size: u64,
    pub blake3: [u8; 32],
}

impl ContentId {
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            size: bytes.len() as u64,
            blake3: *blake3::hash(bytes).as_bytes(),
        }
    }

    /// From a finished streaming hash and the number of bytes fed into it.
    #[must_use]
    pub fn from_hasher(h: &blake3::Hasher, size: u64) -> Self {
        Self {
            size,
            blake3: *h.finalize().as_bytes(),
        }
    }
}

impl fmt::Display for ContentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "blake3-s{}-{}",
            self.size,
            blake3::Hash::from_bytes(self.blake3).to_hex()
        )
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("not a content ID (blake3-s<size>-<64 hex>): {0:?}")]
pub struct BadContentId(String);

impl FromStr for ContentId {
    type Err = BadContentId;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || BadContentId(s.to_owned());
        let rest = s.strip_prefix("blake3-s").ok_or_else(bad)?;
        let (size, hex) = rest.split_once('-').ok_or_else(bad)?;
        if size.is_empty()
            || !size.bytes().all(|b| b.is_ascii_digit())
            || (size.len() > 1 && size.starts_with('0'))
        {
            return Err(bad());
        }
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(bad());
        }
        let hash = blake3::Hash::from_hex(hex).map_err(|_| bad())?;
        Ok(Self {
            size: size.parse().map_err(|_| bad())?,
            blake3: *hash.as_bytes(),
        })
    }
}

impl Serialize for ContentId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ContentId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// 48-bit milliseconds + 80 random bits, Crockford base32 (26 characters): sorts by time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct IngestId(u128);

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

impl IngestId {
    /// A new ID for the given time.
    ///
    /// # Panics
    /// If the operating system has no random source.
    #[must_use]
    pub fn new(at: jiff::Timestamp) -> Self {
        let mut r = [0u8; 10];
        getrandom::fill(&mut r).expect("OS random source");
        let ms = u128::try_from(at.as_millisecond()).unwrap_or(0) & ((1 << 48) - 1);
        let rand = r.iter().fold(0u128, |a, &b| (a << 8) | u128::from(b));
        Self((ms << 80) | rand)
    }

    #[must_use]
    pub fn millis(self) -> u64 {
        u64::try_from(self.0 >> 80).unwrap_or(0)
    }
}

impl fmt::Display for IngestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s: String = (0..26)
            .rev()
            .map(|i| CROCKFORD[((self.0 >> (i * 5)) & 31) as usize] as char)
            .collect();
        f.write_str(&s)
    }
}

impl FromStr for IngestId {
    type Err = BadContentId;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 26 || !s.as_bytes()[0].is_ascii_digit() || s.as_bytes()[0] > b'7' {
            return Err(BadContentId(s.to_owned()));
        }
        let mut v = 0u128;
        for c in s.bytes() {
            let d = CROCKFORD
                .iter()
                .position(|&x| x == c)
                .ok_or_else(|| BadContentId(s.to_owned()))?;
            v = (v << 5) | d as u128;
        }
        Ok(Self(v))
    }
}

impl TryFrom<String> for IngestId {
    type Error = BadContentId;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<IngestId> for String {
    fn from(id: IngestId) -> Self {
        id.to_string()
    }
}

/// Durable identity of one physical copy incarnation (or reclaim authorization), formatted as a
/// time-sortable 26-character Crockford base32 ULID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CopyId(u128);

impl CopyId {
    /// Mints a fresh unique `CopyId` for the given timestamp.
    ///
    /// # Panics
    /// If the operating system has no random source.
    #[must_use]
    pub fn new(at: jiff::Timestamp) -> Self {
        Self(IngestId::new(at).0)
    }

    /// Deterministically derives a valid `CopyId` from `seed` (used during catalog replay when
    /// an event did not specify an explicit `copy_id`, preserving deterministic rebuilds).
    #[must_use]
    pub fn deterministic(seed: &[u8]) -> Self {
        let h = blake3::hash(seed);
        let mut v = 0u128;
        for &b in h.as_bytes().iter().take(16) {
            v = (v << 8) | u128::from(b);
        }
        // Clear top 2 bits so the first base32 digit is in `0..=7`, matching valid ULIDs.
        Self(v & ((1u128 << 126) - 1))
    }
}

impl fmt::Display for CopyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        IngestId(self.0).fmt(f)
    }
}

impl FromStr for CopyId {
    type Err = BadContentId;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.parse::<IngestId>()?.0))
    }
}

impl TryFrom<String> for CopyId {
    type Error = BadContentId;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<CopyId> for String {
    fn from(id: CopyId) -> Self {
        id.to_string()
    }
}

/// Every hash tapelib keeps for one content: BLAKE3 (identity) and XXH64 (ASC MHL interchange).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Digests {
    pub id: ContentId,
    /// XXH64, seed 0, as ASC MHL and `xxhsum` use it.
    pub xxh64: u64,
}

impl Digests {
    #[must_use]
    pub fn xxh64_hex(&self) -> String {
        format!("{:016x}", self.xxh64)
    }
}

#[cfg(feature = "openapi")]
mod openapi {
    use utoipa::openapi::RefOr;
    use utoipa::openapi::schema::{ObjectBuilder, Schema, Type};

    fn string(description: &str, example: &str) -> RefOr<Schema> {
        ObjectBuilder::new()
            .schema_type(Type::String)
            .description(Some(description))
            .examples([example])
            .into()
    }

    impl utoipa::PartialSchema for super::ContentId {
        fn schema() -> RefOr<Schema> {
            string(
                "Content ID: blake3-s<size>-<hex hash>",
                "blake3-s5-a7c3f1c0d4fe24c5a3fc0f2f71cfa7bb4f8a1e0d35a4bd8d4f9e2d13f4a9fd1f",
            )
        }
    }
    impl utoipa::ToSchema for super::ContentId {}

    impl utoipa::PartialSchema for super::IngestId {
        fn schema() -> RefOr<Schema> {
            string(
                "Ingest ID: time-sortable, 26 Crockford base32 characters",
                "01JEQ4ZK3M9X0000000000000A",
            )
        }
    }
    impl utoipa::ToSchema for super::IngestId {}

    impl utoipa::PartialSchema for super::CopyId {
        fn schema() -> RefOr<Schema> {
            string(
                "Copy incarnation ID: 26 Crockford base32 characters",
                "01JEQ4ZK3M9X0000000000000B",
            )
        }
    }
    impl utoipa::ToSchema for super::CopyId {}
}
