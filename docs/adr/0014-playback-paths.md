# ADR 0014 — Four playback paths, each for one situation

**Status:** accepted 2026-12-22 (records what is built and why each path exists).

**Context.** The review UI must play anything a card holds (H.264, H.265, ProRes, MPEG-TS from
FPV goggles) in a browser that plays only some of it. Four paths grew, and they looked like
duplication.

| Path | Endpoint | Made by | Used when |
|---|---|---|---|
| Proxy file | `GET /v1/derived/{cid}/{recipe}` (HTTP ranges) | worker, ahead of time (`h264-gop12-*`) | Scrubbing, checkout, most playback once the worker has run |
| Worker HLS | `/v1/derived/{cid}/{recipe}/index.m3u8`, byte ranges into one file | worker, ahead of time (`hls` recipe) | Long clips: adaptive, seekable, no server CPU at play time |
| On-demand HLS | `/v1/contents/{cid}/hls/{master,index}.m3u8`, `/hls/seg/{n}` | server, while playing (`tapelib hls-stream` subprocess) | Before the worker has made a proxy, at a chosen quality |
| Live fragmented MP4 | `/v1/contents/{cid}/stream?quality&start` | server, while playing (`tapelib live-stream`) | Fallback for clients without MSE/HLS, and seeks the HLS path cannot serve yet |

**Decision.** Keep all four, in that order of preference; the player (`apps/tapelib-web/src/lib/
player`) falls back down the list. The on-demand paths are bounded: transcodes share one
semaphore (`media::transcode_permits`), a new quality of the same clip stops the others, and a
busy server answers 503 instead of starting another encoder. Proxies are always preferred
because they cost nothing at play time and work offline after checkout.

**Consequences.** Four paths need four tests. The API suite fetches an on-demand HLS master,
playlist and segment and checks the MPEG-TS sync byte, and Playwright plays and seeks a real
H.265 TS file. Dropping a path needs the player's fallback order changed first.
