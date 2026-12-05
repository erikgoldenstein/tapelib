# ADR 0003 — Hashes: BLAKE3 identity, XXH64 for interchange
**Status:** accepted. **Decision:** content ID `blake3-s<size>-<hash>`; ASC MHL manifests also
carry XXH64 (the industry default, `docs/prior-art.md`); the exported hash list is `b3sum`
format. **Alternatives:** SHA-256 (slower, no gain here), XXH64 only (not collision-resistant
enough for identity), MD5 (broken). **Consequences:** every claim checkable with `b3sum` and
`ascmhl-debug` (Inv. 7); the size in the ID makes truncation visible.
