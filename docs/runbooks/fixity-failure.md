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
