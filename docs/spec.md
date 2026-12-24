# tapelib custody core — specification (Phase 1A)

Short and testable. Every rule has an ID (`S<section>.<n>`), the FMEA rows it answers and the
test that proves it. "MUST" rules are custody guarantees and are not settings. Values marked
**provisional** depend on Phase 0 evidence that is not in yet (PLAN.md §Gate 0) and are
re-checked when it arrives. Changes are logged at the end.

Terms: *carrier* = a card, drive or folder being read; *content ID* =
`blake3-s<size>-<hash>`; *location* = a place holding copies (device + failure domain);
*store* = a location tapelib writes to.

---

## 1. Invariants, refined with Phase 0 (1.1)

PLAN.md §Invariants 1–17 hold. Phase 0 sharpened them:

| ID | Rule | FMEA | Test |
|---|---|---|---|
| S1.1 | Every verification read of a source or a copy MUST come from the medium, not from a cache: `O_DIRECT` where the filesystem supports it, else eviction (`posix_fadvise(DONTNEED)` after `fsync`). Eviction, and any read on a memory, FUSE or network filesystem (where a lower layer or the server may answer from its cache), is reported as a reduced guarantee. | T11, T14 | `int: tapelib-io tests/uncached.rs`; `vm: uncached-read` (blocks overwritten below the page cache on ext4 and vfat) |
| S1.2 | Carriers are anonymous. No custody decision depends on recognising a carrier; carrier facts (volume serial, label, SD CID) are provenance only. | C4, D7 | `prop: safe_to_format depends only on manifest + verification events` |
| S1.3 | The whole carrier tree is copied byte for byte. No file is ever excluded from custody by type, name or list; host-OS files are only hidden in the library. | C13, D7 | `oracle: b3sum of the carrier tree = ingest manifest` |
| S1.4 | Paths are stored as bytes. A path set that cannot coexist on a store (case folding, normalization, reserved names, length) is refused before copying, naming the colliding paths. | T12 | `sim: edge-cases card to a case-insensitive store` |
| S1.5 | Originals datasets have `atime=off`; the daily seal check is: held seal snapshot exists, `zfs diff` empty, `written@seal` = 0, last scrub clean. | A10, A16 | `vm: probe-zfs` (done), `sim: rewrite after seal` |
| S1.6 | A hash read from a camera checksum file or an existing MHL is a *claim*; only hashes tapelib computed count, and claims are compared with them. | T10 | `sim: J0 folder with a disagreeing MHL` |

## 2. Ingest and import state machine (1.2)

One machine for card ingest, folder import and travel ingest; they differ only in source and
store.

```
Detected ─► Scanned ─► Staged ─► Verified ─► Sealed ─► (Replicated ─► Verified@location)*
   └──────────┴──────────┴──────────┴──────────┴──► Failed{reason, resumable}
```

| State | Entered when | Persisted (journal event, then catalog, in that order) |
|---|---|---|
| `Detected` | A carrier is mounted read-only (refused if it is writable) | `ingest.detected`: ingest ID, source kind, carrier facts, agent clock state (T13) |
| `Scanned` | The tree is walked; *entries walked = files + dirs + symlinks + errors* (else `Failed`) | `ingest.scanned`: walk accounting, the path-collision preflight (S1.4) |
| `Staged` | Every file was read once (uncached) and hashed; the have-list answer is known; every unknown content is in staging, fsynced | `ingest.staged`: manifest draft (path → content ID, size, mtime), which contents were sent |
| `Verified` | (a) the receiving store re-read every staged content uncached and matched; (b) the carrier was re-read uncached and every file matched its first hash; (c) camera checksums, where present, matched | `ingest.verified`, with the evidence per check |
| `Sealed` | §2.2 seal protocol complete | `seal`: ingest ID, manifest hash, MHL generation hash, snapshot name |
| `Failed` | Any check fails or a step errors | `ingest.failed`: reason, failing paths, `resumable` |

Rules:

