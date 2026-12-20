# Inventory of existing footage — design from first principles

How tapelib lists what already exists (PLAN.md 0.3 now, J0/Phase 3 later), and why each choice
is the one it is. Tool: `tapelib-fixtures inventory` and `stats` (0.3); Phase 3 builds
`tapelib import inventory` on the same rules. Decisions that change are logged at the end.

## What an inventory is for

1. **The denominator of J0.** Import reconciliation must prove *imported + duplicates +
   excluded = 100 %* of the source. That needs a list of everything that was there, made before
   tapelib touches anything, that tapelib cannot quietly change later.
2. **Evidence for the design.** How big, how duplicated, which formats, which time sources,
   which damage — before the import is designed (PLAN.md 0D).
3. **The risk map.** Which content exists in only one place, which copies disagree, which
   files are already broken. Before anything is imported or deleted, this is what tells the
   user where footage is at risk *today*.

From these follow the requirements: complete, exact, consistent, read-only, independently
checkable, durable, resumable, and cheap enough to run on a large archive.

## Requirements and how each is met

| Requirement | Why | How |
|---|---|---|
| **Read-only on the source** | The inventory must not be a way to lose footage | Never writes below the root (refused); drives mounted `ro`; ZFS read from a snapshot |
| **One consistent point in time** | A listing of a changing tree matches no state, so reconciliation could never be exact | Root must be a ZFS snapshot (`--allow-live` only for read-only mounts); each file's size and mtime are re-checked after reading, a change makes it an error record |
| **Identity by full content hash** | Names recycle and lie; size+mtime collide (OffShoot's and Lightroom's duplicate rules match by name, size and date — see `docs/prior-art.md`) | BLAKE3 over every byte of every file. Partial or staged hashing (prefix/suffix, as `fclones` does) only answers "might these be equal?" and cannot be a custody reference, so it is not used |
| **Every entry accounted for** | A silently skipped file is invisible later (FMEA L3) | Unreadable files, unreadable directories and stat failures become error records; the run fails unless *entries walked = records written + skipped unchanged* |
| **Independently checkable** | Phase 3 is judged against it; tapelib must not judge itself | `inventory.b3sum` (`cd <snapshot> && b3sum -c inventory.b3sum`); plain JSONL |
| **The reference itself is protected** | A corrupted or edited reference would make a bad import look exact | The run records the BLAKE3 of `inventory.jsonl` and `inventory.b3sum` in `meta.json`; `stats` refuses an inventory that changed since. Keep the snapshot: the listing can always be re-derived |
| **Resumable and crash-safe** | Large archives take days | Append-only JSONL, fsynced every 256 records or 5 s; torn last line dropped, corruption elsewhere fails; on resume, files whose size and mtime are unchanged are skipped (sound on a snapshot; on a live tree it is exactly OffShoot's weak rule, hence snapshots by default) |
| **Gentle** | The NAS keeps serving | nice 19 + idle I/O class by default; `--jobs` (1 for a single disk, 2–4 for a pool) |
| **Names as bytes** | Old drives carry non-UTF-8 names | Paths stored as bytes (`path_b64`); such files are reported because `b3sum` format can't carry them |

## What each record carries, and why

| Field | Use |
|---|---|
| path (bytes), kind | Provenance, reconciliation key; symlinks are recorded with their target, never followed |
| size, BLAKE3 | Identity (PLAN.md Invariant 4: the tapelib ID is `blake3-s<size>-<hash>`, so the inventory hash *is* the future asset ID — no second read needed to match) |
| mtime (ns) | A time source of last resort; clusters of equal mtimes reveal copies that rewrote timestamps (FMEA L2) |
| birth time | A birth time after the mtime means "copied here with the mtime preserved"; tells original placement from later copies |
| dev, inode, nlink | Hardlinks are one content stored once, not duplicates |
| zero bytes | Bytes in all-zero 64 KiB blocks. Large zero runs in media mean truncated recordings, preallocated-but-unwritten files or failed copies — damage that a hash cannot reveal, because a hash only says "unchanged", not "good" |
| error | Why a file could not be listed; retried on the next run |

Deliberately **not** in the inventory: media metadata (capture time, device, codec). Reading it
needs parsers that can crash or hang on damaged files (FMEA J4), and it is only needed once per
distinct content. The matrix (0.9) and Phase 3.2 read it afterwards, deduplicated.

Considered and rejected: computing xxHash64 for MHL in the same pass (no reader of it until
import, which reads every file again anyway — and it would add a dependency); ordering reads by
physical block layout (no effect on ZFS, whose layout is not inode order).

## What `stats` reports, and why

Over one inventory or several (one per source: each NAS dataset, each old drive):

- **Size, file types, years** — the scale of J0 and its time budget.
- **Duplicates** — redundant copies and bytes (excluding hardlinks).
- **Contents by number of sources holding them** — with every source listed, "1" is footage
  that exists exactly once *today*: the first thing to protect, independent of tapelib.
  Per source, "only in this source" says what a drive adds, i.e. whether it can be retired.
- **Same name and size, different content** — two "copies" of one file that disagree: one is
  corrupt or partial. The most important custody signal of an old archive; each group needs a
  look before anything is deleted.
- **Names held by several contents** — recycled camera counters (`C0001.MP4` after every
  reformat) and generic names; why paths are never identity.
- **Zero-length and mostly zero-filled files** — already broken before tapelib (FMEA C11, L7).
- **Paths differing only in case** — they collapse into one file on a case-insensitive target
  (SMB to macOS/Windows clients, exFAT, APFS): an import or copy there would silently lose one.
- **Shared mtimes, birth after mtime** — rewritten or preserved timestamps; how much the file
  time can be trusted (PLAN.md 3.2).

## How to run a complete inventory

1. One inventory per source, each from a snapshot (NAS) or a read-only mount (old drive). A
   drive that throws read errors is imaged with `ddrescue` first and the image inventoried —
   a failing drive should be read once, completely, not walked file by file.
2. `stats` over all of them together, so cross-source copies and single copies show.
3. Keep the snapshots (or note their names) and the inventory directories until Phase 3: they
   are the reference reconciliation is checked against.

## Decision log

| Date | Change | Reason |
|---|---|---|
| 2026-12-05 | First version: snapshot root, BLAKE3, error records, resumable JSONL, `b3sum` export | PLAN.md 0.3 |
| 2026-12-05 | Added walk accounting, sealed output (`stats` refuses a changed reference), birth time, zero-block measure, multi-source `stats` with single-copy, diverging-copy, recycled-name, zero-file and case-collision reports | First-principles review: completeness, protecting the reference, and damage that a hash alone cannot show |
