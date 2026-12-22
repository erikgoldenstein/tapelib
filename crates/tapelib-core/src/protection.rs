//! Protection levels (spec §2.1, ADR 0009): a pure function of verification events, locations,
//! settings and the current time. Never stored as truth.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::id::ContentId;

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureDomain {
    Home,
    Travel,
    Offsite,
    Offline,
}

/// What the user is told. Ordered: a higher level implies every lower one.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Level {
    /// No current verified copy anywhere.
    None,
    Ingested,
    TravelSafe,
    SafeToFormat,
    Archived,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub id: String,
    /// Two locations on one device count once.
    pub device: String,
    pub domain: FailureDomain,
    /// How long a verification stays current (spec §3.2).
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub max_age: SignedDuration,
}

/// One verification event for one content at one location.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(as = ProtectionVerification))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub location: String,
    pub content: ContentId,
    #[cfg_attr(feature = "openapi", schema(value_type = String, format = DateTime))]
    pub at: Timestamp,
    pub ok: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub numcopies: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self { numcopies: 2 }
    }
}

/// The verification facts the levels are computed from.
#[derive(Debug, Default)]
pub struct Facts {
    locations: BTreeMap<String, Location>,
    /// Latest verification per (content, location), by time; on equal times a failure wins.
    latest: BTreeMap<(ContentId, String), (Timestamp, bool)>,
}

impl Facts {
    #[must_use]
    pub fn new(locations: impl IntoIterator<Item = Location>) -> Self {
        Self {
            locations: locations.into_iter().map(|l| (l.id.clone(), l)).collect(),
            latest: BTreeMap::new(),
        }
    }

    pub fn record(&mut self, v: &Verification) {
        let key = (v.content, v.location.clone());
        let newer = self
            .latest
            .get(&key)
            .is_none_or(|&(t, ok)| v.at > t || (v.at == t && ok && !v.ok));
        if newer {
            self.latest.insert(key, (v.at, v.ok));
        }
    }

    /// The locations holding a current, verified copy of `content`.
    #[must_use]
    pub fn current_copies(&self, content: ContentId, now: Timestamp) -> Vec<&Location> {
        self.current_copies_excluding(content, now, None)
    }

    /// Like [`Facts::current_copies`], optionally excluding one location ID (used before
    /// reclaiming a travel store to ensure remaining copies still meet the target level).
    #[must_use]
    pub fn current_copies_excluding(
        &self,
        content: ContentId,
        now: Timestamp,
        exclude_location: Option<&str>,
    ) -> Vec<&Location> {
        self.latest
            .range((content, String::new())..)
            .take_while(|((c, _), _)| *c == content)
            .filter_map(|((_, loc), &(at, ok))| {
                if exclude_location == Some(loc.as_str()) {
                    return None;
                }
                let l = self.locations.get(loc)?;
                let current = ok && at <= now && now.duration_since(at) <= l.max_age;
                current.then_some(l)
            })
            .collect()
    }

    #[must_use]
    pub fn level(&self, content: ContentId, policy: Policy, now: Timestamp) -> Level {
        self.level_excluding(content, policy, now, None)
    }

    #[must_use]
    pub fn level_excluding(
        &self,
        content: ContentId,
        policy: Policy,
        now: Timestamp,
        exclude_location: Option<&str>,
    ) -> Level {
        // One vote per device; a device's domains are those of its counted locations.
        let mut devices: BTreeMap<&str, BTreeSet<FailureDomain>> = BTreeMap::new();
        for l in self.current_copies_excluding(content, now, exclude_location) {
            devices.entry(&l.device).or_default().insert(l.domain);
        }
        if devices.is_empty() {
            return Level::None;
        }
        if devices.len() < policy.numcopies.max(1) {
            return Level::Ingested;
        }
        let domains: BTreeSet<FailureDomain> = devices.values().flatten().copied().collect();
        if !domains.contains(&FailureDomain::Home) {
            return Level::TravelSafe;
        }
        if domains
            .iter()
            .any(|d| matches!(d, FailureDomain::Offsite | FailureDomain::Offline))
        {
            Level::Archived
        } else {
            Level::SafeToFormat
        }
    }
}

/// One entry of a carrier's manifest, as far as protection is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestEntry {
    File(ContentId),
    /// A file that could not be read: the carrier is never safe while it exists (C9).
    Unreadable,
}

/// The carrier's level: the minimum over its files; an empty carrier has nothing at risk.
#[must_use]
pub fn carrier_level(
    facts: &Facts,
    entries: &[ManifestEntry],
    policy: Policy,
    now: Timestamp,
) -> Level {
    carrier_level_excluding(facts, entries, policy, now, None)
}

/// Like [`carrier_level`], computing the level as if `exclude_location` no longer held any copies.
#[must_use]
pub fn carrier_level_excluding(
    facts: &Facts,
    entries: &[ManifestEntry],
    policy: Policy,
    now: Timestamp,
    exclude_location: Option<&str>,
) -> Level {
    entries
        .iter()
        .map(|e| match e {
            ManifestEntry::File(c) => facts.level_excluding(*c, policy, now, exclude_location),
            ManifestEntry::Unreadable => Level::None,
        })
        .min()
        .unwrap_or(Level::Archived)
}
