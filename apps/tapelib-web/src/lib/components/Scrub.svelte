<script module lang="ts">
	interface ScrubSet {
		total: number;
		loaded: number;
		done: boolean;
		frames: (string | null)[];
	}

	interface StreamFrameMsg {
		index: number;
		total: number;
		jpeg_b64: string;
	}

	const SCRUB_FRAMES = 20;
	const MAX_CACHED_SETS = 48;
	const scrubCache = new Map<string, ScrubSet>();
	const listeners = new Map<string, Set<(set: ScrubSet) => void>>();
	const inFlight = new Set<string>();

	function notify(content: string, set: ScrubSet) {
		const subs = listeners.get(content);
		if (!subs) return;
		for (const fn of subs) fn(set);
	}

	function subscribe(content: string, fn: (set: ScrubSet) => void): () => void {
		let subs = listeners.get(content);
		if (!subs) {
			subs = new Set();
			listeners.set(content, subs);
		}
		subs.add(fn);
		const existing = scrubCache.get(content);
		if (existing) fn(existing);
		return () => {
			subs?.delete(fn);
			if (subs?.size === 0) listeners.delete(content);
		};
	}

	function cacheTouch(content: string, set: ScrubSet) {
		if (scrubCache.has(content)) scrubCache.delete(content);
		scrubCache.set(content, set);
		while (scrubCache.size > MAX_CACHED_SETS) {
			const oldest = scrubCache.keys().next().value;
			if (!oldest || inFlight.has(oldest)) break;
			scrubCache.delete(oldest);
		}
	}

	function nearestFrameUrl(set: ScrubSet, ratio: number): string | null {
		if (set.loaded === 0 || set.frames.length === 0) return null;
		const total = set.frames.length;
		const target = Math.min(total - 1, Math.floor(Math.min(0.999999, Math.max(0, ratio)) * total));
		if (set.frames[target]) return set.frames[target];
		for (let d = 1; d < total; d++) {
			if (target - d >= 0 && set.frames[target - d]) return set.frames[target - d];
			if (target + d < total && set.frames[target + d]) return set.frames[target + d];
		}
		return null;
	}

	async function startScrubStream(content: string, url: string): Promise<void> {
		const existing = scrubCache.get(content);
		if (existing?.done || inFlight.has(content)) return;
		inFlight.add(content);

		const set: ScrubSet = existing ?? {
			total: SCRUB_FRAMES,
			loaded: 0,
			done: false,
			frames: Array(SCRUB_FRAMES).fill(null)
		};
		cacheTouch(content, set);

		try {
			const res = await fetch(url);
			if (!res.ok || !res.body) {
				set.done = true;
				notify(content, { ...set });
				return;
			}
			const reader = res.body.getReader();
			const decoder = new TextDecoder();
			let buf = '';
			while (true) {
				const { done, value } = await reader.read();
				if (done) break;
				buf += decoder.decode(value, { stream: true });
				let nl: number;
				while ((nl = buf.indexOf('\n')) >= 0) {
					const line = buf.slice(0, nl).trim();
					buf = buf.slice(nl + 1);
					if (!line) continue;
					try {
						const msg = JSON.parse(line) as StreamFrameMsg;
						if (typeof msg.index !== 'number' || !msg.jpeg_b64) continue;
						const total = Math.max(1, msg.total || SCRUB_FRAMES);
						if (set.frames.length !== total) {
							const resized: (string | null)[] = Array(total).fill(null);
							for (let i = 0; i < Math.min(set.frames.length, total); i++) {
								resized[i] = set.frames[i];
							}
							set.frames = resized;
							set.total = total;
						}
						if (msg.index >= 0 && msg.index < set.frames.length) {
							if (set.frames[msg.index] === null) set.loaded += 1;
							set.frames[msg.index] = `data:image/jpeg;base64,${msg.jpeg_b64}`;
							notify(content, { ...set });
						}
					} catch {
						// Ignore malformed line
					}
				}
			}
			set.done = true;
			notify(content, { ...set });
		} catch {
			set.done = true;
			notify(content, { ...set });
		} finally {
			inFlight.delete(content);
		}
	}
</script>

