# Prior art: offload, ingest and preservation tools

What the established DIT offload tools, photo ingest tools and preservation practice do about
verification, hash manifests, duplicates, recycled names and card reuse, and what tapelib takes
from them. Sources are vendor documentation, manuals and vendor blog posts read on 2026-12-05;
each claim cites its source. Gaps are marked as gaps, not filled from memory. No trial
versions were used: everything here is what the vendors document.

## Hedge OffShoot

- **Three verification modes** ([OffShoot docs][hedge-verify]):
  - *Transfer* (default) compares only file sizes of source and destinations, and the docs
    warn: "do not use this mode if you plan to erase your sources."
  - *Source* runs an independent source checksum (the source is read twice); destinations are
    checked by size only.
  - *Source & Destination* reads everything back ("twice as long as Transfer Verification")
    and is the mode to "choose … when creating ASC MHLs".
- **Checksum:** XXH64BE is always computed from the source read and stored in the transfer logs
  and MHLs. MD5, SHA1 and C4 are optional extras that "can affect overall transfer speed"
  ([docs][hedge-verify]).
- **MHL reuse:** a source's existing ASC MHL checksum replaces a re-read only "when the file size
  and modification date match the referenced file" ([docs][hedge-verify]).
- **MHL history:** each new MHL "will take the previous ones into account", and OffShoot checks
  against earlier checksums too, not just the source one ("MHL awareness") ([Hedge blog][hedge-mhl]).
- **Source verification gap:** the ASC MHL spec "doesn't consider source verification", so
  OffShoot adds source checksums to its MHLs itself ([Hedge blog][hedge-mhl]).
- **Errors:**
  - A source verification issue stops the transfer.
  - Destination issues let the transfer complete "with warnings".
  - A failed re-verify is fixed by copying again from the source or from another destination
    ([docs][hedge-verify]).
- **Card-state alerts:**
  - *Broken Media Detection* flags 0-byte source files, "typically … ExFAT-formatted cards that
    have not been ejected properly".
  - A missing-files check runs at the end of each transfer.
  - Re-verifying an MHL chain (OffShoot 24.3+, which absorbed the former Checkpoint app) finds
    missing files and hash mismatches ([docs][hedge-verify], [Checkpoint][hedge-checkpoint]).
- **Duplicate detection** ([OffShoot docs][hedge-dup]): a file is not copied "when *all* of these
  conditions are met": same name in the target folder, same size, same modification date. If
  the name exists but size or date differ, the file is copied under a Finder-style counter
  (`B002C006_180327_R1ZA.mov` → `B002C006_180327_R1ZA 2.mov`). Skipped files are listed in
  the transfer log ("Skipped files (already on destination)"). The date check can be turned
  off (26.1.2+ macOS, 26.2+ Windows), leaving name + size. No checksum is involved.
- **Why not names alone** ([Hedge blog, 2018][hedge-dup-blog]): "only checking just for
  filenames isn't good enough when working with clips". Known failure: cameras with one
  card-level metadata file (Sony `MEDIAPRO.XML`) produce `MEDIAPRO (1).XML`,
  `MEDIAPRO (2).XML` on repeated offloads; the post suggests erasing such cards after each
  offload.
- **Not covered by the pages read:** a "safe to format" signal (the overview only offers
  "Eject", which "disconnects the disk"); detecting that a card was offloaded before
  ([overview][hedge-overview]).

## Pomfort Silverstack / Offload Manager

- **ASC MHL default:** Silverstack 9.0 and later uses ASC MHL as its default hash manifest.
  Silverstack Lab, Silverstack XT and Offload Manager create, verify and continue ASC MHL
  histories ([Pomfort KB: ASC MHL][pomfort-mhl], [Pomfort article][pomfort-mediaverify]).
- **Cascading copy:** the first destination becomes the source for later copies, so the card is
  free sooner. It starts only after the offload's verification has succeeded, and verification
  of the second run can be skipped ([Pomfort article, 2018][pomfort-behaviour], [Pomfort basics][pomfort-cascading]).
