<script lang="ts">
	import { api, type ClockPeriod } from '#lib/api.ts';
	import { live } from '#lib/live.svelte.ts';

	let periods = $state<ClockPeriod[]>([]);
	let error = $state('');
	let form = $state({ device: '', from: '', offset_s: '0', tz: Intl.DateTimeFormat().resolvedOptions().timeZone });

	$effect(() => {
		void live.library;
		api.clockPeriods().then((p) => (periods = p)).catch((e) => (error = e.message));
	});

	const secs = (d: string) => {
		const m = /^(-)?PT(?:(\d+)H)?(?:(\d+)M)?(?:([\d.]+)S)?$/.exec(d);
		if (!m) return d;
		const s = (Number(m[2] ?? 0) * 3600 + Number(m[3] ?? 0) * 60 + Number(m[4] ?? 0)) * (m[1] ? -1 : 1);
		return `${s > 0 ? '+' : ''}${s} s`;
	};

	async function add(e: SubmitEvent) {
		e.preventDefault();
		const s = Number(form.offset_s);
		try {
			await api.addClockPeriod({
				device: form.device.trim(),
				from: form.from.length === 16 ? `${form.from}:00` : form.from,
				to: null,
				offset: `${s < 0 ? '-' : ''}PT${Math.abs(s)}S`,
				tz: form.tz,
				source: 'user'
			});
			error = '';
			periods = await api.clockPeriods();
		} catch (err) {
			error = (err as Error).message;
		}
	}
</script>

<h1>Devices and clocks</h1>
<p class="muted">
	A device's clock period corrects the time of every clip it recorded in that range; shoots regroup automatically.
	Measure instead of guessing: run <code>tapelib clock serve</code>, open the page full screen on an NTP-synced screen,
	film or photograph it with the device, then <code>tapelib clock measure &lt;file&gt; --device &lt;name&gt;</code>.
</p>
{#if error}<p class="error" role="alert">{error}</p>{/if}
<table>
	<thead><tr><th>Device</th><th>From</th><th>To</th><th>Clock ahead by</th><th>Zone</th><th>Source</th></tr></thead>
	<tbody>
		{#each periods as p, i (i)}
			<tr><td>{p.device}</td><td>{p.from}</td><td>{p.to ?? 'open'}</td><td>{secs(p.offset)}</td><td>{p.tz}</td><td>{p.source}</td></tr>
		{:else}
			<tr><td colspan="6" class="muted">No clock periods: times are taken as the devices recorded them.</td></tr>
		{/each}
	</tbody>
</table>

<h2>Enter a period</h2>
<form class="panel" onsubmit={add}>
	<label>Device <input bind:value={form.device} required /></label>
	<label>From (device time) <input type="datetime-local" step="1" bind:value={form.from} required /></label>
	<label>Clock ahead by (s) <input type="number" bind:value={form.offset_s} step="1" /></label>
	<label>Zone <input bind:value={form.tz} /></label>
	<button class="primary">Add</button>
</form>

<style>
	form { display: flex; gap: 0.8rem; flex-wrap: wrap; align-items: end; }
	label { display: grid; gap: 0.2rem; font-size: 0.85rem; color: var(--muted); }
</style>
