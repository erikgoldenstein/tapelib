# ADR 0015 — Media work runs in an isolated `tapelib` subprocess (Invariant 14, clarified)

**Status:** accepted 2026-12-22; amends the wording of PLAN.md Invariant 14.

**Context.** Invariant 14 says "native at runtime, no per-job shelling out", aimed at external
tools (ffmpeg, exiftool) becoming runtime dependencies. But the server runs deep inspection,
posters and on-demand transcodes as `tapelib inspect|poster|hls-stream|live-stream`, child
processes of its own binary. Read literally, that breaks the invariant. In fact it serves the
invariant's purpose (no foreign tools) plus a stronger one: a demuxer crash or hang on a
damaged card file must not take down the process that holds the journal lock.

**Decision.** Invariant 14 reads: *No external programs at runtime. tapelib's own code may run
in a child process of its own binary (`tapelib <subcommand>`) to isolate untrusted parsing
(GStreamer demuxers and decoders) from the custody process. Such children get a timeout, are
killed with their parent, and their results are data only, never journal writes.*

**Consequences.** `media::tapelib_binary()` finds the sibling binary. Nix wraps it with the
GStreamer plugin path, and `TAPELIB_BIN` overrides it in tests. Concurrency is bounded (ADR
0014). Results are cached by content ID (bounded caches) because content never changes.
