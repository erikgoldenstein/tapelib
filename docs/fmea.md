# Failure-mode analysis (FMEA)

Every way footage can be **lost, corrupted, misdated, duplicated or made unfindable**, from
capture to year 10 (PLAN.md §Phase 0D). This table drives the spec (`docs/spec.md`, Phase 1)
and the test suite: every row names its detection and the test that proves it. Gate 0 needs a
**decision** on every row: *mitigate* (with a named test), *accept* (with a reason) or
*escalate* (needs the user).

**Status: seed.** Rows come from the plan's seed list and the design. Likelihood stays `?`
until the Phase 0 evidence and the incident history (0.4) are in; incidents add rows marked
`[0.4]`. Decisions are proposals until the user has reviewed them.

Scales — **Severity**: 5 footage lost for good · 4 lost unless an operator restores it ·
3 misdated/duplicated/unfindable · 2 a guarantee is weaker than shown · 1 cosmetic.
**Likelihood**: 5 every month · 4 yearly · 3 once in the archive's life · 2 rare · 1 freak.

Test IDs: `sim:` simulation scenario (PLAN.md §Simulation test suite), `prop:` property test,
`unit:`/`int:` crate tests, `fuzz:`, `vm:` NixOS VM test, `oracle:` external check, `real:`
Phase R check.

## Capture and card

| # | Failure | Cause | Effect | Sev | Lik | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|
| C1 | Card read returns wrong bytes once | Flaky reader, contacts, card controller | Corrupt original archived as good | 5 | ? | Independent source re-read hash ≠ copy hash; camera checksums | Re-read the source after copy (Inv. 2); compare with camera checksums where present; retry with another reader | `sim: bad read injected on the source`; `vm:` dm-flakey under card | mitigate |
| C2 | Reader drops off mid-copy | USB reset, power, loose cable | Partial ingest | 4 | ? | Short read / EIO / device removal event | State machine resumes from verified offsets; nothing counts before Verified | `sim: card yanked mid-copy` | mitigate |
| C3 | Card yanked by the user | Impatience | Partial ingest, user believes it is done | 4 | ? | Removal event before `Sealed` | Notification only at protection levels; "not safe" shown loudly | `sim: card yanked mid-copy` | mitigate |
| C4 | Reformatted card reuses file names (C0001.MP4 again) | In-camera format resets counters | Overwrite of the earlier asset, or false "already ingested" | 5 | ? (0.1 reformat image) | Identity is content hash, not path | Content IDs (Inv. 4); ingest dirs per ingest | `sim: reformatted card with recycled names` | mitigate |
| C5 | Clip chaptered across files or across cards | 4 GB FAT32 limit, card full | Clip incomplete or split into unrelated assets | 3 | ? (0.5) | Chapter naming/metadata per device profile | `Clip` groups chapters; missing chapter reported | `sim:` multi-card chapter scenario (to add) | mitigate |
| C6 | Two devices write identical file names | Same camera model, defaults | Collision, wrong device attribution | 3 | ? | Content IDs; device identity from card/metadata | Paths are provenance only | `sim: two devices with identical names` | mitigate |
| C7 | Camera clock wrong / wrong zone / DST jump / battery reset | User settings, lost backup battery | Misdated assets, wrong shoots | 3 | ? (0.2) | QR clock measurement; jumps vs ingest time upper bound | Clock periods with offset+drift; confidence per time; regroup on change | `sim: clock period change`; `oracle:` NTP-clock photos | mitigate |
| C8 | FAT mtime without zone used as capture time | No metadata time | Off by the zone offset | 3 | ? | Time source recorded with confidence `upper-bound`/`inferred` | Prefer metadata; zone from device clock period | `unit:` time-source ranking | mitigate |
| C9 | Card is physically failing (bad sectors) | Wear, damage | Some files unreadable | 5 | ? | ddrescue-like retries; EIO per file | Report unreadable files per file; never `SafeToFormat` while any file failed | `sim: dm-error under card` | mitigate |
| C10 | Card formatted before copies are verified | Misread notification, manual override | Footage lost | 5 | ? | `SafeToFormat` computed, never asserted (Inv. 9) | Override journaled and warned until copies exist | `prop:` no false protection level | mitigate |
| C11 | Card returns 0-byte files | Card ejected without unmount (exFAT), camera crash during recording [prior-art: OffShoot alerts on it] | Empty or truncated clip archived as if complete | 4 | ? | 0-byte or size-vs-duration mismatch per file; container parse fails | Flag per file in the transfer report; never `SafeToFormat` silently with such files; keep the card image option (0.1) | `sim:` 0-byte and truncated files on a card (to add) | mitigate |

## Transfer, staging and seal

