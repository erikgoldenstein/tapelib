# Failure-mode analysis (FMEA)

Every way footage can be **lost, corrupted, misdated, misattributed, duplicated, exposed or made
unfindable**, from capture to year 10, and every way tapelib's own claims can be wrong (PLAN.md
§Phase 0D). This table drives the spec (`docs/spec.md`, Phase 1) and the test suite: every row
names its detection, its mitigation and the test that proves it.

**Status (2026-12-05):** derived from first principles (method below), scored, and **every row
has a decision with its reason**. Likelihoods rest on the stated assumptions until the Phase 0
evidence replaces them; the synthetic corpus and optional card listings (0.1), the incident
history (0.4) and the probes (0.8)
revise rows through the **decision log** at the end — rows are never silently edited.

## Method

A failure mode is *something at stake* × *where it can happen* × *why*. Enumerating all three
axes and checking every combination finds failures a seed list misses.

**What is at stake** (properties of each piece of footage):

| Property | Means | Example failure |
|---|---|---|
| Existence | At least one readable copy exists | card formatted too early |
| Integrity | The bytes are the bytes the camera wrote | silent bit flip |
| Time | The capture time is known, with its confidence | camera clock in the wrong zone |
| Provenance | Which device, card, source and path it came from | two cameras, same file names |
| Findability | It can be found, once, in the right shoot | duplicate imports, wrong shoot |
| Confidentiality | Only the intended people can see it | travel SSD stolen |
| Usability | It still decodes and edits correctly | codec no longer supported |
| **Truthful status** | What tapelib *says* (verified, safe to format, archived) is true | a bug marks a copy verified |

The last property is the custody layer's own: a false "safe to format" is how a careful user
loses footage, so tapelib's claims are failure modes of their own.

**Where** — the life cycle: capture → card → ingest read → transfer and write → seal → travel
and sync → storage at rest → replication and offline copies → access (shares, Immich) → catalog
and journal → existing-archive import (J0) → edit and render → operation over years.

**Why** — cause classes: **H** hardware and media · **B** a bug in tapelib · **X** external
software (OS, filesystem, camera firmware, Immich, editors) · **U** human error · **E**
environment and disaster · **A** adversary · **T** time (obsolescence, forgotten knowledge).

The coverage matrix (after the tables) shows each stage × property cell with its rows, and why
the empty cells are empty.

### Scores

- **Severity (S):** 5 footage lost for good · 4 lost unless an operator restores it, or a
  guarantee silently broken · 3 misdated, misattributed, duplicated or unfindable · 2 a
  guarantee weaker than shown, or recoverable inconvenience · 1 cosmetic.
- **Likelihood (L)** over the archive's life, *before* tapelib's mitigation: 5 monthly or more ·
  4 about yearly · 3 a few times in ten years · 2 possible, under 10 % in ten years · 1 freak.
- **Detection (D)** *with* tapelib's mitigation in place: 1 immediate and automatic · 2 by a
  scheduled check · 3 only by a heuristic or if someone looks · 4 likely unnoticed until harm ·
  5 undetectable.
- **Priority** = S × L. **Rules:** priority ≥ 15, or S = 5 with D ≥ 3, needs a Phase 1
  simulation test (Gate 1); D ≥ 4 with S ≥ 4 is not acceptable as is for a failure inside tapelib's reach — detection
  must improve or the decision must be *escalate*; outside its reach (C15, C16) it is
  *accept* with the reason stated.

**Assumptions behind L** (replace with evidence): one household; 3–6 capture devices; 50–150
card ingests a year; an archive of 5–30 TB; 10-year horizon; consumer hardware (laptop without
ECC; NAS RAM type unknown); one admin, the user. Disk failure: about 1.5 % per drive and year
(Backblaze 2024: 1.57 %, `docs/prior-art.md`).

**Decisions:** *mitigate* (with a named test) · *accept* (with the reason the residual risk is
tolerable) · *escalate* (the user must decide). Test IDs: `sim:` simulation scenario (PLAN.md
§Simulation test suite), `prop:` property test, `unit:`/`int:` crate tests, `fuzz:`, `vm:`
NixOS VM test, `oracle:` external check, `real:` Phase R check, `runbook:` documented procedure.

## Capture and card

