# Layout assessment: per-ingest folders vs a flat store vs OCFL/BagIt

**Question.** Should originals stay in per-ingest folders (`originals/{ingests,imports}/<time>_<id>/files/<card path>`)?
The alternatives are a flat content-addressed store and a standard preservation layout (OCFL 1.1,
BagIt / RFC 8493).
**Answer.** Keep per-ingest folders, with four changes (ADR 0012): seal by rename, a `README.txt` map at
the root, folder names stay ID-based (PLAN.md corrected), and BagIt/OCFL as exports. Every claim below
points at a check that can be re-run.
Date: 2026-12-07. Status: evidence from synthetic data and VMs. The real-archive numbers (deduplication
rate, file counts) wait for the Phase 0 inventory (§Open).

## 1. What tapelib does today (read from the code, not the plan)

- **Seal** (`crates/tapelib-store/src/seal.rs`): the ingest folder is built **in place** under
  `originals/…`. Own bytes are hard-linked from `staging/objects/<content-id>`, or copied and
  re-hashed when the link crosses datasets. Then come `manifest.jsonl`, an MHL generation and
  `report.*`, fsyncs, and `SEALED` last. On restart a folder without `SEALED` is rolled back, or the
  seal is completed (S2.3). It is not staged elsewhere and renamed into place. An earlier
  explanation of mine said it was; that was wrong.
- **Deduplication**: a file whose content is already sealed is not stored again. Its manifest line
  says `stored: <holder ingest id>`, and the holder is always the ingest that has the bytes
  (`have()` returns the holder). So references are **one level deep**, never chains.
- **Hash list** (`fixity/hashlist.b3`): one line per distinct content, at its holder's path.
- **Folder names**: `<YYYYMMDD-HHMMSS>_<ULID>` for imports too. PLAN.md promised `<source-label>`.

## 2. Scenarios, step by step

| Scenario | Per-ingest (today) | Flat (one folder or hashed shards) | OCFL object per ingest |
|---|---|---|---|
| **Crash during seal** | Partial folder without `SEALED` is visible in `originals` (and on the read-only share) until restart; restart rolls back or completes. Proven: `layout.rs::a_crash_before_the_marker…`; failpoint matrix in `ingest.rs`. → **T16**, fix: build in `originals/.sealing/`, rename. | Blobs appear one at a time. Each is self-verifying by name, but which ones form an ingest is known only from the journal. | Implementations build in a temp folder and move; same fix as ours. |
| **Catalog lost** | Rebuilt from journal + originals (failpoint test: rebuild = live). | Same. | Same. |
| **Catalog *and* journal lost** | Every carrier listing survives in `manifest.jsonl` and `report.json`; every card can be rebuilt (exit test step 3). User decisions (names, clock periods) are lost. | Blob names say nothing. Unless manifests are kept *beside* the blobs, the archive becomes a bag of anonymous files. | Inventories survive; logical paths rebuild the card. |
| **Partial replica / selective restore** | An ingest alone misses the bytes held by earlier ingests. Its manifest names every holder, so the closure is computed from files alone (exit test step 4; `layout.rs::every_dedup_reference…`). → **A18** | Every ingest depends on the whole store. | Self-contained by construction, at the price of copying shared bytes (+19 % here). |
| **Bit rot in one file** | Fixity (BLAKE3 at holder path) finds it; repair from another copy (`ingest.rs::fixity_finds_a_flipped_bit…`). The layout doesn't matter. | Same. | Same; SHA-512 in the inventory. |
| **Re-ingest of an unformatted card** | New folder with only the new bytes plus the rewritten index file; the manifest lists the full card (C14). A person browsing that folder sees a partial card. | No folder per read; the card exists only in the manifest. | New object (no sharing) or a new version of a per-card object (needs carrier identity, which D7 rejects). |
| **Holder ingest lost** (deleted, or missing from a copy) | Every referring manifest still names it. `b3sum -c` on the hash list fails for its contents; the rebuild names each missing file. | Same missing blob, same detection. | Not possible: no references. |
| **Successor, 20 years on, without tapelib** | Plain folders in card layout. `b3sum -c` (whole archive) and `ascmhl-debug verify` (per ingest) pass, and every carrier is rebuilt byte for byte with `jq` + coreutils (exit test). Missing: a map (no README; opaque folder names). → **A19** | Must understand the manifests to see anything but hashes. One MHL history over the whole store at best. | Standard spec and validators; needs OCFL knowledge or a tool to turn inventories back into trees. |

## 3. FMEA scores per layout (layout-sensitive rows only)

