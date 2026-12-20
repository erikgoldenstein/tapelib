//! Interchange with standard tools (PLAN.md Invariant 7): anything tapelib seals can be checked
//! without tapelib — `ascmhl verify` / `ascmhl-debug verify` on the MHL history, `b3sum -c` on
//! the exported hash list.
//!
//! - [`write_generation`]: one ASC MHL v2.0 generation (`ascmhl/NNNN_<root>_<date>.mhl`) plus
//!   the updated chain (`ascmhl/ascmhl_chain.xml`, C4 of every generation), written durably.
//! - [`read_generation`], [`read_chain`]: the parts tapelib needs back.
//! - [`b3sum_list`]: a `b3sum -c` compatible list.

mod c4;
mod read;
mod write;

pub use c4::c4_id;
pub use read::{ChainEntry, read_chain, read_generation};
pub use write::{Creator, Generation, write_generation};

use jiff::Timestamp;

/// What an entry records about a file (ASC MHL `action`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// First time this file was hashed in this history.
    Original,
    /// Hashed again and matched.
    Verified,
    /// Hashed again and did not match.
    Failed,
}

impl Action {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Verified => "verified",
            Self::Failed => "failed",
        }
    }
}

/// One file in a generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the MHL root, `/`-separated, UTF-8 (ASC MHL cannot carry other bytes).
    pub path: String,
    pub size: u64,
    pub mtime: Option<Timestamp>,
    pub xxh64: u64,
    pub action: Action,
    pub hashdate: Timestamp,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{file}: {reason}")]
    Format { file: String, reason: String },
}

/// `b3sum -c` input: `<hex>  <path>`; paths with `\` or a newline are escaped the way `b3sum`
/// itself writes them (a leading `\` on the line).
#[must_use]
pub fn b3sum_list<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a tapelib_core::id::ContentId)>,
) -> String {
    let mut out = String::new();
    for (path, id) in entries {
        let hex = blake3_hex(id);
        if path.contains('\\') || path.contains('\n') {
            let esc = path.replace('\\', "\\\\").replace('\n', "\\n");
            out.push('\\');
            out.push_str(&hex);
            out.push_str("  ");
            out.push_str(&esc);
        } else {
            out.push_str(&hex);
            out.push_str("  ");
            out.push_str(path);
        }
        out.push('\n');
    }
    out
}

fn blake3_hex(id: &tapelib_core::id::ContentId) -> String {
    use std::fmt::Write;
    id.blake3
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}
