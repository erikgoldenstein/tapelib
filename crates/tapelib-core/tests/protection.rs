//! Spec §2.1 / S2.8: levels follow only from current verified copies, for any event history.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use tapelib_core::id::ContentId;
use tapelib_core::protection::{
    Facts, FailureDomain, Level, Location, ManifestEntry, Policy, Verification, carrier_level,
};

const T0: i64 = 1_800_000_000;

fn at(s: i64) -> Timestamp {
    Timestamp::from_second(T0 + s).unwrap()
}

fn loc(id: &str, device: &str, domain: FailureDomain, max_age_s: i64) -> Location {
    Location {
        id: id.into(),
        device: device.into(),
        domain,
        max_age: SignedDuration::from_secs(max_age_s),
    }
}

fn ver(location: &str, content: ContentId, s: i64, ok: bool) -> Verification {
    Verification {
        location: location.into(),
        content,
        at: at(s),
        ok,
    }
}

fn a() -> ContentId {
    ContentId::of(b"a")
}

fn b() -> ContentId {
    ContentId::of(b"b")
}

fn facts(locs: &[Location], vs: &[Verification]) -> Facts {
    let mut f = Facts::new(locs.iter().cloned());
    for v in vs {
        f.record(v);
    }
    f
}

#[test]
fn the_levels_by_example() {
    let day = 86_400;
    let locs = [
        loc("nas", "nas", FailureDomain::Home, 7 * day),
        loc("nas-2", "nas", FailureDomain::Home, 7 * day), // same device: counts once
        loc("replica", "replica", FailureDomain::Home, 7 * day),
        loc("laptop", "laptop", FailureDomain::Travel, 7 * day),
        loc("ssd", "ssd", FailureDomain::Travel, 7 * day),
        loc("offline", "disk-a", FailureDomain::Offline, 44 * day),
    ];
    let p = Policy::default();
    let now = at(0);
    let lvl = |vs: &[Verification]| facts(&locs, vs).level(a(), p, now);

    assert_eq!(lvl(&[]), Level::None);
    assert_eq!(lvl(&[ver("nas", a(), 0, true)]), Level::Ingested);
    assert_eq!(
        lvl(&[ver("nas", a(), 0, true), ver("nas-2", a(), 0, true)]),
        Level::Ingested,
        "one device"
    );
    assert_eq!(
        lvl(&[ver("laptop", a(), 0, true), ver("ssd", a(), 0, true)]),
        Level::TravelSafe
    );
    assert_eq!(
        lvl(&[ver("nas", a(), 0, true), ver("replica", a(), 0, true)]),
        Level::SafeToFormat
    );
    assert_eq!(
        lvl(&[ver("nas", a(), 0, true), ver("laptop", a(), 0, true)]),
        Level::SafeToFormat
    );
    assert_eq!(
        lvl(&[
            ver("nas", a(), 0, true),
            ver("replica", a(), 0, true),
            ver("offline", a(), 0, true)
        ]),
        Level::Archived
    );
    // A later failed check removes the copy; an expired one no longer counts (A3).
    assert_eq!(
        lvl(&[
            ver("nas", a(), -10, true),
            ver("replica", a(), -10, true),
            ver("replica", a(), -5, false)
        ]),
        Level::Ingested
    );
    assert_eq!(
        lvl(&[
            ver("nas", a(), 0, true),
            ver("replica", a(), -8 * day, true)
        ]),
        Level::Ingested
    );
    // A verification dated in the future (skewed clock) does not count yet.
    assert_eq!(
        lvl(&[ver("nas", a(), 0, true), ver("replica", a(), 60, true)]),
        Level::Ingested
    );
    // Unknown locations never count.
    assert_eq!(
        lvl(&[ver("nas", a(), 0, true), ver("elsewhere", a(), 0, true)]),
        Level::Ingested
    );
}

#[test]
fn carrier_level_is_the_weakest_file_and_unreadable_blocks() {
    let locs = [
        loc("nas", "nas", FailureDomain::Home, 100),
        loc("replica", "replica", FailureDomain::Home, 100),
    ];
    let f = facts(
        &locs,
        &[
            ver("nas", a(), 0, true),
            ver("replica", a(), 0, true),
            ver("nas", b(), 0, true),
        ],
    );
    let p = Policy::default();
    assert_eq!(
        carrier_level(&f, &[ManifestEntry::File(a())], p, at(0)),
        Level::SafeToFormat
    );
    assert_eq!(
        carrier_level(
            &f,
            &[ManifestEntry::File(a()), ManifestEntry::File(b())],
            p,
            at(0)
        ),
        Level::Ingested
    );
    assert_eq!(
        carrier_level(
            &f,
            &[ManifestEntry::File(a()), ManifestEntry::Unreadable],
            p,
            at(0)
        ),
        Level::None
    );
    assert_eq!(
        carrier_level(&f, &[], p, at(0)),
        Level::Archived,
        "nothing at risk"
    );
}

