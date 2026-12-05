# ADR 0009 — Protection levels computed from verified copies and failure domains
**Status:** accepted. **Decision:** spec §2.1: levels are a pure function of manifests,
verification events, locations and settings; copies count only while their verification is
current (§3.2). **Alternatives:** "copied = safe" (prior-art default, T9), stored status flags
(drift from truth, J7). **Consequences:** the safe-to-format answer is exactly reproducible.
