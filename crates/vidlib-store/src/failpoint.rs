//! Failpoints for crash tests (spec S2.2/S2.3, PLAN "failpoint matrix").
//!
//! - In-process: `archive.failpoints.arm("seal.before_marker")` makes that point return
//!   `Error::Injected` once.
//! - Whole process (VM kill/power-cut tests): `VIDLIB_FAILPOINT=<name>` aborts the process at
//!   that point, like `kill -9`.

use std::collections::BTreeSet;
use std::sync::Mutex;

use crate::Error;

/// Every failpoint, in the order an ingest passes them.
pub const ALL: &[&str] = &[
    "receive.before_rename",
    "seal.placed",
    "seal.before_marker",
    "seal.before_protect",
    "seal.before_event",
    "seal.before_cleanup",
];

#[derive(Debug, Default)]
pub struct Failpoints(Mutex<BTreeSet<&'static str>>);

impl Failpoints {
    pub fn arm(&self, name: &'static str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name);
    }

    pub(crate) fn hit(&self, name: &'static str) -> Result<(), Error> {
        failpoint(name);
        if self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name)
        {
            return Err(Error::Injected(name));
        }
        Ok(())
    }
}

/// Aborts the process when `VIDLIB_FAILPOINT` names this point.
pub fn failpoint(name: &str) {
    if std::env::var("VIDLIB_FAILPOINT").is_ok_and(|v| v == name) {
        eprintln!("vidlib: failpoint {name}: aborting");
        std::process::abort();
    }
}
