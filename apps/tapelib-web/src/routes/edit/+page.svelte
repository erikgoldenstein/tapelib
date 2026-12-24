<script lang="ts">
	import {
		api,
		ApiError,
		posterUrl,
		selectExportUrl,
		type Project,
		type RenderFailure,
		type SelectReel
	} from '#lib/api.ts';
	import { live } from '#lib/live.svelte.ts';

	let projects = $state<Project[]>([]);
	let waiting = $state<string[]>([]);
	let failures = $state<Record<string, RenderFailure>>({});
	let reels = $state<SelectReel[]>([]);
	let newReelName = $state('');
	let reelNotice = $state('');
	let applyLutOnRender = $state(true);
	let lastDeletedReel = $state<SelectReel | null>(null);
	let error = $state('');
	let sent = $state('');
	let edlRate = $state('25');
	let file = $state<File | null>(null);

	function fmtTc(sec: number): string {
		const s = Math.max(0, sec);
		const m = Math.floor(s / 60);
		return `${m}:${(s % 60).toFixed(1).padStart(4, '0')}`;
	}

	async function load() {
		try {
			const [ps, ws, fs, rs] = await Promise.all([
				api.projects(),
				api.renderJobs(),
				api.renderFailures().catch(() => [] as RenderFailure[]),
				api.selects().catch(() => [] as SelectReel[])
			]);
			projects = ps;
			waiting = ws;
			failures = Object.fromEntries(fs.map((f) => [f.project, f]));
			reels = rs;
		} catch (e) {
			error = (e as Error).message;
		}
	}

	async function createReel() {
		if (!newReelName.trim()) return;
		reelNotice = '';
		try {
			const created = await api.createSelect({ name: newReelName.trim(), items: [] });
			reels = [created, ...reels];
			newReelName = '';
		} catch (e) {
			error = (e as Error).message;
		}
	}

	async function removeReelItem(reel: SelectReel, itemId: string) {
		try {
			const updated = await api.updateSelect(reel.id, {
				items: (reel.items ?? []).filter((i) => i.id !== itemId)
			});
			reels = reels.map((r) => (r.id === updated.id ? updated : r));
		} catch (e) {
			error = (e as Error).message;
		}
	}

	async function moveReelItem(reel: SelectReel, idx: number, dir: -1 | 1) {
		const list = reel.items ?? [];
		const next = idx + dir;
		if (next < 0 || next >= list.length) return;
		const arr = [...list];
		[arr[idx], arr[next]] = [arr[next], arr[idx]];
		try {
			const updated = await api.updateSelect(reel.id, { items: arr });
			reels = reels.map((r) => (r.id === updated.id ? updated : r));
		} catch (e) {
			error = (e as Error).message;
		}
	}

	async function deleteReelById(reelId: string) {
		const target = reels.find((r) => r.id === reelId) ?? null;
		try {
			await api.deleteSelect(reelId);
			reels = reels.filter((r) => r.id !== reelId);
			if (target) {
				lastDeletedReel = target;
				reelNotice = `Deleted select reel "${target.name}".`;
			}
		} catch (e) {
			error = (e as Error).message;
		}
	}

	async function undoDeleteReel() {
		if (!lastDeletedReel) return;
		const saved = lastDeletedReel;
		try {
			const restored = await api.createSelect({
				name: saved.name,
				fps: saved.fps,
				items: saved.items ?? []
			});
			reels = [restored, ...reels];
			lastDeletedReel = null;
			reelNotice = `Restored select reel "${restored.name}".`;
		} catch (e) {
			error = (e as Error).message;
		}
	}

	async function queueReelRender(reel: SelectReel) {
		reelNotice = '';
		error = '';
		try {
			const p = await api.renderSelect(reel.id, { apply_lut: applyLutOnRender });
			reelNotice = `Queued full-res render for "${p.name}" (${p.assets.length} originals${applyLutOnRender ? ', with camera/project LUTs' : ''}).`;
			await load();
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

<section class="panel reels-panel" data-testid="select-reels">
	<div class="reel-head">
		<h2>Select Reels &amp; Timeline Export</h2>
		<form class="inline-form" onsubmit={(e) => { e.preventDefault(); createReel(); }}>
			<input type="text" bind:value={newReelName} placeholder="New select reel name…" aria-label="New select reel name" />
			<button type="submit" disabled={!newReelName.trim()}>Create reel</button>
		</form>
	</div>
	<p class="muted">Collect trimmed subclips or scene chapters on any clip's review page, then export straight to OpenTimelineIO (<code>.otio</code>) or FCP7 XML (<code>.xml</code>) with embedded markers — or queue a direct full-resolution render on your worker.</p>
	{#if reelNotice}
		<p class="undo-bar">
			<span>{reelNotice}</span>
			{#if lastDeletedReel}
				<button type="button" onclick={undoDeleteReel}>Undo delete</button>
			{/if}
		</p>
	{/if}
	{#if reels.length === 0}
		<p class="muted">No select reels yet.</p>
	{:else}
		<div class="reel-list">
			{#each reels as reel (reel.id)}
				{@const items = reel.items ?? []}
				<div class="reel-card">
					<div class="reel-card-head">
						<div>
							<strong>{reel.name}</strong>
							<span class="muted"> · {items.length} subclip(s)</span>
						</div>
						<div class="reel-actions">
							{#if items.length > 0}
								<label class="lut-toggle"><input type="checkbox" bind:checked={applyLutOnRender} /> Bake LUT</label>
								<a class="btn-link" href={selectExportUrl(reel.id, 'otio')} download>Export .otio</a>
								<a class="btn-link" href={selectExportUrl(reel.id, 'fcp7')} download>Export FCP7 .xml</a>
								<button type="button" class="primary" onclick={() => queueReelRender(reel)}>Render full-res</button>
							{/if}
							<button type="button" onclick={() => deleteReelById(reel.id)}>Delete</button>
						</div>
					</div>
					{#if items.length > 0}
						<ul class="subclip-list">
							{#each items as item, idx (item.id)}
								<li>
									<a href={`/review/${item.content_id}?t=${item.start_s.toFixed(1)}`} class="subclip-thumb">
										<img src={posterUrl(item.content_id, item.start_s, 160)} alt="" loading="lazy" />
									</a>
									<div class="subclip-info">
										<a href={`/review/${item.content_id}?t=${item.start_s.toFixed(1)}`}>{item.label || item.content_id.slice(0, 12)}</a>
										<div class="muted tabular">{fmtTc(item.start_s)} → {fmtTc(item.end_s)} ({(item.end_s - item.start_s).toFixed(1)}s)</div>
									</div>
									<div class="subclip-btns">
										<button type="button" disabled={idx === 0} onclick={() => moveReelItem(reel, idx, -1)} aria-label="Move up">↑</button>
										<button type="button" disabled={idx === items.length - 1} onclick={() => moveReelItem(reel, idx, 1)} aria-label="Move down">↓</button>
										<button type="button" onclick={() => removeReelItem(reel, item.id)} aria-label="Remove subclip">×</button>
									</div>
								</li>
							{/each}
						</ul>
					{/if}
				</div>
			{/each}
		</div>
	{/if}
</section>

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
	.reels-panel { margin-bottom: 1rem; }
	.reel-head, .reel-card-head { display: flex; justify-content: space-between; align-items: center; gap: 0.6rem; flex-wrap: wrap; }
	.reel-head h2 { margin: 0; }
	.reel-list { display: flex; flex-direction: column; gap: 0.75rem; margin-top: 0.6rem; }
	.reel-card { border: 1px solid var(--border); border-radius: 8px; padding: 0.7rem; background: var(--elevated); }
	.reel-actions { display: flex; gap: 0.45rem; align-items: center; flex-wrap: wrap; }
	.btn-link { padding: 0.32rem 0.65rem; border: 1px solid var(--border); border-radius: 7px; background: var(--panel); text-decoration: none; font-size: 0.85rem; }
	.subclip-list { list-style: none; padding: 0; margin: 0.6rem 0 0; display: flex; flex-direction: column; gap: 0.4rem; }
	.subclip-list li { display: flex; align-items: center; gap: 0.6rem; padding: 0.3rem; border-radius: 6px; background: var(--panel); }
	.subclip-thumb { width: 88px; aspect-ratio: 16 / 9; border-radius: 4px; overflow: hidden; flex-shrink: 0; background: #10100f; }
	.subclip-thumb img { width: 100%; height: 100%; object-fit: cover; display: block; }
	.subclip-info { flex: 1; min-width: 0; font-size: 0.86rem; }
	.subclip-btns { display: flex; gap: 0.25rem; }
	.undo-bar { display: flex; align-items: center; gap: 0.6rem; flex-wrap: wrap; }
	.lut-toggle { display: inline-flex; align-items: center; gap: 0.3rem; font-size: 0.82rem; color: var(--muted); }
</style>
