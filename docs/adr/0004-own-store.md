# ADR 0004 — Own store on git-annex's model, not git-annex itself
**Status:** accepted. **Context:** git-annex has location tracking, `numcopies`, fsck. **Decision:**
reuse its ideas (self-describing keys, location log, numcopies, time-limited fsck), not the tool.
**Alternatives:** embed git-annex (symlinked work trees break plain-file originals, Inv. 11;
git log scaling; Haskell). **Consequences:** more own code, covered by the journal (0005) and
conformance suites.
