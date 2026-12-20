<script lang="ts">
	// A proxy thumbnail that scrubs with the pointer (hover-scrub).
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
		<span class="muted">no proxy yet</span>
	{:else}
		<video bind:this={video} src={proxyUrl(content)} preload="metadata" muted onerror={() => (failed = true)}></video>
	{/if}
</div>

<style>
	.scrub { width: 12rem; aspect-ratio: 16 / 9; background: #000; border-radius: 6px; overflow: hidden; display: grid; place-items: center; }
	video { width: 100%; height: 100%; object-fit: contain; }
	span { font-size: 0.8rem; }
</style>
