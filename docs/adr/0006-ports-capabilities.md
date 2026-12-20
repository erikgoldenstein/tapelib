# ADR 0006 — Ports with declared capabilities
**Status:** accepted. **Decision:** traits in `tapelib-ports`, adapters in their own crates, a
conformance suite per port (spec §8); adapters declare capabilities, a probe checks them
(S4.1), the core lowers guarantees instead of assuming. **Alternatives:** dynamic plugins
(ABI, safety), one hard-coded stack (Inv. 15). **Consequences:** every backend difference is
explicit and tested.
