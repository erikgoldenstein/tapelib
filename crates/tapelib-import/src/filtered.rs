//! The source an import ingests: another source minus the excluded entries, which are counted
//! in the walk accounting (`excluded`) instead of disappearing.

use std::io::{self, Read};

use tapelib_core::ingest::CarrierFacts;
use tapelib_ports::{Source, Walk};

use crate::Rules;

#[derive(Debug)]
pub struct Filtered<S> {
    pub inner: S,
    pub rules: Rules,
}

impl<S: Source> Source for Filtered<S> {
    fn kind(&self) -> &str {
        "import"
    }
    fn facts(&self) -> CarrierFacts {
        let mut f = self.inner.facts();
        f.source_kind = "import".into();
        f
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
    fn present(&self) -> bool {
        self.inner.present()
    }
    fn walk(&self) -> io::Result<Walk> {
        let mut w = self.inner.walk()?;
        let before = w.files.len();
        w.files.retain(|f| {
            self.rules
                .excludes(&String::from_utf8_lossy(&f.path))
                .is_none()
        });
        let dropped = (before - w.files.len()) as u64;
        w.accounting.files -= dropped;
        w.accounting.excluded += dropped;
        Ok(w)
    }
    fn open(&self, path: &[u8]) -> io::Result<Box<dyn Read + Send>> {
        self.inner.open(path)
    }
    fn reread_uncached(&self, path: &[u8]) -> io::Result<tapelib_io::UncachedRead> {
        self.inner.reread_uncached(path)
    }
}