- **Verification scheduling:** verification is either part of the copy job or a separate job
  that can be suspended. Until it runs, checksums are "stored in the library, but are not
  verified yet for the copies".
- **MD5 default (2018):** at that time MD5 was the default checksum, "as it is often required by
  productions (though it might limit the copy speed)". The article itself says features may
  have changed since ([Pomfort article][pomfort-behaviour]).
- **Verification modes** ([Offload Manager manual 1.5, 2022][pomfort-om]): "All destinations,
  with source" — destinations read back and the source "read again and verified, this can
  detect reliability problems with the source medium. This is the most secure and recommended
  setting"; "All destinations, no source verification"; and "No verification, file size check
  only". Checksums: "XXHash64 BE (Fast): This is the fastest and recommended", MD5, SHA-1.
- **Already offloaded** ([manual][pomfort-om]): the scan shows "duplicate warnings (if the volume
  has been offloaded already)". With "Allow ingest of duplicates" off, "the Offload button stays
  disabled when the scan process finds clips offloaded before in the same project". Silverstack
  likewise detects clips already in the project library and skips them by default
  ([Silverstack KB][pomfort-offload], via a search summary: the page refused automated
  fetches). How a clip is matched (name, size, checksum, metadata) is not documented in what
  was read.
- **Recycled names:** the offload's "bin" name can be edited, "helpful, if you are using a camera
  that always uses the same card name" ([manual][pomfort-om]). Silverstack can rename files on
  offload with a counter that "guarantees unique file names if the source holds files with the
  same name in multiple folders" (only `.mp4`/`.mov`; original names kept as metadata)
  ([Pomfort KB][pomfort-rename]).
- **ASC MHL continuation** ([manual][pomfort-om]): an existing history on the source is
  continued on the destination; if it cannot be (e.g. hash formats differ), "the fallback
  behavior is to start a new history". The wizard shows whether the source carries a history
  and "checks if any files are missing".
- **Failed files** ([manual][pomfort-om]): the job "continues to execute all other file tasks"
  and shows as failed at the end; a yellow bar while it runs.
