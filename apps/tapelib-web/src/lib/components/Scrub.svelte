<script module lang="ts">
	interface SpriteSheetInfo {
		url: string;
		cols: number;
		rows: number;
		count: number;
	}

	const MAX_CACHED_SPRITES = 48;
	const spriteCache = new Map<string, SpriteSheetInfo | null>();
	const inFlight = new Map<string, Promise<SpriteSheetInfo | null>>();

	function cachePut(key: string, val: SpriteSheetInfo | null) {
		if (spriteCache.has(key)) spriteCache.delete(key);
		spriteCache.set(key, val);
		while (spriteCache.size > MAX_CACHED_SPRITES) {
			const oldest = spriteCache.keys().next().value;
			if (!oldest) break;
			const entry = spriteCache.get(oldest);
			if (entry?.url) URL.revokeObjectURL(entry.url);
			spriteCache.delete(oldest);
		}
	}

	async function loadSprite(content: string, url: string): Promise<SpriteSheetInfo | null> {
		if (spriteCache.has(content)) return spriteCache.get(content) ?? null;
		const existing = inFlight.get(content);
		if (existing) return existing;

		const p = (async () => {
			try {
				const res = await fetch(url);
				if (!res.ok) {
					cachePut(content, null);
					return null;
				}
				const cols = Math.max(1, Number(res.headers.get('x-sprite-cols') ?? 4) || 4);
				const rows = Math.max(1, Number(res.headers.get('x-sprite-rows') ?? 4) || 4);
				const count = Math.max(1, Math.min(cols * rows, Number(res.headers.get('x-sprite-count') ?? cols * rows) || cols * rows));
				const blob = await res.blob();
				if (!blob.size) {
					cachePut(content, null);
					return null;
				}
				const info: SpriteSheetInfo = { url: URL.createObjectURL(blob), cols, rows, count };
				cachePut(content, info);
				return info;
			} catch {
				return null;
			} finally {
				inFlight.delete(content);
			}
		})();

		inFlight.set(content, p);
		return p;
	}
</script>

<script lang="ts">
	// Clip preview card matching tapelib-desktop: lightweight cached JPEG poster at rest,
	// then after hovering >= 1s fetches one compact sprite contact sheet and scrubs smoothly
	// at 60fps in pure CSS with zero extra requests.
	import { onDestroy } from 'svelte';
	import { posterUrl, spriteUrl } from '#lib/api.ts';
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
	let loadingSprite = $state(false);
	let sprite = $state<SpriteSheetInfo | null>(null);
	let dwellTimer: ReturnType<typeof setTimeout> | null = null;
	let hovered = false;

	function clearTimer() {
		if (dwellTimer !== null) {
			clearTimeout(dwellTimer);
			dwellTimer = null;
		}
	}

	onDestroy(clearTimer);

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
			if (!sprite) {
				loadingSprite = true;
				void loadSprite(content, spriteUrl(content, 220, 16)).then((loaded) => {
					loadingSprite = false;
					if (hovered) sprite = loaded;
				});
			}
		}, HOVER_DELAY_MS);
	}

	function onMove(e: PointerEvent) {
		hoverRatio = ratioFromEvent(e);
	}

	function onLeave() {
		hovered = false;
		clearTimer();
		scrubActive = false;
		loadingSprite = false;
	}

	const tileStyle = $derived.by(() => {
		if (!scrubActive || !sprite) return null;
		const { cols, rows, count, url } = sprite;
		const idx = Math.min(count - 1, Math.floor(Math.min(0.999999, Math.max(0, hoverRatio)) * count));
		const col = idx % cols;
		const row = Math.floor(idx / cols);
		const posX = cols > 1 ? (col / (cols - 1)) * 100 : 0;
		const posY = rows > 1 ? (row / (rows - 1)) * 100 : 0;
		return `background-image:url("${url}");background-size:${cols * 100}% ${rows * 100}%;background-position:${posX}% ${posY}%`;
	});

	const pct = $derived(Math.round(hoverRatio * 100));
	const badgeText = $derived.by(() => {
		if (loadingSprite && !sprite) return 'Loading preview…';
		if (durationS && durationS > 0) return `${fmtDuration(hoverRatio * durationS)} · ${pct}%`;
		return `${pct}%`;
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
	{#if tileStyle}
		<div class="sprite-frame" data-testid="scrub-sprite" style={tileStyle}></div>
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
	}
	img {
		object-fit: cover;
	}
	.sprite-frame {
		background-repeat: no-repeat;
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
