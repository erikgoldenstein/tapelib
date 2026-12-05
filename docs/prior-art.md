# Prior art: on-set offload tools

What the established DIT offload tools do about verification, hash manifests and card reuse,
and what vidlib takes from them. Sources are vendor documentation read on 2026-12-05; each
claim cites its source. Gaps are marked as gaps, not filled from memory.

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
- **Not covered by the pages read:** a "safe to format" signal, file-name collisions,
  duplicate detection.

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
- **Not covered by the pages read:** what exactly each mode re-reads, how MHL generations are
  handled on the cascading run, collisions, duplicates, a "safe to format" signal. Two KB pages
  (`kb.pomfort.com/?p=12022`, `?p=4378`) returned 404.

## Imagine Products ShotPut Pro

- **Checksum options:** XXHash-64, XXHash3-64, XXHash-128, MD5, SHA-1, SHA-2 256/512, C4,
  CRC-32, or file-size comparison. Only a full checksum confirms that the bytes read match the
  bytes copied ([support article][shotput], via a search summary; the page returned 404 when
  fetched directly).
- **Vendor advice:** move from MD5 to xxHash for speed ([offload-speed article][shotput-speed]).
- **Gap:** the pages read don't say whether ShotPut Pro re-reads the source.

## Feature table → vidlib report requirements

PLAN.md §Acceptance: every item these tools report, vidlib reports or explicitly declines.
"—" means the pages read say nothing, not that the tool lacks it.

| Item | OffShoot | Silverstack | ShotPut Pro | vidlib transfer report (1.7) |
|---|---|---|---|---|
| Verification mode actually used (what was re-read) | yes, 3 modes | copy-included or separate job | — | **required**: per copy, the read that proved it (source re-read, destination read-back) |
| Checksum algorithms | XXH64BE always; MD5/SHA1/C4 optional | MD5 default (2018); ASC MHL | xxHash 64/3-64/128, MD5, SHA-1/2, C4, CRC-32, size | **required**: BLAKE3 ID + xxHash64 in MHL; MD5/SHA on request (export) |
| ASC MHL written and continued | yes, with history (chain) | yes (9.0+, default) | — | **required**: one generation per seal; `ascmhl-debug verify` passes |
| Source checksums in the manifest | yes (beyond the spec) | — | — | **required** (journal + MHL) |
| Re-verify an existing manifest / backup | yes (24.3+, chain) | yes (verify ASC MHL histories) | — | **required** (J6 fixity) |
| Errors and warnings per file | stops on source issue; destination issues as warnings | — | — | **required**, and a failed copy never counts |
| Missing / 0-byte files | yes (alerts) | — | — | **required** (FMEA C11) |
| Cascading copy | — | yes, after verification | — | travel → home: only from verified copies |
| "Safe to format" | — | — | — | **required**: computed protection level with its evidence |
| Name collisions / recycled numbers | — | — | — | **required**: shown, harmless by content IDs |
| Duplicate detection across ingests | — | — | — | **required**: "already in the library" per file |

## Lessons for vidlib

1. **Size-only verification is the default in at least one major tool, and that vendor's own
   docs say not to erase sources after it.**
   - vidlib's "safe to format" must never rest on a size or mtime check.
   - It needs a source re-read (or a hash from the same read that fed the copy) plus a
     destination read-back on independent media.
   - This matches PLAN.md's protection levels; the FMEA should name size-only verification as a
     cause.
2. **The ASC MHL spec has no source verification.** vidlib records source hashes in its journal
   and does not count an MHL as proof of the source state.
3. **Reusing a manifest hash is gated by size and mtime** (OffShoot). vidlib should be stricter.
   A hash from someone else's manifest is *claimed*, not *verified*, until vidlib has read the
   bytes itself. Relevant for J0 imports of folders that already carry MHLs.
4. **A failed destination ends with "warnings" while the transfer completes.** In vidlib a
   failed copy never counts toward the protection level, and the UI cannot show it as done.
5. **Broken-media signals:** 0-byte files from cards ejected without unmounting, and
   missing-file checks. Add both to the FMEA (card-state stage) and to ingest's checks.
6. **Cascading copy waits for the first verification** (Pomfort). vidlib's travel → home
   replication should likewise copy only from verified copies, never from an unverified
   intermediate.
7. **The industry has converged on xxHash64 for speed and MHL interchange,** with MD5 or SHA
   as production-mandated extras. That fits PLAN.md: BLAKE3 IDs internally, xxHash for MHL.
8. **No collision or duplicate handling is documented** in what was read. vidlib's
   content-addressed store and its collision rules (PLAN.md) go beyond what these tools document.

Still open: hands-on comparison of the tools (trial versions), and their behaviour on name
collisions and recycled file numbers after reformat. Useful at Gate 0 if the user owns any of
them.

[hedge-verify]: https://docs.hedge.video/offshoot/features/verification
[hedge-mhl]: https://hedge.co/blog/asc-mhl
[hedge-checkpoint]: https://blog.hedge.co/checkpoint
[pomfort-mhl]: https://kb.pomfort.com/silverstack/reference/workflow-configuration/asc-mhl/
[pomfort-mediaverify]: https://pomfort.com/article/how-to-establish-an-asc-mhl-workflow-with-silverstack-and-mediaverify/
[pomfort-behaviour]: https://pomfort.com/article/backup-shooting-data-verification-behavior/
[pomfort-cascading]: https://pomfort.com/article/multi-destination-offload-vs-cascading-copy/
[shotput]: https://imagineproducts.freshdesk.com/support/solutions/articles/35000203787-what-are-the-differences-between-the-verification-options-available-on-shotput-pro-
[shotput-speed]: https://imagineproducts.freshdesk.com/support/solutions/articles/35000240966-how-can-i-improve-offload-speeds-on-shotput-pro-mac-
