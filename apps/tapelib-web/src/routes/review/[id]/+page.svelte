<script lang="ts">
	// Review one clip on its proxy: J/K/L shuttle, ←/→ frame steps, Space play/pause.
	import { page } from '$app/state';
	import { api, proxyUrl, type Clip } from '#lib/api.ts';
	import { fmtDate, fileName } from '#lib/format.ts';

	const id = $derived(page.params.id ?? '');
	let clip = $state<Clip | null>(null);
	let video = $state<HTMLVideoElement>();
	let rate = $state(0);
	const fps = 25;

	$effect(() => {
		api.clips().then((cs) => (clip = cs.find((c) => c.id === id) ?? null));
	});

	function key(e: KeyboardEvent) {
		const v = video;
		if (!v || (e.target as HTMLElement).tagName === 'INPUT') return;
		switch (e.key) {
			case 'k':
			case ' ':
				e.preventDefault();
				rate = 0;
				v.pause();
				break;
			case 'l':
				rate = rate <= 0 ? 1 : Math.min(rate * 2, 8);
				v.playbackRate = rate;
				v.play();
				break;
			case 'j':
				// Browsers cannot play backwards: step back in jumps instead.
				rate = 0;
				v.pause();
				v.currentTime = Math.max(0, v.currentTime - 1);
				break;
			case 'ArrowRight':
				v.pause();
				v.currentTime += 1 / fps;
				break;
			case 'ArrowLeft':
				v.pause();
				v.currentTime = Math.max(0, v.currentTime - 1 / fps);
				break;
		}
	}
</script>

<svelte:window onkeydown={key} />

<p><a href="/">← Shoots</a></p>
{#if clip}
	<h1>{fileName(clip.primary)}</h1>
	<p class="muted">{fmtDate(clip.time)} · {clip.device ?? 'unknown device'} · time {clip.confidence}</p>
{/if}
<!-- svelte-ignore a11y_media_has_caption -->
<video bind:this={video} src={proxyUrl(id)} controls preload="auto"></video>
<p class="muted">Keys: J back · K pause · L play (again: faster) · ← → one frame</p>
{#if clip?.sidecars.length}
	<h2>Sidecars</h2>
	<ul>
		{#each clip.sidecars as [path] (path)}<li>{path}</li>{/each}
	</ul>
{/if}

<style>
	video { width: 100%; max-height: 70vh; background: #000; border-radius: 8px; }
</style>