| # | Failure | Cause | Effect | S | L | D | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|---|
| C1 | Card read returns wrong bytes once | H: flaky reader, contacts, controller | Corrupt original archived as good | 5 | 3 | 1 | Source re-read hash ≠ copy hash (needs T11); camera checksums | Independent source re-read (Inv. 2); retry, another reader | `sim: bad read injected on the source`; `vm:` dm-flakey under card | mitigate |
| C2 | Reader drops off mid-copy | H: USB reset, power, cable | Partial ingest | 4 | 4 | 1 | Short read, EIO, removal event | Resume from verified offsets; nothing counts before verified | `sim: card yanked mid-copy` | mitigate |
| C3 | Card pulled by the user before the end | U: impatience | Partial ingest believed complete | 4 | 4 | 1 | Removal before `Sealed` | Notify only at protection levels; "not safe" shown loudly | `sim: card yanked mid-copy` | mitigate |
| C4 | Reformatted card reuses file names (C0001.MP4 again) | X: camera counters reset | Overwrite, or a metadata rule says "already there" and the new clip is skipped, then formatted away | 5 | 5 | 1 | Identity by content hash only | Content IDs (Inv. 4); per-ingest directories; "already in library" only by hash | `sim: reformatted card with recycled names` | mitigate |
| C5 | Clip chaptered across files or cards | X: 4 GB FAT limit, card full | Clip incomplete or split | 3 | 4 | 3 | Device-profile chapter rules | `Clip` groups chapters; missing chapter reported | `sim:` multi-card chapter scenario (to add) | mitigate |
| C6 | Two devices write identical names | X: same model, defaults | Wrong device attribution | 3 | 4 | 1 | Content IDs; device identity from card/metadata | Paths are provenance only | `sim: two devices with identical names` | mitigate |
| C7 | Camera clock wrong, wrong zone, DST, battery reset | U/X | Misdated, wrong shoots | 3 | 5 | 3 | QR clock measurement; jumps vs ingest time | Clock periods with offset and drift; confidence; regroup on change | `sim: clock period change`; `oracle:` NTP-clock photos | mitigate |
| C8 | FAT mtime without zone used as capture time | X | Off by the zone offset | 3 | 4 | 2 | Time source recorded with confidence | Metadata first; zone from the clock period | `unit:` time-source ranking | mitigate |
| C9 | Card physically failing | H: wear, damage | Files unreadable | 5 | 3 | 1 | Retries; EIO per file | Report per file; never `SafeToFormat` while a file failed; offer a card image | `sim: dm-error under card` | mitigate |
| C10 | Card formatted before copies are verified | U: misread notification, override | Footage lost | 5 | 3 | 2 | `SafeToFormat` computed (Inv. 9) | Override journaled, warned until copies exist | `prop:` no false protection level | mitigate |
| C11 | Card returns 0-byte or truncated files | X/U: not ejected, crash while recording [prior-art: OffShoot] | Broken clip archived as complete | 4 | 3 | 2 | 0-byte, zero runs, size vs duration, container parse | Flag per file in the report; never `SafeToFormat` silently with them | `sim:` 0-byte and truncated files (to add) | mitigate |
| C12 | Counterfeit card reports more capacity than it has | H/A: fake cards | Recording overwrites earlier footage on the card, unseen until read | 5 | 2 | 3 | Container parse fails; zero or repeated blocks; card capacity vs model | Report damaged files; runbook: test new cards with `f3` before use | `sim:` fake-capacity card image (to add); `runbook:` new card | mitigate |
| C13 | Files outside the media folders are not copied (sidecars, XML, hidden, camera proxies) | B: filtering by type or folder | Metadata or clip parts lost when the card is formatted | 4 | 4 | 1 | Card tree vs ingest tree, file by file | Copy the whole card tree byte for byte, no filters; ignored nothing | `oracle:` `b3sum` of the card image tree = ingest tree | mitigate |
| C14 | Card-level index rewritten between ingests (`MEDIAPRO.XML`) | X [prior-art: Hedge] | Same name, new content; collision or stale index | 2 | 4 | 1 | Content IDs | Per-ingest directories keep each version | `sim:` re-ingest after more recording | mitigate |
| C15 | Card lost or destroyed before ingest | U/E | Footage lost | 5 | 3 | 5 | — | Outside tapelib; J2 makes ingesting on the go easy; runbook advice | — | **accept**: tapelib cannot see a card it never read; the mitigation is ingesting soon, which J1/J2 make cheap |
| C16 | Footage deleted in camera before ingest | U | Lost by intent or mistake | 3 | 3 | 5 | — | — | — | **accept**: the camera is outside custody; tapelib starts at the card read |

## Ingest, transfer and seal

