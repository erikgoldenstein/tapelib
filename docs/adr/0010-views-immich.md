# ADR 0010 — Views and Immich
**Status:** accepted (D3, D4). **Decision:** views are relative in-share symlinks by default,
block clones per view as an option; Immich indexes read-only originals and keeps its own dates
by default (`immich.dates = independent`). **Evidence:** `probe-samba-vm`. **Consequences:**
nothing ever writes into originals for presentation.