S × L as in `docs/fmea.md`; D with each layout's own mitigation. **Bold** marks where a layout
differs from today.

| Row | Per-ingest today | Per-ingest + ADR 0012 | Flat | OCFL per ingest |
|---|---|---|---|---|
| T3/T5 crash mid-seal | 5×3, D1 | 5×3, D1 | 5×3, D1 | 5×3, D1 |
| **T16** unsealed folder visible | 3×2, D3 | **3×1**, D1 | 1×2 (blob is valid on its own) | 3×1, D1 |
| T12 paths that cannot coexist on a target | 5×2, D1 (preflight) | same | **5×1** (hex names) | 5×2 (logical paths), content paths free |
| A14 knowledge lost | 4×3, D3 | **4×2**, D3 (README) | **4×4**, D3 (blobs need manifests) | 4×2, D3 (standard, but less known) |
| **A18** incomplete partial restore | 3×2, D2 | 3×2, D2 | **3×3** (every ingest depends on the store), D2 | **0** (no references) |
| **A19** no map | 3×3, D3 | **3×1**, D1 | 3×4, D3 | 3×2, D2 |
| J11 sidecar's bytes in an earlier ingest | 3×4, D2 | same | same (no folders at all) | object per ingest: same; complete objects: lower, +bytes |
| X2 view mistaken for a copy | 3×3, D3 | same | **3×4** (views are the only human interface) | 3×3 |
| A16 seal check (`zfs diff`) | per-folder prefix | same | **needs the blob list per ingest** | per-object prefix |

Sum of S×L over the scored rows (T3/T5, T16, T12, A14, A18, A19, J11, X2): per-ingest today 79,
with ADR 0012 **66**, flat 83, OCFL 63. OCFL's lead comes from A18, and it pays for that in bytes
(§4) and loses sharing across ingests.

## 4. Measurements

### 4.1 Exit test: standard tools only (`nix build .#checks.x86_64-linux.exit-test`)

Archive: all 13 snapshots of the 5 synthetic devices (`crates/tapelib-testkit/cards/*.toml`),
imported with `tapelib import run`. Checked in an environment with only `bash coreutils findutils
diffutils grep jq b3sum ascmhl` (`env -i`, `tapelib` absent).
1. `b3sum -c fixity/hashlist.b3`: 77/77 contents OK.
2. `ascmhl-debug verify` per ingest folder: 13/13 OK.
3. Every carrier rebuilt from `manifest.jsonl` and compared with the source card: 13/13
   byte-identical, 92 files. Two cards had an empty directory that is not recorded.
4. The latest re-ingest copied alone: 8 files missing, each named with its holder. With the one
   holder ingest that its manifest names added: complete.
5. Hard links inside originals: 0 in this corpus (only duplicates within one card are linked).
6. `README` at the archive root: **absent** (A19).

### 4.2 Deduplication (synthetic, provisional)

92 files and 5.60 MB read; 77 files and 4.72 MB stored. 15 files and 0.87 MB (15.6 %) were held by
an earlier ingest, in 3 of 13 ingests; each referring ingest had exactly one other holder.
Deduplication is the same in all three layouts. They differ only in *where* the dependency lives:
the manifest (per-ingest), the whole store (flat), or nowhere, by copying (OCFL). The corpus is
built to exercise re-ingests, so 15.6 % is not a forecast. The real rate comes from the Phase 0
inventory (legacy duplicates, L1, are expected to dominate).

### 4.3 Validators on a mapping (`nix/scripts/map-bagit-ocfl.py`)