<script lang="ts">
	// Progressive 5% (20-frame) hover-scrub preview matching tapelib-desktop:
	// shows a lightweight cached JPEG poster at rest, then after hovering >= 1s streams
	// individual 5%-spaced frames one by one (25% -> 10% -> 5% on indexed long clips,
	// single-pass sequential on short/MPEG-TS clips) and refines live under the cursor!
	import { onDestroy } from 'svelte';
	import { posterUrl, scrubStreamUrl } from '#lib/api.ts';
	import { fmtDuration } from '#lib/format.ts';

	const HOVER_DELAY_MS = 1000;

	let {
		content,
		label,
		durationS = null,
		href = null,
		fullBleed = false
	}: {
		content: string;
		label: string;
		durationS?: number | null;
		href?: string | null;
		fullBleed?: boolean;
	} = $props();

	let posterFailed = $state(false);
	let hoverRatio = $state(0);
	let scrubActive = $state(false);
	let scrubSet = $state<ScrubSet | null>(null);
	let dwellTimer: ReturnType<typeof setTimeout> | null = null;
	let unsub: (() => void) | null = null;
	let hovered = false;

	function clearTimer() {
		if (dwellTimer !== null) {
			clearTimeout(dwellTimer);
			dwellTimer = null;
		}
	}

	onDestroy(() => {
		clearTimer();
		unsub?.();
		unsub = null;
	});

	function ratioFromEvent(e: PointerEvent): number {
		const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
		if (r.width <= 0) return 0;
		return Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
	}

	function onEnter(e: PointerEvent) {
		hovered = true;
		hoverRatio = ratioFromEvent(e);
		clearTimer();
		dwellTimer = setTimeout(() => {
			dwellTimer = null;
			if (!hovered) return;
			scrubActive = true;
			if (!unsub) {
				unsub = subscribe(content, (next) => {
					scrubSet = next;
				});
			}
			void startScrubStream(content, scrubStreamUrl(content, 240, SCRUB_FRAMES));
		}, HOVER_DELAY_MS);
	}

	function onMove(e: PointerEvent) {
		hoverRatio = ratioFromEvent(e);
	}

	function onLeave() {
		hovered = false;
		clearTimer();
		scrubActive = false;
	}

	const activeFrameUrl = $derived(
		scrubActive && scrubSet ? nearestFrameUrl(scrubSet, hoverRatio) : null
	);

	const pct = $derived(Math.round(hoverRatio * 100));
	const badgeText = $derived.by(() => {
		const loaded = scrubSet?.loaded ?? 0;
		const total = scrubSet?.total ?? SCRUB_FRAMES;
		const streaming = !scrubSet?.done;
		if (streaming && loaded === 0) return 'Loading preview…';
		const timePart =
			durationS && durationS > 0 ? `${fmtDuration(hoverRatio * durationS)} · ${pct}%` : `${pct}%`;
		return streaming && loaded < total ? `${timePart} (${loaded}/${total})` : timePart;
	});
</script>

<a
	class="scrub"
	class:full-bleed={fullBleed}
	href={href ?? `/review/${content}`}
	data-testid="clip-scrub"
	onpointerenter={onEnter}
	onpointermove={onMove}
	onpointerleave={onLeave}
	aria-label={`Preview of ${label}`}
>
	{#if activeFrameUrl}
		<img
			class="sprite-frame"
			data-testid="scrub-sprite"
			src={activeFrameUrl}
			alt={`Scrub preview of ${label}`}
		/>
	{:else if !posterFailed}
		<img
			src={posterUrl(content, undefined, fullBleed ? 360 : 280)}
			alt={`Preview frame of ${label}`}
			loading="lazy"
			onerror={() => (posterFailed = true)}
		/>
	{:else}
		<span class="live-link">Preview →</span>
	{/if}

	{#if scrubActive}
		<span class="scrub-badge" data-testid="scrub-badge">{badgeText}</span>
		<span class="scrub-track" aria-hidden="true">
			<span class="scrub-fill" style={`width:${Math.max(2, pct)}%`}></span>
		</span>
	{:else if fullBleed && durationS && durationS > 0}
		<span class="dur-badge tabular">{fmtDuration(durationS)}</span>
	{/if}
</a>

<style>
	.scrub {
		position: relative;
		width: 13.5rem;
		aspect-ratio: 16 / 9;
		background: #10100f;
		border-radius: 6px;
		overflow: hidden;
		display: grid;
		place-items: center;
		flex-shrink: 0;
		text-decoration: none;
		border: 1px solid var(--line);
	}
	.scrub.full-bleed {
		width: 100%;
		border: none;
		border-radius: 0;
	}
	.dur-badge {
		position: absolute;
		right: 0.35rem;
		bottom: 0.35rem;
		font-size: 0.68rem;
		font-weight: 600;
		font-variant-numeric: tabular-nums;
		color: #f3f2ed;
		background: rgba(12, 12, 11, 0.76);
		padding: 0.06rem 0.34rem;
		border-radius: 4px;
		pointer-events: none;
		line-height: 1.3;
	}
	img,
	.sprite-frame {
		width: 100%;
		height: 100%;
		display: block;
		object-fit: cover;
	}
	.scrub-badge {
		position: absolute;
		right: 0.35rem;
		bottom: 0.45rem;
		font-size: 0.68rem;
		font-weight: 600;
		font-variant-numeric: tabular-nums;
		color: #fff;
		background: rgba(18, 18, 16, 0.88);
		padding: 0.1rem 0.42rem;
		border-radius: 4px;
		border: 1px solid var(--line);
		pointer-events: none;
	}
	.scrub-track {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		height: 3px;
		background: rgba(40, 40, 38, 0.9);
		pointer-events: none;
	}
	.scrub-fill {
		display: block;
		height: 100%;
		background: var(--accent);
	}
	.live-link {
		font-size: 0.78rem;
		color: var(--muted);
		padding: 0.25rem 0.55rem;
		border: 1px solid var(--border);
		border-radius: 999px;
	}
</style>
