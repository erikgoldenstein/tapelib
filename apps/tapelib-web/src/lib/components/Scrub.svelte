<script lang="ts">
	// A proxy thumbnail that scrubs with the pointer (hover-scrub); falls back to a link to the
	// live-streaming review page when no prebuilt proxy exists yet.
	import { proxyUrl } from '#lib/api.ts';
	let { content, label }: { content: string; label: string } = $props();
	let video = $state<HTMLVideoElement>();
	let failed = $state(false);

	function scrub(e: PointerEvent) {
		const v = video;
		if (!v || !v.duration) return;
		const r = (e.currentTarget as HTMLElement).getBoundingClientRect();
		v.currentTime = Math.max(0, Math.min(1, (e.clientX - r.left) / r.width)) * v.duration;
	}
</script>

<div class="scrub" onpointermove={scrub} role="img" aria-label={`Preview of ${label}`}>
	{#if failed}
		<a class="live-link" href={`/review/${content}`}>Live stream →</a>
	{:else}
		<video bind:this={video} src={proxyUrl(content)} preload="metadata" muted onerror={() => (failed = true)}></video>
	{/if}
</div>

<style>
	.scrub {
		width: 12rem;
		aspect-ratio: 16 / 9;
		background: #111;
		border-radius: 6px;
		overflow: hidden;
		display: grid;
		place-items: center;
		flex-shrink: 0;
	}
	video { width: 100%; height: 100%; object-fit: contain; }
	.live-link {
		font-size: 0.8rem;
		color: #d8d7d2;
		text-decoration: none;
		padding: 0.25rem 0.55rem;
		border: 1px solid #3c3c38;
		border-radius: 999px;
	}
	.live-link:hover {
		color: #fff;
		border-color: var(--accent);
	}
</style>