| ID | Rule | FMEA | Test |
|---|---|---|---|
| S2.1 | Each transition validates and applies inside an open catalog transaction, appends and fsyncs one journal entry, then commits the catalog transaction; a rejected apply never enters the journal, and a failed commit opens read-only so replay catches up. | T5, J7 | `prop: replay(journal) = catalog after every step`; `int: bug2b_catalog_apply_failure_does_not_poison_journal_or_lock_archive` |
| S2.2 | **Seal protocol:** move staged contents into `originals/ingests/<time>_<ingest-id>/` (rename within the dataset), write `manifest.jsonl`, `ascmhl/` and `report.*`, fsync all files and directories, write `SEALED` last, fsync, take snapshot `seal-<ingest-id>` and hold it, then journal `seal`. | T3 | `sim: power cut at every failpoint` |
| S2.3 | **Resume:** on start, every ingest without `seal` or `failed` is resumed from its last journaled state; staging contents are re-hashed before use; a directory with `SEALED` for an open `Verified` ingest is completed (snapshot, hold, event); a directory with `SEALED` and no matching journal state is left untouched, reported, and puts the archive in read-only mode until adopted via `tape adopt-sealed`; unsealed leftovers are moved to `originals/quarantine/` on the same dataset rather than deleted. | T3, T5, T8 | `sim: kill -9 at every failpoint`; `int: bug1a`–`bug1d` |
| S2.4 | The have-list answers "have" only for contents with a `seal` event and a current verification at that store (§3.2), never from the catalog alone. Known contents are recorded in the manifest with the ingest that holds their bytes. | T15, J11 | `sim: have-list with a damaged server copy → content is sent` |
| S2.5 | A carrier removed before `Verified` leaves `Failed{resumable}`; on reinsertion the same files (by content) resume; nothing counts until verified. | C2, C3 | `sim: card yanked mid-copy` |
| S2.6 | Staging is never exported and is cleaned only after `Sealed` or an admin abort. | T8 | `sim: failpoint matrix` |
| S2.7 | Implementation: states are Rust types (typestate); a transition consumes the old state, so skipping `Verified` does not compile. | T7 | compile-fail test |

### 2.1 Protection levels (computed)

For one content: the set of *current verified copies* = locations with a verification event
for it that is current (§3.2), counted once per device.

| Level | Condition |
|---|---|
| `Ingested` | ≥ 1 current verified copy in a tapelib store |
| `TravelSafe` | ≥ `numcopies` on independent devices, none in `home` |
| `SafeToFormat` | ≥ `numcopies` on independent devices, ≥ 1 in `home` |
| `Archived` | `SafeToFormat` and ≥ 1 in a failure domain other than `home` and `travel` |

A carrier's level = the minimum level over every file in its manifest. An unreadable file makes it
`None`; a carrier with no files has nothing at risk (`Archived`). A copy whose latest
verification failed does not count, whatever came before.

| ID | Rule | FMEA | Test |
|---|---|---|---|
| S2.8 | Levels are a pure function of (manifest, verification events, locations, settings, now); never stored as truth. | T7, J7 | `prop: level never exceeds what the events support`, for random event sequences |
| S2.9 | "Format anyway" is a journaled override, shown in the report and warned about until the level is reached. | C10 | `sim: override` |

## 3. Journal (1.3)

### 3.1 Format

- Files `journal/<YYYY>/<YYYY-MM-DD>.jsonl` (UTC date of the entry), one JSON object per line,
  UTF-8, `\n`-terminated.
- Entry fields: `v` (schema version), `seq` (from 1, no gaps across files), `ts` (UTC, RFC 3339,
  nanoseconds), `actor`, `kind`, `payload` (object), `prev` (BLAKE3 hex of the previous entry's
  line bytes without the newline; 64 zeros for `seq` 1).
- Serialization is canonical: fields in the order above, no insignificant whitespace, payload
  keys in the order the writer emits them (the chain hashes bytes, so readers never re-serialize).

### 3.2 Verification currency

A verification event is *current* while `now − its time ≤ max_age(location)`. Defaults
(settings): online locations 7 days (the daily seal check and sample renew them), offline disks
the rotation reminder + 14 days.

