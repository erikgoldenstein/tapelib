# ADR 0008 — Immutability: snapshot + hold, readonly as a guard
**Status:** accepted; VM-probed (OpenZFS 2.4). **Decision:** each seal takes a held snapshot;
datasets `readonly=on` and `atime=off`; daily seal check with `zfs diff` and `written@` (S1.5).
**Alternatives:** `chattr +i` (works, but per file and removable by root), WORM appliances.
**Consequences:** the real guarantee is the held snapshot; `readonly` is reversible and watched.
**Evidence:** `probe-zfs-vm` (atime=on dirties `written@`).
