# ADR 0013 — The desktop app is native GPUI, not Tauri; the web UI stays the reference client

**Status:** accepted 2026-12-22 (records a decision already in the code; PLAN.md 5.4 said Tauri 2).

**Context.** PLAN.md 5.4 planned a Tauri 2 app embedding the agent, sharing the SvelteKit UI.
What was built is `apps/tapelib-desktop`: a native GPUI 0.3 workbench (separate Cargo workspace,
`nix/pkgs/tapelib-desktop.nix`) with its own views, plus `tapelib-workbench`, a UI-free crate
holding its state and API calls. So there are two UIs over the same v1 API, and until now the
desktop one ran in no CI job.

**Decision.**
1. Keep GPUI for the desktop. It plays footage through the same GStreamer stack as the server
   (no WebView codec gaps, notably H.265 and ProRes on Linux), and it reaches the NLE bridge
   (`docs/nle-bridge.md`) and local files without a WebView sandbox.
2. The **web UI is the reference client**: every journey (J0–J6) must be doable there, and it
   carries the Playwright e2e suite. The desktop app may add local-only conveniences (checkout
   to disk, NLE hand-off, offline review) and must not have workflows the web UI lacks.
3. Keep logic out of the views: anything the two UIs share (filters, grouping, wording of
   protection levels) lives in the server or in `tapelib-organize`, not in TypeScript or GPUI
   code. `tapelib-workbench` is tested without a display.
4. CI builds the desktop workspace and runs clippy and the `tapelib-workbench` tests
   (`.github/workflows/ci.yml`, job `desktop`).

**Consequences.** Two UIs cost more. Point 3 caps that cost, and point 4 keeps the desktop
building. Gate 5 ("J0–J6 through the desktop app") now reads "through the web UI, and through
the desktop app where it offers the journey". Mobile review stays a web concern (responsive
UI over WireGuard); no native mobile app is planned.

**Would change it.** If GPUI is abandoned upstream, or WebView codec support on Linux catches up,
reconsider Tauri wrapping the web UI and drop the second view layer.