| ID | Rule | FMEA | Test |
|---|---|---|---|
| S3.1 | An entry is acknowledged only after its line is written and the file fsynced; a new file also fsyncs its directory. | J3 | `int: journal fsync order (strace-free: a failing-fsync store)` |
| S3.2 | Replay verifies the chain (`seq` continuity, `prev` hashes) and refuses to continue past a break, naming the entry. Opening the archive verifies from the catalog's checkpoint (the last applied entry, re-checked byte for byte) or, without a usable one, from the start; the daily seal check verifies the whole chain up to the current entry and reports damage as an alarm. A catalog whose last entry is not in the journal is refused. | J3 | `unit: tampered entry, missing entry, reordered files, checkpoint mismatch, damage before checkpoint` |
| S3.3 | Recovery: a last line without `\n` or not parsable is a torn write (never acknowledged, by S3.1); it is moved to `journal/torn/<file>.<seq>` and the file truncated to the last complete line. Damage anywhere else stops the journal (read-only mode, alert). | J3, T3 | `unit: torn tail recovered`, `unit: mid-file damage refused` |
| S3.4 | Schema evolution: readers accept every past `v`; an unknown `kind` or a newer `v` puts the writer in read-only mode instead of guessing. | J1 | `unit: future entry → read-only` |
| S3.5 | `rebuild-catalog` = replay journal + read manifests; the result is identical to the live catalog after a canonical dump. | J1, J2, J7 | `sim: delete catalog → rebuild → diff empty` |

## 4. Durability protocol (1.4)

| Backend | Write a file | Capabilities declared |
|---|---|---|
| Local POSIX (ZFS, ext4, …) | write to `<name>.part` → `fsync` file → `rename` → `fsync` directory | atomic rename, durable fsync, uncached reads (S1.1), block cloning (ZFS), immutability (ZFS) |
| SMB (kernel cifs) | as above, then close, then read back uncached (S1.1) and compare the hash | atomic rename **unknown**, durable fsync **not guaranteed** (T4) |
| Travel store (gocryptfs on ext4/exFAT) | as local; on exFAT `rename` is not journaled | reduced on exFAT (S8): re-verify after every reconnect |

| ID | Rule | FMEA | Test |
|---|---|---|---|
| S4.1 | Each store runs a capability probe at start (create, fsync, rename, read back uncached, clone) and records the result; missing capabilities lower the guarantees shown and are journaled. | T4, Inv. 13 | `int: probe on tmpfs/ext4/ZFS` |
| S4.2 | No store counts a write before its read-back verification (Inv. 2). | T1, T4 | `sim: dm-flakey under archive` |

## 5. Asset model (1.5)

| Entity | Key | Holds |
|---|---|---|
| `Content` | content ID | size, BLAKE3, XXH64 (for MHL), technical metadata (derived) |
| `Ingest` | ingest ID (ULID-style, time-sortable) | source kind, carrier facts, agent, states and times |
| `Occurrence` | (ingest, path bytes) | content ID, mtime, size |
| `Clip` | primary content ID | chapters, sidecars (content IDs, with versions), grouping rule + version (PLAN §What belongs together) |
| `Location` | location ID | device, failure domain, store kind, capabilities, `max_age` |
| `Verification` | journal seq | location, content IDs or a manifest hash, method (seal check, sample, full, read-back), tool + version, result |
| `Sweep` (`fixity.sweep`) | journal seq | location, count and BLAKE3 digest of the renewed contents, excluded content IDs, tool + version. Renews every content held sealed at that point of the journal except the excluded ones; the projection recomputes the set and refuses a count or digest mismatch. Replaces per-content seal-check `Verification` entries, so its size does not grow with the archive. |
| `Device` | device ID | identity evidence (embedded make/model/serial, layout hint), user name |
| `ClockSession` | (device, first occurrence) | occurrences with a continuously running clock |
| `ClockPeriod` | (device, validity range) | offset, drift, zone, measurement source |
| `Field candidate` | (subject, field, source) | value, confidence; effective value by precedence user > measured > metadata > inferred |
| `Observation` / `Proposal` | (content, analyzer, version) / proposal ID | content analysis (`docs/content-analysis.md`) |
| `Shoot` | shoot ID | membership rule result + user decisions |
| `Import` | import ID | an `Ingest` with a folder source + J0 provenance and reconciliation |
| `Render` | content ID | lineage: project, inputs, renderer + version |

Only journal events and sealed archive files are truth; all of the above is a projection
(Inv. 5) except the bytes and manifests themselves.

## 6. Archive layout (1.6)

PLAN.md §Archive layout, with the probe results applied: `originals`, `renders` and `journal`
datasets `readonly=on` outside tapelib-server's write windows, `atime=off` (S1.5); seal
snapshots held; views as in-share relative symlinks by default (D4, VM-confirmed); legacy
imports block-cloned on the same pool (D1, VM-confirmed; real pool **provisional**). Per ingest:

```
originals/ingests/<YYYYMMDD-HHMMSS>_<ingest-id>/
  files/<new files in carrier layout>   manifest.jsonl   ascmhl/   report.json   report.txt   SEALED
```