| # | Failure | Cause | Effect | Sev | Lik | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|
| T1 | Destination silently corrupts a write | Bad RAM/disk/controller | Corrupt archived copy | 5 | ? | Receiving store re-hashes independently (Inv. 2) | Verify before counting; ZFS checksums; fixity | `sim: dm-flakey under archive` | mitigate |
| T2 | ENOSPC during ingest | Full pool / travel disk | Partial ingest | 3 | ? | Write errors; free-space precheck | Precheck + clean `Failed{resumable}` | `sim: ENOSPC on server and travel store` | mitigate |
| T3 | Power loss mid-seal | Outage | Half-sealed ingest that looks complete | 5 | ? | `SEALED` written last after fsyncs; journal entry | Durability protocol (1.4); resume or roll back on start | `sim: power cut at every failpoint` | mitigate |
| T4 | SMB write reported but not durable | Server cache, async mount | Copy counted that is not on disk | 5 | ? | Read-back verify after close; capability probe | SMB backend declares reduced guarantees; verify by re-read | `sim: Samba restart mid-write` | mitigate |
| T5 | Kill -9 / crash at any point | Bug, OOM | Inconsistent state | 4 | ? | Startup recovery scan | One transaction + journal entry per transition | `sim: failpoint matrix` | mitigate |
| T6 | Same card ingested twice | User re-plugs | Duplicates | 2 | ? | Content IDs | Zero new assets on re-ingest | `sim: re-ingest same card` | mitigate |
| T7 | Software bug marks an unverified copy as verified | Bug in state machine / level logic | False `SafeToFormat` → footage lost | 5 | ? | Levels computed from verification events; external checks | Typestate; property tests; `ascmhl-debug verify` / `b3sum -c` at every gate | `prop:` sequences; `oracle:` at gates | mitigate |
| T8 | Staging area cleaned while still needed | Bug, manual cleanup | Lost data mid-ingest | 4 | ? | Staging referenced by journal state | Staging never exported; cleaned only after Sealed | `sim:` failpoint matrix | mitigate |
| T9 | "Verified" means only size/mtime compared | Verification mode weaker than the label suggests [prior-art: OffShoot default "Transfer" mode is size-only] | False confidence, card formatted, corrupt copies | 5 | ? | Protection levels list the evidence they rest on | Levels require byte hashes from an independent read of every copy; no size-only mode exists | `prop:` levels only from hash verification events | mitigate |
| T10 | Hash taken over from an existing manifest (MHL) treated as verified | Reusing a manifest gated only by size and mtime [prior-art: OffShoot] | Source corruption since the manifest goes unnoticed | 4 | ? | Manifest hashes recorded as *claimed* | J0/ingest compare claimed vs read hashes; only read hashes count | `sim:` J0 import of a folder whose MHL disagrees with its bytes | mitigate |

## Travel and sync

| # | Failure | Cause | Effect | Sev | Lik | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|
| S1 | Laptop and SSD lost/stolen together | Same bag | All travel copies gone | 5 | ? | — | `TravelSafe` ≠ `SafeToFormat`; keep cards until home; optional third copy | `prop:` levels | mitigate (UX) / accept residual |
| S2 | SSD unplugged during travel ingest | Cable, user | Travel copy incomplete | 3 | ? | Write/flush errors, device removal | Not travel-safe until verified; resume | `sim: SSD unplugged` | mitigate |
| S3 | Sync never finishes | Bad networks, short trips | Travel copies are the only copies for long | 4 | ? | Backlog metric and UI | Prioritized, resumable sync; backlog shown | `sim: tunnel drops mid-sync` | mitigate |
| S4 | Tunnel drops / laptop sleeps mid-sync | Networks | Duplicate or torn uploads | 3 | ? | Byte-offset resume with hashes | Upload by content ID, server re-hash | `sim: laptop sleeps repeatedly` | mitigate |
| S5 | Travel store reclaimed before home copy verified | Bug, full disk | Loss | 5 | ? | Level check before reclaim | Reclaim only at `SafeToFormat` at home | `sim: travel store reclaimable` | mitigate |
| S6 | Stolen travel SSD exposes footage | Theft | Privacy breach | 2 | ? | — | LUKS (D6) | `vm:` LUKS setup | mitigate |

## Storage, replication, years later

| # | Failure | Cause | Effect | Sev | Lik | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|
| A1 | Bit rot in a rarely read file | Media decay | Silent corruption | 5 | ? | Scheduled fixity + `zpool scrub` | Repair from another verified copy; journaled | `sim: bit flip in an archived original` | mitigate |
| A2 | ZFS pool lost | Multiple disk failure, admin error | All home copies gone | 5 | ? | Pool health alerts | Replica + offline disk (`Archived`); restore drills | `sim: restore drill`; `real:` full restore | mitigate |
| A3 | Replica silently stale | zrepl stopped, network | Protection overstated | 4 | ? | Verifier timestamps; levels drop | Copies count only when verified recently | `sim: replica stale` | mitigate |
| A4 | Whole home lost (fire, theft) | Disaster | NAS + replica gone | 5 | ? | `Archived` coverage shown | Offline disk outside the house (D2); rotation reminders | `sim: restore drill from offline disk` | mitigate |
| A5 | Ransomware via client credentials | Compromised laptop | Originals encrypted/deleted | 5 | ? | Rejected writes logged | Append-only credentials (Inv. 10); snapshots + holds; offline disk | `sim: agent credentials try delete/overwrite` | mitigate |
| A6 | Admin mistake deletes footage | Human | Loss | 5 | ? | Tombstone events | `numcopies` check, reversible until snapshot expiry | `sim: admin delete below numcopies` | mitigate |
| A7 | Hash list itself corrupt | Same bit rot | Verification impossible or misleading | 3 | ? | Signed list; MHL + journal as second source | Hash list exported to every location, signed | `unit:` signature check; `sim:` corrupt list | mitigate |
| A8 | Offline disk not rotated for months | Forgetting | `Archived` silently old | 3 | ? | "last verified N days ago" | Reminder after 30 days (D2) | `sim:` rotation tracking | mitigate |
| A9 | Format no longer decodes in 10 years | Codec decay (AVCHD, …) | Footage unusable | 4 | ? | Yearly decode health-check sample | Codec watch (§Ongoing operations) | `real:` yearly check | mitigate |
| A10 | Immutability guard removed silently | Admin sets `readonly=off`, `chattr -i` | Originals become writable | 3 | ? (0.8: `readonly` is reversible) | Scan for writable/modified originals | Snapshot + hold as the real guarantee; scan alerts | `sim: symlink/writable-original scan` | mitigate |

