<script lang="ts">
	// A clip preview card: hover-scrubs a prebuilt proxy when available, and seamlessly displays
	// a cached on-demand JPEG poster frame (with a Live play badge) when no proxy exists yet.
	import { posterUrl, proxyUrl } from '#lib/api.ts';

	let { content, label }: { content: string; label: string } = $props();
	let video = $state<HTMLVideoElement>();
	let proxyFailed = $state(false);
	let posterFailed = $state(false);

	function scrub(e: PointerEvent) {
		const v = video;
		if (!v || !v.duration) return;
		const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
		v.currentTime = Math.max(0, Math.min(1, (e.clientX - r.left) / r.width)) * v.duration;
	}
</script>

<a class="scrub" href={`/review/${content}`} onpointermove={scrub} aria-label={`Preview of ${label}`}>
	{#if proxyFailed}
		{#if !posterFailed}
			<img
				src={posterUrl(content, undefined, 384)}
				alt={`Preview frame of ${label}`}
				loading="lazy"
				onerror={() => (posterFailed = true)}
			/>
			<span class="live-badge">▶ Live</span>
		{:else}
			<span class="live-link">Live stream →</span>
		{/if}
	{:else}
		<video
			bind:this={video}
			src={proxyUrl(content)}
			poster={posterUrl(content, undefined, 384)}
			preload="metadata"
			muted
			onerror={() => (proxyFailed = true)}
		></video>
	{/if}
</a>

<style>
	.scrub {
		position: relative;
		width: 12rem;
		aspect-ratio: 16 / 9;
		background: #111;
		border-radius: 6px;
		overflow: hidden;
		display: grid;
		place-items: center;
		flex-shrink: 0;
		text-decoration: none;
	}
	video,
	img {
		width: 100%;
		height: 100%;
		object-fit: cover;
		display: block;
	}
	.live-badge {
		position: absolute;
		right: 0.4rem;
		bottom: 0.4rem;
		font-size: 0.72rem;
		font-weight: 600;
		color: #fff;
		background: rgba(15, 15, 14, 0.78);
		padding: 0.12rem 0.45rem;
		border-radius: 999px;
		border: 1px solid rgba(255, 255, 255, 0.2);
	}
	.live-link {
		font-size: 0.8rem;
		color: #d8d7d2;
		padding: 0.25rem 0.55rem;
		border: 1px solid #3c3c38;
		border-radius: 999px;
	}
	.scrub:hover .live-badge {
		background: var(--accent);
		border-color: var(--accent);
	}
</style>
