# NAS lost (disks dead, machine stolen, fire)

**At risk:** everything only at home (level `Ingested`): recent ingests not yet replicated.
Cards and travel stores still holding them are the only other copy: **do not format any card**
until this runbook is done.

1. Stop agents from offering ingests to the dead server: they fall back to travel mode on
   their own; leave cards in the drawer.
2. Build the new NAS from the NixOS configuration (`services.tapelib-server`), new pool, same
   dataset layout (`originals`, `derived`, `journal`, `fixity`, `catalog`).
3. Restore the archive tree from the replica: `zfs send` the latest replicated snapshot of
   every dataset back (pull it from the replica host), or copy the offline disk with
   `tapelib replicate --root <offline-disk> --to <new root>` if the replica is gone too.
4. Check the restored tree before anything else:
   `tapelib restore-drill --from <new root> --sample 1` (every file against the signed hash
   list; `minisign -V -p hashlist.pub -m fixity/hashlist.b3` with the key you kept).
5. Rebuild the catalog from the restored journal *(server stopped)*:
   `tapelib rebuild-catalog --root <new root> --replace`.
6. Start the server. Agents sync their travel stores home; re-ingest every card still at
   hand (re-ingest is idempotent: known contents add provenance, nothing is duplicated).
7. Run a full fixity pass *(server stopped)*: `tapelib verify --config … --all`.

**Done when:** `tapelib_contents_by_level` has nothing below `SafeToFormat` that you can still
re-ingest, and `tapelib_location_failed_contents` is 0 everywhere.
