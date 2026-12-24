<script lang="ts">
	import { api, ApiError, type Project, type RenderFailure } from '#lib/api.ts';
	import { live } from '#lib/live.svelte.ts';

	let projects = $state<Project[]>([]);
	let waiting = $state<string[]>([]);
	let failures = $state<Record<string, RenderFailure>>({});
	let error = $state('');
	let sent = $state('');
	let edlRate = $state('25');
	let file = $state<File | null>(null);

	async function load() {
		try {
			const [ps, ws, fs] = await Promise.all([
				api.projects(),
				api.renderJobs(),
				api.renderFailures().catch(() => [] as RenderFailure[])
			]);
			projects = ps;
			waiting = ws;
			failures = Object.fromEntries(fs.map((f) => [f.project, f]));
		} catch (e) {
			error = (e as Error).message;
		}
	}
	$effect(() => {
		void live.library;
		load();
	});

	function formatOf(f: File): string | null {
		const ext = f.name.split('.').pop()?.toLowerCase();
		if (ext === 'otio') return 'otio';
		if (ext === 'xml') return 'fcp7';
		if (ext === 'edl') return `edl:${edlRate}`;
		return null;
	}

	async function send() {
		if (!file) return;
		const fmt = formatOf(file);
		if (!fmt) {
			error = 'Send an OpenTimelineIO (.otio), FCP7 XML (.xml) or CMX EDL (.edl) export.';
			return;
		}
		try {
			const p = await api.send(file, fmt);
			sent = `${p.name}: ${p.assets.length} originals resolved; the render is queued.`;
			error = '';
			await load();
		} catch (e) {
			sent = '';
			// The server lists every reference it could not resolve.
			error = e instanceof ApiError ? `Refused: ${e.message}` : (e as Error).message;
		}
	}
</script>

<h1>Edit and render</h1>
<section class="panel">
	<h2>Send an edit</h2>
	<p class="muted">Export the timeline from your editor (cut on the checked-out proxies). Every clip must resolve to an original, or nothing is stored.</p>
	<form onsubmit={(e) => { e.preventDefault(); send(); }}>
		<input type="file" accept=".otio,.xml,.edl" aria-label="Project file" onchange={(e) => (file = (e.currentTarget as HTMLInputElement).files?.[0] ?? null)} />
		{#if file?.name.toLowerCase().endsWith('.edl')}
			<label>EDL frame rate <input bind:value={edlRate} size="6" /></label>
		{/if}
		<button class="primary" disabled={!file}>Send</button>
	</form>
	{#if sent}<p data-testid="sent">{sent}</p>{/if}
	{#if error}<p class="error" role="alert">{error}</p>{/if}
</section>

<h2>Projects</h2>
<table>
	<thead><tr><th>Name</th><th>Format</th><th>Originals</th><th>Render</th></tr></thead>
	<tbody>
		{#each projects as p (p.project)}
			<tr>
				<td>{p.name}</td>
				<td>{p.format}</td>
				<td>{p.assets.length}</td>
				<td>
					{#if failures[p.project]}
						{@const f = failures[p.project]}
						<span class="error">Failed ({f.attempts}× on {f.worker}): {f.error}</span>
					{:else if waiting.includes(p.project)}
						<span class="muted">waiting for the render node</span>
					{:else}
						<a href={`/v1/renders/${p.project}`} download>download</a>
					{/if}
				</td>
			</tr>
		{:else}
			<tr><td colspan="4" class="muted">No projects sent yet.</td></tr>
		{/each}
	</tbody>
</table>
<p class="muted">To edit, open a shoot (or select clips in a search) on <a href="/">Shoots</a> and choose <strong>Check out for editing</strong>: the proxies are written to a folder you pick and work offline from there.</p>

<style>
	form { display: flex; gap: 0.6rem; align-items: center; flex-wrap: wrap; }
</style>