| # | Failure | Cause | Effect | S | L | D | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|---|
| T1 | Destination silently corrupts a write | H: RAM, disk, controller | Corrupt archived copy | 5 | 3 | 1 | Receiving store re-hashes independently (needs T11) | Verify before counting; ZFS checksums; fixity | `sim: dm-flakey under archive` | mitigate |
| T2 | ENOSPC during ingest | E | Partial ingest | 3 | 4 | 1 | Free-space precheck; write errors | Precheck; clean `Failed{resumable}` | `sim: ENOSPC on server and travel store` | mitigate |
| T3 | Power loss mid-seal | E | Half-sealed ingest that looks complete | 5 | 3 | 1 | `SEALED` last, after fsyncs; journal | Durability protocol (1.4); resume or roll back | `sim: power cut at every failpoint` | mitigate |
| T4 | SMB write reported but not durable | X: server cache, async mount | Copy counted that is not on disk | 5 | 3 | 2 | Read-back after close; capability probe | SMB backend declares reduced guarantees | `sim: Samba restart mid-write` | mitigate |
| T5 | Kill -9 / crash anywhere | B/X: bug, OOM | Inconsistent state | 4 | 4 | 1 | Startup recovery scan | One transaction + journal entry per transition | `sim: failpoint matrix` | mitigate |
| T6 | Same card ingested twice | U | Duplicates | 2 | 5 | 1 | Content IDs | Zero new assets on re-ingest | `sim: re-ingest same card` | mitigate |
| T7 | A bug marks an unverified copy as verified | B | False `SafeToFormat` → loss | 5 | 3 | 3 | Levels computed from verification events; external checks | Typestate; property tests; `ascmhl-debug verify` / `b3sum -c` at every gate | `prop:` level sequences; `oracle:` at gates | mitigate |
| T8 | Staging cleaned while still needed | B/U | Lost mid-ingest | 4 | 2 | 2 | Staging tied to journal state | Never exported; cleaned only after `Sealed` | `sim:` failpoint matrix | mitigate |
| T9 | "Verified" means size/mtime only | B/X [prior-art: OffShoot default, Offload Manager option] | False confidence, card formatted | 5 | 2 | 1 | Levels list the evidence they rest on | Levels need byte hashes from independent reads of every copy; no size-only mode exists | `prop:` levels only from hash events | mitigate |
| T10 | A hash taken from an existing manifest counted as verified | B [prior-art: OffShoot MHL reuse] | Source corruption unnoticed | 4 | 3 | 2 | Manifest hashes are *claimed* | Only hashes tapelib read count; claimed vs read compared | `sim:` J0 import of a folder whose MHL disagrees | mitigate |
| T11 | The "independent" re-read is served from cache, not the medium | X: OS page cache, ZFS ARC | Verification compares RAM with RAM; a bad read or write passes | 5 | 5 | 1 | Uncached re-reads (D would be 4–5 without the mitigation: cache hits look like successful verifies) | Verify reads bypass caches (`O_DIRECT` or evict and check with `mincore`; card read via the block device); destination read-back after eviction, or on the receiving machine | `int:` verify reads are uncached; `vm:` corruption injected below the cache must fail the verify | mitigate — **top priority** (25) |
| T12 | Paths that cannot coexist on the target (case-only differences, Unicode normalization, invalid names, length) | X: case-insensitive SMB/exFAT/APFS | Two files collapse into one: silent loss | 5 | 2 | 1 | Preflight: case-folded and normalized path collisions (inventory `stats` already reports them) | Paths kept as bytes; target capabilities declared; refuse before copying | `sim:` source with `A.WAV` and `a.wav` to a case-insensitive target | mitigate |
| T13 | Agent or server clock wrong | X: no NTP, dead RTC | Wrong ingest-time bounds and journal times | 3 | 3 | 2 | NTP sync state checked and journaled | Upper bounds only from a synced clock | `sim:` unsynced server clock | mitigate |
| T14 | Faulty RAM corrupts a buffer between read and write | H: non-ECC laptop | Corrupt copy | 5 | 2 | 1 | The receiving machine re-reads and re-hashes (different RAM) | Inv. 2 with T11; ECC recommended for the NAS | covered by `sim: dm-flakey under archive` | mitigate |
| T15 | Server answers "already have it" for content it does not hold verified (catalog stale, copy damaged, ingest not sealed) | B/X | The card file is not sent; the card is formatted; content lost | 5 | 2 | 1 | Have-list answered from verification events, not the catalog | Only sealed and recently verified contents count as "have"; `SafeToFormat` per content from those events (D1) | `sim:` have-list with a damaged server copy → file is sent | mitigate |
| T16 | A crash mid-seal leaves an unsealed ingest folder inside `originals`, visible on the read-only share until the server restarts | B/X/E | Someone copies or deletes the card trusting a partial folder | 3 | 2 | 3 | Folder without `SEALED`; restart rolls back or completes (S2.3) | Seal into `originals/.sealing/` (same dataset, vetoed in Samba) and rename into place (ADR 0012) | `int: layout::a_crash_before_the_marker_leaves_an_unsealed_folder_until_restart` (characterizes today's window) | mitigate (rename: to do) |

## Travel and sync

| # | Failure | Cause | Effect | S | L | D | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|---|
| S1 | Laptop and SSD lost or stolen together | U/A: same bag | All travel copies gone | 5 | 2 | 1 | — | `TravelSafe` ≠ `SafeToFormat`; cards kept until home; optional third copy; advice to carry cards separately | `prop:` levels | **mitigate + accept residual**: while cards are kept the loss is limited to the cards in the same bag; a third copy elsewhere is the user's choice |
| S2 | SSD unplugged during travel ingest | U/H | Travel copy incomplete | 3 | 3 | 1 | Write/flush errors, removal | Not travel-safe until verified; resume | `sim: SSD unplugged` | mitigate |
| S3 | Sync never finishes | E: bad networks | Travel copies are the only copies for long | 4 | 3 | 1 | Backlog metric and UI | Prioritized, resumable sync | `sim: tunnel drops mid-sync` | mitigate |
| S4 | Tunnel drops or laptop sleeps mid-sync | E | Torn or duplicate uploads | 3 | 4 | 1 | Byte-offset resume with hashes | Upload by content ID; server re-hash | `sim: laptop sleeps repeatedly` | mitigate |
| S5 | Travel store reclaimed before the home copy is verified | B | Loss | 5 | 2 | 2 | Level check before reclaim | Reclaim only at `SafeToFormat` at home | `sim: travel store reclaimable` | mitigate |
| S6 | Stolen travel SSD exposes footage | A | Privacy breach | 2 | 2 | 5 | — | Encrypted travel store: gocryptfs vault by default (D6); file count and sizes stay visible (accepted) | `vm:` vault setup and unlock from the keyring | mitigate |
| S7 | Travel SSD key unavailable on the road (laptop broken) | H/U | Travel copy unreadable until home | 2 | 2 | 1 | Unlock fails | Recovery passphrase reachable from the phone (D6) | `runbook:` unlock on another machine | **accept**: the data is inaccessible, not lost, and the cards are kept until `SafeToFormat` |
| S8 | Travel drive unplugged mid-write damages the filesystem beyond the file being written (exFAT has no journal) | U/H | Earlier travel copies unreadable | 4 | 3 | 1 | Travel store re-verified on every reconnect | ext4 recommended for Linux-only drives; no travel copy counts before read-back (D6) | `sim:` SSD unplugged with exFAT under the vault | mitigate |

## Storage, replication, years later

| # | Failure | Cause | Effect | S | L | D | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|---|
| A1 | Bit rot in a rarely read file | H | Silent corruption | 5 | 3 | 2 | Fixity pass + `zpool scrub` | Repair from another verified copy; journaled | `sim: bit flip in an archived original` | mitigate |
| A2 | ZFS pool lost | H/U: several disks, admin error | All home copies gone | 5 | 2 | 1 | Pool health alerts | Replica + offline disk (`Archived`); restore drills | `sim: restore drill`; `real:` full restore | mitigate |
| A3 | Replica silently stale | X: zrepl stopped, network | Protection overstated | 4 | 4 | 2 | Verifier timestamps; levels drop | Copies count only while recently verified | `sim: replica stale` | mitigate |
| A4 | Whole home lost (fire, theft, flood) | E/A | NAS and replica gone | 5 | 2 | 1 | `Archived` coverage shown | Offline disk outside the house (D2); rotation reminders | `sim: restore drill from offline disk` | mitigate |
| A5 | Ransomware via client credentials | A | Originals encrypted or deleted | 5 | 2 | 1 | Rejected writes logged | Append-only credentials (Inv. 10); snapshots + holds; offline disk | `sim: agent credentials try delete/overwrite` | mitigate |
| A6 | Admin mistake deletes footage | U | Loss | 5 | 3 | 1 | Tombstone events | `numcopies` check; reversible until snapshot expiry | `sim: admin delete below numcopies` | mitigate |
| A7 | Hash list itself corrupt | H | Verification impossible or misleading | 3 | 2 | 1 | Signature; MHL + journal as second source | Hash list exported to every location, signed | `unit:` signature; `sim:` corrupt list | mitigate |
| A8 | Offline disk not rotated for months | U | `Archived` silently old | 3 | 4 | 1 | "last verified N days ago" | Reminder after 30 days (D2) | `sim:` rotation tracking | mitigate |
| A9 | Format no longer decodes in 10 years | T: codec decay (AVCHD, …) | Footage unusable | 4 | 3 | 2 | Yearly decode health check | Codec watch (§Ongoing operations) | `real:` yearly check | mitigate |
| A10 | Immutability guard removed silently | U/A: `readonly=off`, `chattr -i` | Originals writable | 3 | 2 | 2 | Scan for writable or modified originals | Snapshot + hold as the real guarantee | `sim: symlink/writable-original scan` | mitigate |
| A11 | Replication carries a deletion or corruption to the replica | X/U/A: push replication mirrors a destroyed dataset | Both home copies gone | 5 | 2 | 2 | Replica verifier; snapshot counts | Replica **pulls** and keeps its own snapshot retention and holds; the NAS has no delete rights on it | `sim:` source dataset destroyed → replica keeps its snapshots | mitigate |
| A12 | Pool full forces snapshot deletion | U/E | Reversibility and history gone; ingest stops | 4 | 3 | 1 | Capacity forecast, alert at 80 % | Snapshot space reserved; forecast from ingest history | `sim:` pool at 80 % and 95 % | mitigate |
| A13 | Encryption or signing keys lost | U | Offline disk, travel SSD or hash-list signatures unusable | 5 | 2 | 2 | Restore drill with the escrowed key, not a cached one | Key escrow runbook (paper + password manager) | `runbook:` key escrow; `real:` drill | mitigate |
| A14 | Knowledge lost: tapelib unmaintained, admin unavailable | T | Archive not restorable by others | 4 | 3 | 3 | Yearly drill *without* tapelib | Plain files + `b3sum` + ASC MHL (Inv. 7, 11); runbooks | `real:` yearly restore with standard tools only | mitigate |
| A15 | Offline disk degrades or is unreadable elsewhere | H/X: disk aging, filesystem choice | `Archived` copy useless when needed | 4 | 3 | 2 | Full read-back at every rotation | Verify on rotation; filesystem and encryption documented (D2, D6) | `sim:` offline disk with a bad sector | mitigate |
| A16 | A copy is changed by a legitimate write path (bug, admin, app before shares were read-only) — ZFS checksums the new bytes, scrub stays clean | B/U/X | Silent loss of the original content on that copy | 5 | 2 | 1 | Daily seal check: held seal snapshot, `zfs diff` empty (D5); fixity against the ingest hash | Repair from another copy | `sim:` file rewritten in `originals` after seal → seal check fails | mitigate |
| A17 | Replication tool (syncoid) misconfigured: push with delete rights, or retention pruning the replica faster than intended | U | A11 risk returns; replica history shorter than believed | 4 | 3 | 2 | Verifier checks replica snapshot ages against its declared retention | Pull from the replica recommended (D2); warning on short history | `sim:` replica snapshots pruned early | mitigate |
| A18 | A partial restore or copy takes an ingest folder without the earlier ingests holding its deduplicated bytes | U: selective restore, hand copy | Card restored incomplete; believed complete | 3 | 2 | 2 | Manifest names every holder; rebuild reports each missing file; whole-archive `b3sum -c` fails | References are one level deep to a sealed holder, so the closure is the manifest's `stored` set; restore runbook copies it | `int: layout::every_dedup_reference_is_one_level_deep_to_a_sealed_holder`; `oracle: exit-test` step 4 | mitigate |
| A19 | A successor finds the archive but no map: opaque folder names, no README | T | Restore delayed or done wrong (A14) | 3 | 3 | 3 | Exit test without tapelib | `README.txt` at the root with layout version and restore recipe (ADR 0012) | `oracle: exit-test` (checks README presence: absent today) | mitigate (README: to do) |

## Access, shares and Immich

| # | Failure | Cause | Effect | S | L | D | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|---|
| X1 | A client app writes into originals through a share (metadata writers, `._` files) | X | Originals altered | 4 | 4 | 1 | Writes refused; fixity | Shares and NFS exports read-only on the server, ZFS `readonly` | `vm:` write through SMB/NFS refused | mitigate |
| X2 | A view is mistaken for a copy (backed up, or "duplicates" deleted through it) | U | False sense of safety | 3 | 3 | 3 | — | Views read-only and labelled; never counted as copies | `sim:` delete through a view refused | mitigate |
| X3 | Footage visible to the wrong people (open share, public link) | U/A | Privacy breach | 2 | 3 | 3 | Share inventory in the status page | Authelia; per-share ACLs; no anonymous shares | `vm:` anonymous access refused | mitigate |
| J6 | Immich rewrites or moves files | X | Originals altered | 5 | 3 | 1 | Read-only export; fixity | Originals exported read-only; `immich.dates` never writes files, only dates through the API in push mode (D3) | `sim: Immich shows corrected dates`; fixity | mitigate |

## Catalog, journal, metadata

| # | Failure | Cause | Effect | S | L | D | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|---|
| J1 | Catalog lost or corrupt | H/B | Library unusable | 3 | 3 | 1 | SQLite integrity check | Rebuild from archive (Inv. 5) | `sim: delete catalog → rebuild-catalog` | mitigate |
| J2 | User decisions lost with the catalog | B | Names, clock periods gone | 3 | 3 | 1 | Rebuild comparison | Every decision in the journal first | `sim:` rebuild includes decisions | mitigate |
| J3 | Journal tail truncated or chain broken | H/A | Silent history loss | 4 | 2 | 1 | Hash-chain verification | Fsync before ack; replay refuses broken chains | `sim: truncate journal tail / break a chain link` | mitigate |
| J4 | Parser crash on corrupt media | X | Worker down, ingest blocked | 2 | 4 | 1 | Worker exit, quarantine | Isolation; quarantine; fuzzing | `fuzz:` parsers; `sim: truncated/corrupt media` | mitigate |
| J5 | Native metadata parser misses or misreads fields | X/B | Wrong or missing times, technical data | 3 | 4 | 2 | Oracle matrix (0.9) | Own targeted parsers; optional external exiv2; documented gaps | `oracle:` 0.9 matrix in CI | mitigate |
| J7 | Catalog shows more than the journal supports (projection bug) | B | Protection shown that does not exist | 4 | 3 | 2 | Periodic rebuild and diff | Levels always recomputed from events; rebuild-diff scheduled | `sim:` rebuild equals the live catalog | mitigate |
| J8 | Time-zone rules change (tzdata) | X | Corrected times shift retroactively | 2 | 3 | 3 | Stored offsets vs recomputed | Store the offset used with each correction; recompute only explicitly | `unit:` correction keeps its offset | mitigate |
| J9 | Card attributed to the wrong device | U/X: identical cameras | Wrong clock period, wrong shoot | 3 | 3 | 3 | Camera serial in metadata vs the chosen device | Device identity from serial where present; the prompt shows the evidence | `sim:` two identical cameras | mitigate |
| J10 | Immich and tapelib show different dates for the same clip | X/U: by design in `immich.dates = independent` | User searches the wrong date in one of them | 2 | 4 | 1 | tapelib reads Immich dates and lists differences | Difference shown in tapelib; push or pull mode available (D3) | `sim:` Immich date edited → difference shown, nothing overwritten | **accept**: the user chose independent dates; differences are shown, not hidden |
| J11 | A sidecar is attached to the wrong clip (recycled names after a format; sidecar not re-copied because its bytes were already archived) | B | Wrong metadata (time, frame rate, colour settings) applied to a clip | 3 | 4 | 2 | Grouping re-run and diffed against the manifests | Clips grouped within one ingest manifest only, keyed by the primary's content ID; manifests list every file including known ones (PLAN §What belongs together) | `sim:` testkit `photo-video-recycled` 1-asis then 3-recorded: each pair stays with its own clip | mitigate |
| J12 | A foreign or stale marker is read (someone else's code, a screenshot of an old one, a code visible in the background) | U/A | Wrong clock offset, location or project applied to many clips | 3 | 3 | 2 | Plausibility: offsets within a clock session must agree; marker time vs ingest-time bounds | Marker ID + optional household signature; payload checksums; proposals are journaled decisions and reversible; raw times never replaced | `sim:` testkit take showing a foreign and a stale marker → rejected or flagged | mitigate |
| J13 | A proposal is applied to the wrong scope (clock session boundary wrong, location carried past a move) | B | Misdated or mislocated clips | 3 | 3 | 3 | Evidence shown per value; conflicts with file metadata shown | Explicit, bounded scopes (session, time window); default policy `suggest`; precedence rule keeps every candidate | `sim:` two clock sessions with one marker each; location window ends at the next marker | mitigate |

## Existing archive (J0)

| # | Failure | Cause | Effect | S | L | D | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|---|
| L1 | Legacy file duplicated under a new name | U: earlier copies | Duplicates | 2 | 5 | 1 | Content hash | Duplicates become provenance, not assets | `sim:` legacy tree; reconciliation | mitigate |
| L2 | Legacy timestamps rewritten by old copies | X: copy tools without `-p` | Misdated | 3 | 4 | 3 | Shared mtimes; birth time vs mtime (inventory) | Metadata > filename > folder > mtime; flag rewritten mtimes | `unit:` time-source ranking; `sim:` legacy tree | mitigate |
| L3 | A source file is missed by the import | B/X: walk error, permissions | Silent loss when the source is deleted | 5 | 3 | 1 | Exact reconciliation against the Phase 0 inventory; walk accounting | Delete offered only at `SafeToFormat`, admin only | `oracle:` reconciliation; `sim:` interrupted import | mitigate |
| L4 | Derivative mistaken for the original | U: transcodes with the same name | Wrong file kept | 3 | 3 | 3 | Same name or duration, different hash | Reported, never merged | `sim:` derivatives reported | mitigate |
| L5 | Source changes during inventory | X: live writes | Listing matches no state | 3 | 3 | 1 | Snapshot root; changed-during-read check | Inventory refuses live roots by default | `int: inventory` tests | mitigate (done) |
| L6 | Old drive fails during inventory or import | H | Partial listing; data lost | 4 | 3 | 1 | Read errors per file | Image a failing drive with `ddrescue` first, inventory the image | `runbook:` old drive; `sim:` dm-error under a source | mitigate |
| L7 | Legacy files already damaged, with no reference | H/X: years of copies | Broken footage archived as is | 3 | 4 | 3 | Zero runs (inventory); container parse; decode sample | Reported per file; nothing can restore them | `int:` inventory zero-block measure | **mitigate + accept residual**: damage before tapelib cannot be undone, only shown |
| L8 | Same content in several sources with conflicting provenance or times | U | Wrong time or origin chosen | 2 | 4 | 1 | Content hash across inventories | All provenance kept; time by source ranking | `sim:` two sources, one content | mitigate |
| L9 | A diverging copy is taken for the original (same name and size, different content) | H/U: corrupt or partial copy | Bad copy imported, good one deleted | 5 | 3 | 1 | Inventory `stats` across sources: same name + size, different hash | Each group reviewed before any source deletion; both contents imported | `int:` stats diverging copies; `sim:` two drives with a corrupt copy | mitigate |
| L10 | A legacy source is deleted while its content exists nowhere else | U | Loss | 5 | 3 | 1 | Single-copy report across inventories | "May delete" only at `SafeToFormat`, per source; single-copy content listed first | `sim:` source deletion offered too early is refused | mitigate |

## Edit and render

| # | Failure | Cause | Effect | S | L | D | Detection | Mitigation | Test | Decision |
|---|---|---|---|---|---|---|---|---|---|---|
| E1 | VFR source conformed wrong | X: phones, action cams | Render out of sync | 3 | 4 | 1 | Frame-numbered verify (0.11: time-based) | Time-based conform; reference renderer | `sim:` VFR with and without rule | mitigate |
| E2 | Proxy mapped to the wrong original | X: name-based relinking | Wrong footage in the render | 3 | 3 | 1 | Embedded asset ID; manifest | Resolution by ID; ambiguous references refused | `sim:` non-tapelib and ambiguous reference | mitigate |
| E3 | Partial render appears in the library | B/X: worker killed | Broken asset | 2 | 3 | 1 | Scratch → atomic move | Only complete renders sealed | `sim:` render worker killed | mitigate |
| E4 | Editor stores geometry in source pixels; conform to larger originals shifts the picture | X [0.11: FilmCraft Motion anchor] | Render framed wrongly | 2 | 4 | 1 | Frame-numbered verify in several layouts | Adapter rescales by original ÷ proxy size | `int:` filmcraft-roundtrip (70/70 after rescale) | mitigate |
| E5 | Proxy and original differ in duration or frame count | B/X | Edit points drift on conform | 3 | 3 | 1 | Proxy contract check at proxy creation | Contract enforced; mismatching proxies rejected | `sim:` proxy with a dropped frame | mitigate |

## Coverage matrix

Rows per stage × property. An empty cell is explained below the table.

| Stage | Existence | Integrity | Time | Provenance | Findability | Confidentiality | Usability | Truthful status |
|---|---|---|---|---|---|---|---|---|
| Capture, card | C3 C9 C10 C12 C13 C15 C16 | C1 C11 C12 | C7 C8 | C4 C6 C14 | C5 | (a) | C11 | C10 |
| Ingest, transfer, seal | C2 T2 T3 T8 T12 T15 | T1 T4 T11 T14 | T13 | T12 | T6 | — (b) | — | T7 T9 T10 T11 |
| Travel, sync | S1 S2 S5 S8 | S4 | — (c) | — (c) | — | S6 | S7 | S3 |
| Storage, replication | A2 A4 A5 A6 A11 A12 A13 A17 | A1 A15 A16 | — (c) | — (c) | — | (d) | A9 | A3 A7 A8 A10 |
| Access, Immich | — | X1 J6 | — | — | X2 | X3 | — | X2 |
| Catalog, journal | J3 | J4 | J8 J10 J12 J13 | J9 J11 | J1 J2 J10 J13 | — | J5 | J7 |
| Existing archive | L3 L6 L10 | L7 L9 | L2 | L8 | L1 L4 | — | L7 | L5 |
| Edit, render | — (e) | E2 | — | E2 | — | — | E1 E3 E4 E5 | — |
| Operation, years | A14 | — | — | — | — | — | A9 A14 | A14 |

(a) A lost card's privacy exposure is part of C15 (accepted). (b) Transfers run over WireGuard
+ mTLS; a transport-level breach is in X3's scope. (c) Times and provenance are fixed at
ingest; later stages copy bytes and journal entries, which A1/A7/J3 already cover. (d) Data at
rest at home sits behind the LAN and Authelia (X3); disk theft at home falls under A4 —
encrypting the home pool is a separate decision, not taken. (e) Renders never touch originals;
losing a render is losing derived data (Inv. 6).

## Highest priorities (Phase 1 must test these first)

| Priority | Rows |
|---|---|
| 25 | **T11** cache-served verification · **C4** recycled names (handled by design; the test must exist) |
| 16 | C2 C3 C13 T5 A3 X1 |
| 15 | C1 C7 C9 C10 T1 T3 T4 T7 A1 A6 J6 L3 L9 L10 (C15: accepted) |
| S = 5 with D ≥ 3 | T7 (a bug is not caught by the same code: external oracles at every gate) · C12 (detection is heuristic; runbook) |

The rest (≤ 12) get their tests in Phase 2 with the full simulation.

## Open questions the evidence answers

- C4/C14: what real devices' reformats do to names and index files — modelled generically by
  the synthetic corpus; an optional real card listing (0.1) confirms a device fits the traits.
- C5: chapter limits and naming per device (0.5).
- C7/C8: size and drift of real clock offsets (0.2).
- C12: whether any card in use is counterfeit (`f3` on each card, runbook).
- L1/L2/L7/L9/L10: duplicates, rewritten mtimes, damaged files, diverging and single copies
  (0.3 `stats` over all sources).
- T11: the measured effect of cache bypass on ingest time (part of the J1 time budget, 0.7).
- A10/J6/X1: immutability and Immich behaviour on the real pool and Immich version (0.8).

## Decision log

Every change to a row's scores or decision is appended here with its date, the row, old → new
and the reason or evidence. Rows are never changed without an entry.

| Date | Rows | Change | Reason |
|---|---|---|---|
| 2026-12-05 | all | Seed list (proposals) | PLAN.md seed list and design |
| 2026-12-05 | C11, T9, T10 | Added | Prior art: OffShoot broken-media detection, size-only default, MHL reuse |
| 2026-12-05 | all | Rewritten from first principles (property × stage × cause); L and D scored on stated assumptions; decisions taken, no longer proposals | User request: decide from first principles, document, keep a log |
| 2026-12-05 | C12–C16, T11–T14, S7, A11–A15, X1–X3, J7–J9, L6–L10, E4, E5 | Added | First-principles coverage check; prior art (Hedge `MEDIAPRO.XML`, metadata-based duplicate rules); 0.11 finding (FilmCraft anchor); inventory review (diverging and single copies) |
| 2026-12-05 | C4 | Effect widened: a metadata duplicate rule skipping a recycled-name clip | Prior art: OffShoot and Lightroom match by name + size + date |
| 2026-12-05 | J5 | Mitigation: own MP4/XMP parsers, optional external exiv2 | Licence decision (stay permissive) |
| 2026-12-05 | E1 | Detection: time-based frame verify | 0.11 finding: VFR conform is by time |
| 2026-12-05 | T15, S8, A16, A17, J10 | Added | Decisions revised with the user (D1 have-list, D6 vault on a normal drive, D5 seal check, D2 standard replication tools, D3 independent dates) |
| 2026-12-05 | S6, A15, J6 | Mitigation text follows D6 (gocryptfs), D2, D3 | Same |
| 2026-12-05 | A16, X1 | Detection confirmed in VMs: `zfs diff` sees a rewritten original, ignores reads; writes and deletes through the read-only share are refused | `probe-zfs-vm`, `probe-samba-vm`; `atime=off` on originals so `written@` is usable too |
| 2026-12-05 | C4, C5, C7, C11, C13, C14, T12 | Test basis: the synthetic card corpus (`tapelib-testkit`) generates each case with ground truth; real card images optional | User: vendor- and format-agnostic testing |
| 2026-12-05 | J11 | Added | User question: how files that belong together stay together across formats |
| 2026-12-05 | J12, J13 | Added | Content-analysis design (markers carrying time, location, project) |
| 2026-12-07 | T16, A18, A19 | Added | Layout assessment (`docs/layout-assessment.md`, ADR 0012): in-place seal window (store test), deduplicated restore closure (store test, exit test), no map in the archive (exit test) |
| 2026-12-07 | A14 | Test added, scores unchanged: the `exit-test` flake check rebuilds every carrier of the synthetic archive with standard tools only; detection on the real archive is still the yearly drill | Exit test passes on the synthetic corpus |
| 2026-12-07 | T12 | Note: hash-named layouts would remove case and length collisions on targets, a point for flat stores; kept per-ingest (ADR 0012), preflight stays the mitigation | Layout assessment |
| 2026-12-24 | T2, T3, T5, T12, J7 | Tests added, scores unchanged: free-space precheck in `offer_batch`, real kernel `casefold` collision test + `place` hash check, unknown `SEALED` preservation + `quarantine/` + journal replication, transactional catalog validation before journal append, duplicate-inode repair & surgical baseline | Stage 1 custody hardening (`custody_stage1.rs`) |
