# Catalog corrupt (SQLite errors, wrong answers, disk trouble under `catalog/`)

**At risk:** nothing: the catalog is a projection of the journal (Invariant 5).

1. Stop the server.
2. Compare a fresh projection with the live one: `tapelib rebuild-catalog --root <archive>`.
   It prints whether they are identical.
3. Replace it: `tapelib rebuild-catalog --root <archive> --replace`.
4. If the rebuild itself fails, the **journal** is damaged: the server will have gone
   read-only and named the segment. Do not delete journal files. Restore the journal dataset
   from the latest snapshot (`zfs rollback` on a clone, or from the replica), then rebuild.
   A broken chain link is reported, never skipped silently.
5. Start the server; check `tapelib_read_only 0`.

**Done when:** the rebuild reports identical, and the server is writable.