## Catalog, journal, metadata

| # | Failure | Cause | Effect | Sev | Lik | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|
| J1 | Catalog lost or corrupt | Disk, bug | Library unusable | 3 | ? | SQLite integrity check | Rebuild from archive (Inv. 5) | `sim: delete catalog → rebuild-catalog` | mitigate |
| J2 | User decisions lost with the catalog | Decisions only in SQLite | Shoot names, clock periods gone | 3 | ? | — | Every decision in the journal first | `sim:` rebuild includes decisions | mitigate |
| J3 | Journal tail truncated or chain broken | Crash, tamper | Silent history loss | 4 | ? | Hash chain verification | Fsync before ack; replay refuses broken chains loudly | `sim: truncate journal tail / break a chain link` | mitigate |
| J4 | Parser crash on corrupt media | Malformed files | Worker down, ingest blocked | 2 | ? | Worker exit, quarantine | Isolation, quarantine; fuzzing | `fuzz:` parsers; `sim: truncated/corrupt media` | mitigate |
| J5 | Native metadata parser misses fields | Library gaps | Wrong/missing times or technical data | 3 | ? (0.9) | Oracle matrix | Targeted parsers; documented gaps | `oracle:` 0.9 matrix in CI | mitigate |
| J6 | Immich rewrites or moves files | Immich features | Originals altered | 5 | ? (0.8) | Read-only export; fixity | Originals exported read-only; API adapter (D3) | `sim: Immich shows corrected dates`; fixity | mitigate |

## Existing archive (J0)

| # | Failure | Cause | Effect | Sev | Lik | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|
| L1 | Legacy file duplicated under a new name | Earlier manual copies | Duplicates in the library | 2 | ? (0.3 stats) | Content hash | Duplicates become provenance, not assets | `sim:` legacy tree; reconciliation | mitigate |
| L2 | Legacy timestamps rewritten by old copies | Copy tools without `-p` | Misdated assets | 3 | ? (0.3: shared mtimes) | Many files share one mtime | Metadata > filename > folder > mtime; flag rewritten mtimes | `unit:` time-source ranking; `sim:` legacy tree | mitigate |
| L3 | A source file is missed by the import | Walk error, permissions | Silent loss when the source is deleted | 5 | ? | Exact reconciliation vs Phase 0 listing | Delete offered only at `SafeToFormat`, admin only | `oracle:` reconciliation; `sim:` interrupted import | mitigate |
| L4 | Derivative mistaken for the original (or merged) | Transcodes with same name | Wrong file kept | 3 | ? | Same name/duration, different hash | Reported, never merged | `sim:` derivatives reported | mitigate |
| L5 | Source changes during inventory | Live writes | Listing does not match any state | 3 | ? | Snapshot root required; changed-during-read check | `vidlib-fixtures inventory` refuses live roots by default | `int: inventory` tests | mitigate (done for Phase 0) |

## Edit and render

| # | Failure | Cause | Effect | Sev | Lik | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|
| E1 | VFR source conformed wrong | Phones, action cams | Render out of sync with the edit | 3 | ? (0.5, 0.11) | Timebase rule check | Declared constant timebase or rejection | `sim:` VFR with/without rule | mitigate |
| E2 | Proxy mapped to the wrong original | Name-based relinking | Wrong footage in the render | 3 | ? | Embedded asset ID; manifest | Resolution by ID; ambiguous refs rejected | `sim:` non-vidlib/ambiguous reference | mitigate |
| E3 | Partial render appears in the library | Worker killed | Broken asset | 2 | ? | Scratch → atomic move | Only complete renders sealed | `sim:` render worker killed | mitigate |

## Open questions for the evidence

- C4/C6: what does each device's reformat do (0.1 before/after images)?
- C5: chapter limits and naming per device (0.5).
- C7/C8: size and drift of real clock offsets (0.2).
- L1/L2: duplicate share and rewritten-mtime clusters in the archive (0.3 `stats`).
- A10/J6: immutability and Immich behaviour on the real pool and Immich version (0.8).