Carrier files live under `files/` so a carrier that itself holds `ascmhl/`, `SEALED` or
`manifest.jsonl` (a DIT offload, a copied archive) cannot collide with tapelib's own files.
Staging is content-addressed (`staging/objects/<content-id>`): a reinserted carrier resumes by
content (S2.5), and uploads resume at byte offsets.

`manifest.jsonl`: one line per carrier entry — path (bytes, base64 when not UTF-8), kind,
size, mtime, content ID, `stored` = this ingest or the ingest ID holding the bytes, error if
unreadable.

The layout was assessed against a flat content-addressed store, OCFL 1.1 and BagIt
(`docs/layout-assessment.md`, ADR 0012): kept, with sealing by rename (T16) and a `README.txt`
at the archive root (A19) still to do. `stored` always names the ingest holding the bytes, so a
restore closure is one level deep (A18).

## 7. Transfer report (1.7)

Human-readable (`report.txt`) and JSON (`report.json`), written at seal and on failure:
ingest ID, source and carrier facts, agent and clock state, start/end/duration and MiB/s per
phase, walk accounting, files and bytes (new / already archived / failed) with paths, every
verification with method and result (copy re-read, source re-read, camera checksums, claimed
hashes compared), path-collision preflight, damaged-file flags (0-byte, zero runs, container
parse failure — C11), host-OS files (hidden, still copied), protection level reached and what
is missing for the next one, overrides. Everything the prior-art tools report (`docs/prior-art.md`
§feature table) is present or explicitly declined there.

## 8. Ports and conformance (1.8)

Each port is a trait in `tapelib-ports`; each adapter passes the port's conformance suite in
`tapelib-testkit` (with fault injection) before it is used.

| Port | Contract (abridged) | Conformance highlights |
|---|---|---|
| `Source` | enumerate a carrier read-only; open files for uncached reads; report removal | writable carrier refused; removal mid-read surfaces as an error, never as short data |
| `ArchiveStore` | stage, read back uncached, seal (S2.2), declare capabilities | the S4 protocol under failpoints; capabilities honest (probe vs declaration) |
| `Journal` | append (acknowledge after fsync), read from seq, verify chain, recover torn tail | S3.1–S3.4 |
| `Catalog` | apply events in one transaction; canonical dump | replay determinism; rebuild = live |
| `Transport` | stream with resumable offsets; mutual authentication | torn and duplicate uploads detected by content ID |

## 9. ADRs (1.9)

`docs/adr/0001-…` onward, one page each: context, decision, alternatives, consequences,
evidence. They record decisions already taken in PLAN.md and `docs/decisions.md`.

## 10. Traceability of the top FMEA priorities

| FMEA | Spec | First test (Phase 1) |
|---|---|---|
| T11 | S1.1 | `tapelib-io` tests, `uncached-read` VM test |
| C4 | S1.2, S2.4 | testkit `photo-video-recycled` through ingest |
| C13 | S1.3 | oracle `b3sum` tree = manifest |
| T3, T5 | S2.2, S2.3, S3.3 | failpoint matrix |
| T7 | S2.7, S2.8 | compile-fail + level property test |
| J3 | S3.1–S3.3 | journal unit tests |
| T15 | S2.4 | have-list with damaged copy |

## Change log

| Date | Change | Reason |
|---|---|---|
| 2026-12-06 | First version (1.1–1.9) | Phase 1 started by the user before Gate 0; evidence-dependent values provisional |
| 2026-12-06 | §2.1: `TravelSafe` = none in `home` (was: all in `travel`, which left travel + offsite undefined); unreadable files, empty carriers and failed re-verifications spelled out | Found while implementing the level function |
| 2026-12-06 | S1.1: `mincore` check dropped; memory, FUSE and network filesystems reported as reduced even with `O_DIRECT` | Found while implementing: tmpfs accepts `O_DIRECT`, FUSE/SMB pass it on to a layer that may cache |
| 2026-12-06 | §6: carrier files under `files/`; staging content-addressed | Found while implementing the seal: carriers can contain `ascmhl/` or `SEALED` |
| 2026-12-24 | S2.1 & S2.3: catalog applies inside an open transaction before journal append; unknown `SEALED` folders stay intact and open read-only (`tape adopt-sealed` adopts them); unsealed leftovers move to `originals/quarantine/` | Stage 1 custody hardening: prevent startup from deleting sealed originals on restore/older-journal and prevent rejected events from poisoning the journal |