/// The definition, applied naively to the event list (the reference for the property test).
fn reference(
    locs: &[Location],
    vs: &[Verification],
    content: ContentId,
    p: Policy,
    now: Timestamp,
) -> Level {
    let mut devices: Vec<(&str, FailureDomain)> = Vec::new();
    for l in locs {
        let mine: Vec<&Verification> = vs
            .iter()
            .filter(|v| v.location == l.id && v.content == content)
            .collect();
        let Some(latest_t) = mine.iter().map(|v| v.at).max() else {
            continue;
        };
        let latest_ok = mine.iter().filter(|v| v.at == latest_t).all(|v| v.ok);
        if latest_ok && latest_t <= now && now.duration_since(latest_t) <= l.max_age {
            devices.push((&l.device, l.domain));
        }
    }
    let n = devices.iter().map(|d| d.0).collect::<BTreeSet<_>>().len();
    let domains: BTreeSet<FailureDomain> = devices.iter().map(|d| d.1).collect();
    match () {
        () if n == 0 => Level::None,
        () if n < p.numcopies.max(1) => Level::Ingested,
        () if !domains.contains(&FailureDomain::Home) => Level::TravelSafe,
        () if domains.contains(&FailureDomain::Offsite)
            || domains.contains(&FailureDomain::Offline) =>
        {
            Level::Archived
        }
        () => Level::SafeToFormat,
    }
}

fn domain() -> impl Strategy<Value = FailureDomain> {
    prop_oneof![
        Just(FailureDomain::Home),
        Just(FailureDomain::Travel),
        Just(FailureDomain::Offsite),
        Just(FailureDomain::Offline)
    ]
}

fn world() -> impl Strategy<Value = (Vec<Location>, Vec<Verification>, usize, i64)> {
    let locs = prop::collection::vec((0..4usize, domain(), 1..200i64), 1..6).prop_map(|v| {
        v.into_iter()
            .enumerate()
            .map(|(i, (dev, d, age))| loc(&format!("l{i}"), &format!("d{dev}"), d, age))
            .collect::<Vec<_>>()
    });
    (locs, 1..4usize, 0..300i64).prop_flat_map(|(locs, numcopies, now)| {
        let n = locs.len();
        let vs = prop::collection::vec(
            (
                0..n + 1,
                any::<bool>(),
                0..300i64,
                prop::bool::weighted(0.8),
            ),
            0..20,
        )
        .prop_map(move |v| {
            v.into_iter()
                .map(|(l, is_a, t, ok)| ver(&format!("l{l}"), if is_a { a() } else { b() }, t, ok))
                .collect::<Vec<_>>()
        });
        (Just(locs), vs, Just(numcopies), Just(now))
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn level_matches_the_definition((locs, vs, numcopies, now) in world()) {
        let p = Policy { numcopies };
        prop_assert_eq!(facts(&locs, &vs).level(a(), p, at(now)), reference(&locs, &vs, a(), p, at(now)));
    }

    #[test]
    fn event_order_does_not_matter((locs, vs, numcopies, now) in world()) {
        let p = Policy { numcopies };
        let mut rev = vs.clone();
        rev.reverse();
        prop_assert_eq!(facts(&locs, &vs).level(a(), p, at(now)), facts(&locs, &rev).level(a(), p, at(now)));
    }

    #[test]
    fn other_contents_never_count((locs, vs, numcopies, now) in world()) {
        let p = Policy { numcopies };
        let only_a: Vec<_> = vs.iter().filter(|v| v.content == a()).cloned().collect();
        prop_assert_eq!(facts(&locs, &vs).level(a(), p, at(now)), facts(&locs, &only_a).level(a(), p, at(now)));
    }

    #[test]
    fn time_alone_never_raises_a_level((locs, vs, numcopies, now) in world(), later in 0..300i64) {
        let p = Policy { numcopies };
        // Only past events: then waiting can only expire copies.
        let past: Vec<_> = vs.iter().filter(|v| v.at <= at(now)).cloned().collect();
        let f2 = facts(&locs, &past);
        prop_assert!(f2.level(a(), p, at(now + later)) <= f2.level(a(), p, at(now)));
    }
}
