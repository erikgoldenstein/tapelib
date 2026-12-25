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
   (`tape replicate` publishes a complete immutable generation under `<new root>/generations/`
   with `CURRENT`, `originals/`, `journal/`, and matching `fixity/` hash lists. If the offline
   disk has a damaged ingest, `tape replicate` aborts without modifying `<new root>`; run
   `tape salvage --root <offline-disk> --to <new root>` instead to preserve the verified journal
   prefix under `<new root>/salvage/journal/`, copy intact full ingests into
   `<new root>/salvage/originals/`, and rescue intact files from partially damaged ingests into
   `<new root>/salvage/partial/`, then jump straight to step 6.)
4. **Complete restore path** (skipped on a partial salvage until after step 6): authenticate the
   restored hash lists with your separately retained public key before trusting them, then run a
   restore drill before reconnecting agents:
   `minisign -V -p /path/to/saved/hashlist.pub -m <new root>/fixity/hashlist.b3`
   `minisign -V -p /path/to/saved/hashlist.pub -m <new root>/fixity/hashlist.ids`
   `tape restore-drill --from <new root> --sample 1`
5. **Complete restore path:** rebuild the catalog from the restored generation's authoritative
   journal *(server stopped)*:
   `tape rebuild-catalog --root <new root> --replace`.
   When you open the restored archive in step 7/8 (`tape verify` or `tapelib-server`), tapelib
   automatically promotes it from a generation-based backup into a writable primary archive
   (syncing the committed generation's journal and retiring `CURRENT` to
   `generations/PROMOTED_FROM`) so all subsequent ingests and backups use the live journal head.
   Note: until Stage 1.5 journals selects, markers, and LUTs, restore any human-authored
   `derived/workbench/` and `derived/luts/` files from your secondary backup as well.
6. **Partial salvage or older-journal path:** if the restored `originals/` contains sealed
   ingests that are newer than the restored `journal/` (for example, `syncoid` snapshotted
   `originals` slightly after `journal` or an older backup predated journal replication), OR
   `tape salvage` saved healthy/partial ingests under `<new root>/salvage/`,
   `tapelib-server` will leave unknown folders untouched and open **read-only**. Verify every
   surviving file uncached against its `manifest.jsonl` and adopt those ingests into `originals/`
   and the journal *(server stopped)*:
   `tape adopt-sealed --config /etc/tapelib/server.toml`.
   Then run `tape restore-drill --from <new root> --sample 1` against the newly generated lists.
   (If a specific content on a live archive is permanently unrecoverable with no backup copy
   anywhere, record `tape declare-loss --config /etc/tapelib/server.toml --content <cid> --reason "..."`
   so future backups of healthy footage can proceed while keeping the loss durably audited.)
7. Run a full offline fixity pass *(server still stopped, before reconnecting agents)*:
   `tape verify --config /etc/tapelib/server.toml --all`.
8. Start `tapelib-server`. Agents sync their travel stores home; re-ingest every card still at
   hand (re-ingest is idempotent: known contents add provenance, nothing is duplicated).

**Done when:** `tapelib_read_only` is 0, `tapelib_contents_by_level` has nothing below
`SafeToFormat` that you can still re-ingest, and `tapelib_location_failed_contents` is 0
everywhere.
