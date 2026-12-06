<script lang="ts">
	import { api, type Ingest } from '#lib/api.ts';
	import { levelText } from '#lib/format.ts';
	import { live } from '#lib/live.svelte.ts';

	let ingests = $state<Ingest[]>([]);
	let error = $state('');

	$effect(() => {
		void live.version;
		api
			.ingests()
			.then((i) => {
				ingests = i.sort((a, b) => b.id.localeCompare(a.id));
				error = '';
			})
			.catch((e) => (error = e.message));
	});

	// IDs start with their time (ULID-like): newest first is ID order.
	const when = (i: Ingest) => i.dir?.split('/').pop()?.split('_')[0] ?? '';
</script>

<h1>Ingests and imports</h1>
{#if error}<p class="error" role="alert">{error}</p>{/if}
<table data-testid="ingests">
	<thead><tr><th>When</th><th>Source</th><th>State</th><th>Protection</th><th>Notes</th></tr></thead>
	<tbody>
		{#each ingests as i (i.id)}
			<tr>
				<td>{when(i) || i.id.slice(0, 10)}</td>
				<td>{i.source_kind ?? '—'}</td>
				<td>{i.state}</td>
				<td>
					{#if i.level}<span class="level {i.level}">{levelText[i.level]}</span>{:else}—{/if}
				</td>
				<td>
					{#if i.reason}<span class="error">{i.reason}</span>{/if}
					{#if i.reduced_guarantee}<span class="muted">{i.reduced_guarantee}</span>{/if}
				</td>
			</tr>
		{:else}
			<tr><td colspan="5" class="muted">Nothing ingested yet.</td></tr>
		{/each}
	</tbody>
</table>
<p class="muted">A card may be formatted only when it shows <span class="level SafeToFormat">Safe to format</span> or better.</p>
