//! Custody core (`docs/spec.md`): content identity, computed protection levels and the ingest
//! state machine. Pure logic; persistence, I/O and transport live behind ports.

pub mod analysis;
pub mod event;
pub mod hls;
pub mod id;
pub mod ingest;
pub mod protection;
pub mod wire;
