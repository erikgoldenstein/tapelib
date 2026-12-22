//! Headless core for `tapelib-desktop` and future NLE plugins (Premiere Pro, DaVinci Resolve,
//! Filmcraft).
//!
//! Contains zero UI code so native Rust plugins can link this crate directly, while JavaScript,
//! Python, or Lua NLE plugins can talk to [`bridge`] over Unix domain socket or authenticated
//! loopback HTTP.

pub mod bridge;
pub mod cards;
pub mod config;
pub mod ingest;
pub mod player;
pub mod proxy;
pub mod session;

pub use config::{AuthMode, DesktopConfig};
pub use session::{LibrarySnapshot, Metrics, Session, SpriteSheet};