- **BagIt** (`bagit.py --validate`, bagit-python 1.9): own bytes hard-linked into `data/`, bytes
  held elsewhere listed in `fetch.txt`; tapelib's manifest, report and `SEALED` travel as tag
  files. 10/13 valid as mapped. The 3 deduplicated ingests fail ("Payload-Oxum validation
  failed") until their holes are filled, as RFC 8493 §3 requires. After filling them by hard
  link: 13/13 valid. Payload bytes written: **0**; tag files: 58.8 KB for 13 bags.
- **OCFL** (`ocfl-validate.py` per object, ocfl-py 2.1): 13/13 objects valid in both variants.
  Hard links are forbidden (§4.6), so bytes are copied. Own bytes only: 4.76 MB (100.7 % of
  originals; these objects do not describe the whole card). Complete cards: 5.63 MB (**+19 %**).
- **Negative control**: one flipped byte in an object → `E092a … doesn't match calculated digest`,
  INVALID. **But `ocfl-validate.py <storage root>` still exits 0**: given a root it does not
  validate the objects (now in `docs/prior-art.md`). An oracle with a quiet blind spot, like
  `ascmhl verify` writing a generation.

### 4.4 ZFS + Samba benchmark (`nix build .#checks.x86_64-linux.layout-bench-vm`)

300 ingests × 100 files × 4 KiB = 30 000 files, the same bytes in each layout, one dataset each,
`compression=off atime=off`; VM with 2 vCPU and 2 GiB, OpenZFS 2.4, Samba over loopback. Median of 5
runs (listing) or 3 (cold walks and fixity, client caches dropped / pool exported and imported
before each run). One more ingest of 100 files (400 KiB) between two snapshots for the
incremental rows.

| Measure | Per-ingest | Flat (one folder) | Sharded (`ab/cd/<hash>`) |
|---|---|---|---|
| SMB full recursive listing (`smbclient recurse; ls`) | 3.18 s | **1.54 s** | 34.0 s |
| Kernel cifs walk, cold (`find -type f`) | 5.50 s | **2.20 s** | 104.9 s |
| Open the last card (list its 100 files) | **0.085 s** | 1.53 s (all 30 000 hashes; which ones are the card is unknown) | n/a |
| Fixity, cold ARC (`b3sum -c`, 117 MiB) | **8.39 s** | 9.02 s | 25.4 s |
| `zfs send -i` for one 400 KiB ingest | **0.61 MB** | 2.09 MB | 6.13 MB |
| `zfs diff` lines / directories modified | 106 / 1 | 101 / 1 (the shared `objects/`) | 259 / 93 |
| Space used (`usedbydataset`) | **132 MB** | 135 MB | 382 MB (+189 %) |

Reading:
- **Flat lists the whole archive faster** (one large directory instead of 300×4 small ones), but
  no human task lists the whole archive. The task people do, opening one card, is **18× faster**
  per-ingest. In the flat layout it is not possible at all without the catalog.
- **Incremental replication carries 3.4× more for flat** (its one large directory object is
  rewritten on every ingest) and 10× more for shards. That matters for the replica pull and the
  offline-disk rotation (D2).
- **Two-level hex sharding is the worst of all.** With 30 000 files in 65 536 possible folders,
  almost every file gets its own folder: 2.9× the space, 11× (smbclient) to 19× (cifs) slower to list than per-ingest. git-annex
  and OCFL's hashed n-tuple layouts have this shape, and it only pays off at far larger counts.
- Fixity is equal within noise for per-ingest and flat. The bytes dominate, not the layout.

Limits: 4 KiB files (real clips are MB to GB, which shrinks every metadata effect relative to the
bytes), loopback SMB, one VM run. Directional evidence, not capacity planning. The real pool is
probed with `nix run .#probe-zfs` at Gate 0.

## 5. Recommendation (ADR 0012)

Keep per-ingest folders. They do best on the human tasks (open a card, browse without tapelib),
on replication size and on MHL fit: an MHL may not hash outside its scope (ASC MHL §5.2), so
per-folder histories match per-ingest folders exactly. Close the gaps the evidence found:

| # | Change | Closes | Status |
|---|---|---|---|
| 1 | Seal into `originals/.sealing/<name>` (same dataset; Samba vetoes dot folders) and `rename(2)` into place after `SEALED` | T16 | to do (code) |
| 2 | `README.txt` at the archive root: layout version, file meanings, the exit-test recipe | A19, A14 | to do (code); `exit-test` already reports its absence |
| 3 | Folder names stay `<time>_<id>`; PLAN.md and `docs/decisions.md` corrected; label stays in `report.*` | plan/code drift | done |
| 4 | BagIt/OCFL as exports (`tapelib export`), not the native layout; mapping proven by `nix/scripts/map-bagit-ocfl.py` | A14 (hand-over to institutions) | mapping done; command to do |
| 5 | Restore runbook: copy an ingest with its `stored` closure | A18 | to do (runbook) |

Departures from OCFL/BagIt, with reasons, are in ADR 0012.

## 6. Open

- Real deduplication rate and file counts: Phase 0 inventory of the NAS and old drives
  (`docs/inventory.md`). If legacy duplicates turn out large, that strengthens the case
  against OCFL-style self-contained objects; it does not change the per-ingest vs flat result.
- The real pool and real SMB clients (macOS Finder, Windows) are not measured here.
- Rerun on the real NAS with real clip sizes: `nix build .#checks.x86_64-linux.layout-bench-vm`
  takes `ingests`, `filesPerIngest` and `fileSize` parameters.
