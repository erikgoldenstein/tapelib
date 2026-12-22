# Fixity failure (a stored original no longer matches its hash)

**At risk:** one copy of the failed contents. Other locations still hold good copies unless
they failed too.

1. Find what failed: `tapelib_location_failed_contents` per location, the fixity run report,
   or `tapelib whereis --root <archive> <content>` for one content.
2. Check the medium: `zpool status -v` (checksum errors, failing disk). Replace the disk
   first if the pool reports errors; a scrub may repair from ZFS redundancy.
3. Repair from a location that verified good recently *(server stopped)*:
   `tapelib repair --config … <content> --from <replica or offline disk>/originals/…/files/…`.
   The good copy is hashed first; the replacement is re-read and journaled.
4. Run `tapelib verify --config … --all` and let the replica's verifier run again.
5. If **every** copy failed: the content is lost. Check cards and old sources for it (search
   by content ID in old hash lists). Never "fix" a hash list to match damaged data.

**Done when:** the content verifies at every location that should hold it.

## JOURNAL DAMAGE (the daily run found a journal line whose hash or chain does not match)

The daily fixity run re-verifies the whole journal chain (ADR 0016); a restart no longer does.
The run report's `journal_damage` names the first bad entry.

1. Stop the server. Do not "fix" the line by hand: the chain makes any edit visible.
2. Restore `journal/` from the most recent ZFS snapshot that verifies
   (`tapelib verify --config …` on a clone of the snapshot reports the chain too), or from the
   replica. Entries after that snapshot are recovered from the replica's journal if it has them.
3. Rebuild the catalog from the restored journal (`docs/runbooks/catalog-corrupt.md`); the
   server refuses a catalog checkpoint from another journal, so a stale catalog cannot hide it.

**Done when:** `tapelib verify` reports the chain verified up to the last entry.
