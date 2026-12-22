//! Synthetic recording devices for tests and simulation (PLAN.md §Repository layout:
//! `tapelib-testkit`). A device is a set of generic traits (`spec`), never a vendor; running its
//! steps (`card`) yields card trees with ground truth. Specs live in `cards/*.toml`.

pub mod card;
pub mod markers;
pub mod media;
pub mod spec;

use std::path::Path;

use anyhow::{Context, Result};

pub fn load(path: &Path) -> Result<spec::Spec> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}
