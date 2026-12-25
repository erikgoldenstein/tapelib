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
   `tape replicate --root <offline-disk> --to <new root>` if the replica is gone too.
   (`tape replicate` copies sealed `originals/`, a consistent verified prefix of `journal/`,
   and matching `fixity/` hash lists. If the offline disk has a damaged ingest, `tape replicate`
   skips and names it while still copying every healthy ingest; salvage the healthy restored
   ingests in step 6 with `tape adopt-sealed`.)
4. Authenticate the restored hash lists with your separately retained public key before trusting them, then run a restore drill before reconnecting agents:
   `minisign -V -p /path/to/saved/hashlist.pub -m <new root>/fixity/hashlist.b3`
   `minisign -V -p /path/to/saved/hashlist.pub -m <new root>/fixity/hashlist.ids`
   `tape restore-drill --from <new root> --sample 1`
5. Rebuild the catalog from the restored journal *(server stopped)*:
   `tape rebuild-catalog --root <new root> --replace`.
   Note: until Stage 1.5 journals selects, markers, and LUTs, restore any human-authored
   `derived/workbench/` and `derived/luts/` files from your secondary backup as well.
6. If the restored `originals/` contains sealed ingests that are newer than the restored
   `journal/` (for example, `syncoid` snapshotted `originals` slightly after `journal`, an
   older backup predated journal replication, or a partial salvage skipped a damaged ingest),
   `tapelib-server` will leave those folders untouched and open **read-only**. Verify every
   file against its `manifest.jsonl` and adopt those ingests into the journal *(server stopped)*:
   `tape adopt-sealed --config /etc/tapelib/server.toml`.
7. Run a full offline fixity pass *(server still stopped, before reconnecting agents)*:
   `tape verify --config /etc/tapelib/server.toml --all`.
8. Start `tapelib-server`. Agents sync their travel stores home; re-ingest every card still at
   hand (re-ingest is idempotent: known contents add provenance, nothing is duplicated).

**Done when:** `tapelib_read_only` is 0, `tapelib_contents_by_level` has nothing below
`SafeToFormat` that you can still re-ingest, and `tapelib_location_failed_contents` is 0
everywhere.
