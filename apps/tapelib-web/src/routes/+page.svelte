<script lang="ts">
	import { api, type Clip, type Shoot } from '#lib/api.ts';
	import { fmtDate, fmtDay, fileName } from '#lib/format.ts';
	import { live } from '#lib/live.svelte.ts';
	import Scrub from '#lib/components/Scrub.svelte';

	let shoots = $state<Shoot[]>([]);
	let clips = $state<Map<string, Clip>>(new Map());
	let error = $state('');
	let loading = $state(true);
	let open = $state<string | null>(null);
	let selected = $state<string[]>([]);
	let renaming = $state<string | null>(null);
	let newName = $state('');

	async function load() {
		try {
			const [s, c] = await Promise.all([api.shoots(), api.clips()]);
			shoots = s.sort((a, b) => b.start.localeCompare(a.start));
			clips = new Map(c.map((x) => [x.id, x]));
			error = '';
		} catch (e) {
			error = (e as Error).message;
		} finally {
			loading = false;
		}
	}

	$effect(() => {
		void live.version;
		load();
	});

	const title = (s: Shoot) => s.name ?? s.suggested_name ?? fmtDay(s.start);

	async function act(f: () => Promise<unknown>) {
		try {
			await f();
			error = '';
			await load();
		} catch (e) {
			error = (e as Error).message;
		}
	}

	const rename = (s: Shoot) =>
		act(async () => {
			await api.decide({ decision: 'rename', shoot: s.id, name: newName.trim() });
			renaming = null;
		});
	const merge = () =>
		act(async () => {
			await api.decide({ decision: 'merge', shoots: selected });
			selected = [];
		});
	const split = (s: Shoot, c: Clip) => act(() => api.decide({ decision: 'split', shoot: s.id, at: c.time! }));
	const toggle = (id: string) =>
		(selected = selected.includes(id) ? selected.filter((x) => x !== id) : [...selected, id]);
</script>

<h1>Shoots</h1>

{#if error}<p class="error" role="alert">{error}</p>{/if}

{#if selected.length > 1}
	<p class="bar">
		{selected.length} shoots selected
		<button class="primary" onclick={merge}>Merge into one shoot</button>
		<button onclick={() => (selected = [])}>Clear</button>
	</p>
{/if}

{#if loading}
	<p class="muted">Loading…</p>
{:else if shoots.length === 0}
	<p class="muted">No shoots yet. Insert a card: the agent ingests it and the shoots appear here.</p>
{/if}

<ul class="shoots">
	{#each shoots as s (s.id)}
		<li class="panel" data-testid="shoot">
			<div class="head">
				<input type="checkbox" aria-label={`Select ${title(s)}`} checked={selected.includes(s.id)} onchange={() => toggle(s.id)} />
				{#if renaming === s.id}
					<form onsubmit={(e) => { e.preventDefault(); rename(s); }}>
						<input aria-label="Shoot name" bind:value={newName} />
						<button class="primary" disabled={!newName.trim()}>Save</button>
						<button type="button" onclick={() => (renaming = null)}>Cancel</button>
					</form>
				{:else}
					<button class="title" onclick={() => (open = open === s.id ? null : s.id)} aria-expanded={open === s.id}>
						<strong>{title(s)}</strong>
					</button>
					<button class="small" onclick={() => { renaming = s.id; newName = s.name ?? s.suggested_name ?? ''; }}>Rename</button>
				{/if}
			</div>
			<p class="muted meta">
				{fmtDate(s.start)} – {fmtDate(s.end)} · {s.clips.length} clips · {s.devices.join(', ')}
				{#if !s.name && s.suggested_name}· suggested name{/if}
			</p>
			{#if open === s.id}
				<ul class="clips">
					{#each s.clips as id, i (id)}
						{@const c = clips.get(id)}
						{#if c}
							<li>
								<Scrub content={c.id} label={fileName(c.primary)} />
								<div>
									<a href={`/review/${c.id}`}>{fileName(c.primary)}</a>
									<div class="muted">{fmtDate(c.time)} · {c.device ?? 'unknown device'}</div>
									<div class="muted">
										time: {c.confidence}{c.duration_s ? ` · ${c.duration_s.toFixed(1)} s` : ''}
										{#if c.sidecars.length} · {c.sidecars.length} sidecar(s){/if}
									</div>
									<div class="clip-actions">
										<a class="small-link" href={`/review/${c.id}`}>Play &amp; all metadata →</a>
										{#if i > 0 && c.time}
											<button class="small" onclick={() => split(s, c)}>Split here</button>
										{/if}
									</div>
								</div>
							</li>
						{/if}
					{/each}
				</ul>
			{/if}
		</li>
	{/each}
</ul>

<style>
	.shoots, .clips { list-style: none; padding: 0; margin: 0; display: grid; gap: 0.75rem; }
	.head { display: flex; align-items: center; gap: 0.6rem; flex-wrap: wrap; }
	.title { border: none; background: none; padding: 0; font-size: 1.05rem; text-align: left; }
	.small { font-size: 0.8rem; padding: 0.15rem 0.5rem; }
	.meta { margin: 0.3rem 0 0; }
	.clips { margin-top: 0.8rem; }
	.clips li { display: flex; gap: 0.8rem; align-items: flex-start; }
	.clip-actions { display: flex; gap: 0.6rem; align-items: center; margin-top: 0.25rem; }
	.small-link { font-size: 0.82rem; }
	.bar { display: flex; gap: 0.6rem; align-items: center; }
	form { display: flex; gap: 0.4rem; }
</style>
