# ADR 0011 — Simulation first
**Status:** accepted. **Decision:** every feature runs in NixOS VM tests built from the same
modules as production, with synthetic carriers from `tapelib-testkit`, before real
infrastructure. **Alternatives:** test on the real NAS (risk to footage), mocks only (miss
kernel, ZFS and Samba behaviour). **Consequences:** fault knobs (yank, power cut, dm-flakey,
ENOSPC) are first-class; Phase R compares simulation with hardware.