- **Not covered by the pages read:** a "safe to format" signal (the manual offers "eject the
  source volume"). Two KB pages (`kb.pomfort.com/?p=12022`, `?p=4378`) returned 404; the
  Silverstack offload page refused automated fetches (403).

## Imagine Products ShotPut Pro

- **Checksum options:** XXHash-64, XXHash3-64, XXHash-128, MD5, SHA-1, SHA-2 256/512, C4,
  CRC-32, or file-size comparison. Only a full checksum confirms that the bytes read match the
  bytes copied ([support article][shotput], via a search summary; the page returned 404 when
  fetched directly).
- **Vendor advice:** move from MD5 to xxHash for speed ([offload-speed article][shotput-speed]).
- **Gap:** the pages read don't say whether ShotPut Pro re-reads the source.
- **Gap:** nothing found on duplicate or existing-file handling. Version 6 can offload into
  existing destination folders ([RedShark review][shotput-review]); 5.0.5 added keeping source
  creation and modification dates ([changelog][shotput-changelog]).

## Photo ingest tools (for comparison)

- **Photo Mechanic, Incremental Ingest** ([Camera Bits docs][pm-ingest]): "only new photos
  added to the ingest source(s) since the previous Ingest will be copied"; it "remember[s]
  which images it has Ingested to that computer". The matching method is not documented, and
  the history is per computer. The docs advise to "verify that all photos have successfully
  been ingested … before ejecting" and recommend *not* using the erase-card option.
- **Lightroom Classic, "Don't import suspected duplicates"** ([Adobe help][lr-import]): the help
  page does not state the rule. Adobe Community posts quoting older documentation give: same
  original file name, same EXIF capture date and time, same file size ([community][lr-dup]);
  renaming on import defeats it. Community source only.

## Preservation and deduplication practice

- **NDSA Levels of Digital Preservation** ([NDSA][ndsa]; v2.1, March 2026, matrix on OSF):
  storage starts at two complete copies in separate locations and rises to three copies in
  geographic locations facing different disaster threats; fixity is checked on ingest, on
  transfer and periodically ([LOC Signal, 2014][loc-fixity]). The exact v2.1 cell text was not
  read.
- **git-annex keys** ([backends][annex]): content keys carry the size (`SHA256E-s744506832--…`);
  the `WORM` backend "assumes that any file with the same filename, size, and modification time
  has the same content" and is documented as not guaranteeing unchanged content. tapelib's
  `blake3-s<size>-<hash>` follows the content-key model, not WORM.
- **hashdeep audit mode** ([hashdeep][hashdeep]): "An audit is said to pass if each input file is
  matched against exactly one file in set of knowns"; "Any collisions, new files, or missing
  files will make the audit fail" — the shape of J0 reconciliation.
- **fclones** ([README][fclones]): groups by size, then a hash of the first and last block, then
  the full hash — fast for *finding* duplicates, but "there is no byte-by-byte comparison", and
  the early stages only prove difference, never sameness. A custody inventory needs the full
  hash of every file (`docs/inventory.md`).
- **Disk failure rates** ([Backblaze 2024][backblaze]): "The 2024 AFR for all drives listed was
  1.57%"; lifetime 1.31 %. Used for FMEA likelihoods.

## Storage layout standards (read 2026-12-07 for `docs/layout-assessment.md`)

- **OCFL 1.1** ([spec][ocfl]): an *object* is a folder with `0=ocfl_object_1.1`, version
  folders `v1…` with a `content` folder, and `inventory.json` mapping digests to content paths
  (`manifest`) and to logical paths per version (`state`).
  - Digests: "OCFL Objects MUST use either `sha512` or `sha256`" (§3.4). BLAKE3 is not in the
    fixity vocabulary either (`md5`, `sha1`, `sha256`, `sha512`, `blake2b-512`), except through
    the digest-algorithms extension.
  - Deduplication is *within one object* across versions; content paths are "relative to the
    OCFL Object Root", so an object cannot use bytes stored in another (§3.5.2).
  - "Hard and soft links MUST NOT be used within OCFL Storage hierarchies" (§4.6).
  - Immutability of versions is "expected", not a MUST (§3.3).
  - Design goal: "rebuildability of a repository from an OCFL Storage Root without additional
    information resources" (§3).
  - Validator `ocfl-py` 2.1 (`ocfl-validate.py`): given a storage root it checks the root's
    structure and **exits 0 without validating the objects in it**; objects must be validated
    one by one or with `ocfl-root.py validate --validate-objects` (found by a negative control,
    `docs/layout-assessment.md`).
- **BagIt, RFC 8493** ([rfc][bagit]): a *bag* is `bagit.txt`, payload under `data/`, a
  `manifest-<alg>.txt` for every payload file, optional tag files and `fetch.txt`.
  - Tools "MUST support the SHA-256 and SHA-512 algorithms" and "SHOULD enable SHA-512 by
    default"; other algorithms SHOULD be in IANA's Named Information registry (§2.4).
  - `fetch.txt` lists payload files held elsewhere ("holes", §2.2.3); a bag is *complete* only
    when every manifested file is present (§3), so a holey bag is invalid until fetched.
  - The manifest "MUST NOT reference files outside the payload directory"; it lists no
    directories, so empty folders are not preserved.
  - Validator `bagit-python` 1.9 (`bagit.py --validate`).
- **ASC MHL v1.0** ([spec][mhl-spec]): an MHL history (`ascmhl/` + `ascmhl_chain.xml`) sits at
  the root of its scope; "An ASC MHL Manifest shall not contain hashes for files or directories
  outside of its scope" (§5.2). Manifests are immutable once written; *verify* "shall" append a
  new generation (§5.6.4), which is why tapelib uses `ascmhl-debug verify` on originals. Nested
  histories are referenced from the parent (§5.3.2). Hash formats: MD5, SHA1, C4, XXH64, XXH3,
  XXH128; no BLAKE3.

## Feature table → tapelib report requirements

PLAN.md §Acceptance: every item these tools report, tapelib reports or explicitly declines.
"—" means the pages read say nothing, not that the tool lacks it.

| Item | OffShoot | Silverstack | ShotPut Pro | tapelib transfer report (1.7) |
|---|---|---|---|---|
| Verification mode actually used (what was re-read) | yes, 3 modes (default size-only) | 3 modes (recommended: destinations + source re-read; also size-only) | — | **required**: per copy, the read that proved it (source re-read, destination read-back) |
| Checksum algorithms | XXH64BE always; MD5/SHA1/C4 optional | XXH64BE recommended (2022 manual); MD5, SHA-1 | xxHash 64/3-64/128, MD5, SHA-1/2, C4, CRC-32, size | **required**: BLAKE3 ID + xxHash64 in MHL; MD5/SHA on request (export) |
| ASC MHL written and continued | yes, with history (chain) | yes (9.0+, default) | — | **required**: one generation per seal; `ascmhl-debug verify` passes |
| Source checksums in the manifest | yes (beyond the spec) | — | — | **required** (journal + MHL) |
| Re-verify an existing manifest / backup | yes (24.3+, chain) | yes (verify ASC MHL histories) | — | **required** (J6 fixity) |
| Errors and warnings per file | stops on source issue; destination issues as warnings | job continues, ends as failed | — | **required**, and a failed copy never counts |
| Missing / 0-byte files | yes (alerts) | — | — | **required** (FMEA C11) |
| Cascading copy | — | yes, after verification | — | travel → home: only from verified copies |
| "Safe to format" | — | — | — | **required**: computed protection level with its evidence |
| Name collisions / recycled numbers | renamed with a counter (`name 2.mov`) | rename-on-offload with a counter; editable bin name | **required**: shown, harmless by content IDs |
| Duplicate detection across ingests | same name + size + mtime in the target folder → skipped | "offloaded before in the same project" warning, blocks offload unless allowed (matching rule not documented) | **required**: "already in the library" per file |

## Lessons for tapelib

1. **Size-only verification is the default in at least one major tool, and that vendor's own
   docs say not to erase sources after it.**
   - tapelib's "safe to format" must never rest on a size or mtime check.
   - It needs a source re-read (or a hash from the same read that fed the copy) plus a
     destination read-back on independent media.
   - This matches PLAN.md's protection levels; the FMEA should name size-only verification as a
     cause.
2. **The ASC MHL spec has no source verification.** tapelib records source hashes in its journal
   and does not count an MHL as proof of the source state.
3. **Reusing a manifest hash is gated by size and mtime** (OffShoot). tapelib should be stricter.
   A hash from someone else's manifest is *claimed*, not *verified*, until tapelib has read the
   bytes itself. Relevant for J0 imports of folders that already carry MHLs.
4. **A failed destination ends with "warnings" while the transfer completes.** In tapelib a
   failed copy never counts toward the protection level, and the UI cannot show it as done.
5. **Broken-media signals:** 0-byte files from cards ejected without unmounting, and
   missing-file checks. Add both to the FMEA (card-state stage) and to ingest's checks.
6. **Cascading copy waits for the first verification** (Pomfort). tapelib's travel → home
   replication should likewise copy only from verified copies, never from an unverified
   intermediate.
7. **The industry has converged on xxHash64 for speed and MHL interchange,** with MD5 or SHA
   as production-mandated extras. That fits PLAN.md: BLAKE3 IDs internally, xxHash for MHL.
8. **Duplicate detection in these tools is metadata-based, not content-based.** OffShoot skips
   by name + size + mtime in the target folder; Lightroom (per community sources) by name +
   capture time + size; Photo Mechanic keeps a per-computer history with an undocumented rule;
   Offload Manager warns "offloaded before" with an undocumented rule. Two consequences:
   - *False "already there":* a reformatted card can produce a new clip with a recycled name,
     equal size (fixed-bitrate codecs) and — with a reset clock — an equal date. A
     metadata rule would skip it and the user formats the card: loss. tapelib decides "already
     in the library" only by content hash, after reading the bytes.
   - *False "new":* the same content under another name or after a copy that rewrote mtimes
     is copied again. Harmless for safety, costly in space; content IDs remove it.
9. **Recycled names are handled by renaming,** which loses the camera's name or hides it in a
   database. tapelib keeps the card tree byte-for-byte under a per-ingest directory, so names
   never collide and never change.
10. **Card-level index files change between offloads** (Sony `MEDIAPRO.XML`): same name,
    different content, on every offload of a card that kept recording. Per-ingest directories
    keep each version; the FMEA lists it (C15).
11. **Nobody documents a "safe to format" signal.** Tools offer "eject"; Photo Mechanic tells the
    user to check before ejecting and not to let the tool erase cards. tapelib's computed
    `SafeToFormat` is new ground, so it must be the most carefully tested claim (FMEA T7).
12. **A preservation baseline exists** (NDSA): two copies in separate locations at the lowest
    level, three copies facing different disaster threats at the top, fixity on ingest, on
    transfer and periodically. tapelib's `SafeToFormat` (≥ 2 independent devices) and
    `Archived` (+ another failure domain) map onto it (`docs/decisions.md`, D2 and D5).

Not done: hands-on trials of the tools. Everything above is what the vendors document; where
they are silent, the table says "—" and tapelib does not assume either way.

[hedge-verify]: https://docs.hedge.video/offshoot/features/verification
[hedge-mhl]: https://hedge.co/blog/asc-mhl
[hedge-checkpoint]: https://blog.hedge.co/checkpoint
[pomfort-mhl]: https://kb.pomfort.com/silverstack/reference/workflow-configuration/asc-mhl/
[pomfort-mediaverify]: https://pomfort.com/article/how-to-establish-an-asc-mhl-workflow-with-silverstack-and-mediaverify/
[pomfort-behaviour]: https://pomfort.com/article/backup-shooting-data-verification-behavior/
[pomfort-cascading]: https://pomfort.com/article/multi-destination-offload-vs-cascading-copy/
[shotput]: https://imagineproducts.freshdesk.com/support/solutions/articles/35000203787-what-are-the-differences-between-the-verification-options-available-on-shotput-pro-
[shotput-speed]: https://imagineproducts.freshdesk.com/support/solutions/articles/35000240966-how-can-i-improve-offload-speeds-on-shotput-pro-mac-
[hedge-dup]: https://docs.hedge.video/offshoot/features/duplicate-detect
[hedge-dup-blog]: https://hedge.co/blog/save-time-copy-just-what-s-new
[hedge-overview]: https://docs.hedge.video/offshoot/overview
[pomfort-om]: https://kb.pomfort.com/manuals/Offload-Manager-Manual.pdf
[pomfort-rename]: https://kb.pomfort.com/silverstack/hands-on/managing-data/file-renaming-on-offload/
[shotput-review]: https://www.redsharknews.com/post/item/3729-redshark-review-shotput-pro-6
[shotput-changelog]: https://www.softpedia.com/progChangelog/ShotPut-Pro-Changelog-190418.html
[pm-ingest]: https://docs.camerabits.com/support/solutions/articles/48000207409
[lr-import]: https://helpx.adobe.com/lightroom-classic/help/photo-video-import-options.html
[lr-dup]: https://community.adobe.com/t5/lightroom-classic-discussions/quot-don-t-import-suspected-duplicates-quot-isn-t-working-properly/m-p/10563565
[ndsa]: https://ndsa.org/publications/levels-of-digital-preservation/
[loc-fixity]: https://blogs.loc.gov/thesignal/2014/04/protect-your-data-file-fixity-and-data-integrity/
[annex]: https://git-annex.branchable.com/backends/
[hashdeep]: https://github.com/jessek/hashdeep
[fclones]: https://docs.rs/crate/fclones/latest/source/README.md
[backblaze]: https://www.backblaze.com/blog/backblaze-drive-stats-for-2024/
[pomfort-offload]: https://kb.pomfort.com/silverstack/offloadandbackup/
[ocfl]: https://ocfl.io/1.1/spec/
[bagit]: https://www.rfc-editor.org/rfc/rfc8493.html
[mhl-spec]: https://github.com/ascmitc/mhl-specification/blob/main/Specification/ASCMHL_Specification_v1.0.pdf
