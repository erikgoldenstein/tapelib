# Replica lost

**At risk:** nothing yet, but every content drops below `SafeToFormat` once the replica's
verifications age out (`max_age_days`). Cards ingested meanwhile stay `Ingested`: keep them.

1. Confirm it on the metrics: `tapelib_location_oldest_verification_seconds{location="replica"}`
   grows, `tapelib_contents_by_level{level="SafeToFormat"}` falls.
2. Make sure the offline disk is current: plug it in,
   `tapelib replicate --root <archive> --to <disk>`, then
   `tapelib-verifier --tree <disk> --location offline-1 --public hashlist.pub …`.
3. Build the new replica (NixOS, ZFS, the replication module, `tapelib-verifier` with its
   `verifier:replica` certificate and the kept `hashlist.pub`).
4. Full initial replication (zrepl/syncoid pull), then a full verify on the replica.
   Nothing counts until the verifier reports.

**Done when:** `tapelib_location_current_contents{location="replica"}` equals
`tapelib_contents`.
