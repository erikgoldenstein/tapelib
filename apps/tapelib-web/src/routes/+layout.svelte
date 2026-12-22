<script lang="ts">
	import '../app.css';
	import favicon from '#lib/assets/favicon.svg';
	import { page } from '$app/state';
	import { onMount } from 'svelte';
	import { api, onJournal, type Metrics, LEVELS } from '#lib/api.ts';
	import { fmtAge, levelText } from '#lib/format.ts';
	import { live, noteEvent } from '#lib/live.svelte.ts';
	import type { LayoutProps } from './$types';

	let { children }: LayoutProps = $props();
	let metrics = $state<Metrics | null>(null);
	let error = $state('');

	const nav = [
		['/', 'Shoots'],
		['/ingests', 'Ingests'],
		['/edit', 'Edit'],
		['/devices', 'Devices']
	];

	async function load() {
		try {
			metrics = await api.metrics();
			error = '';
		} catch (e) {
			error = (e as Error).message;
		}
	}

	// Protection figures follow custody events (debounced in `live`).
	$effect(() => {
		void live.custody;
		load();
	});

	onMount(() => {
		const stop = onJournal((e) => noteEvent(e.kind));
		live.connected = true;
		return stop;
	});

	const below = $derived(
		metrics ? (['None', 'Ingested', 'TravelSafe'] as const).reduce((n, l) => n + (metrics!.byLevel[l] ?? 0), 0) : 0
	);
</script>

<svelte:head>
	<link rel="icon" href={favicon} />
	<title>tapelib</title>
</svelte:head>

<div class="shell">
	<header>
		<strong class="brand">tapelib</strong>
		<nav aria-label="Main">
			{#each nav as [href, label] (href)}
				<a {href} aria-current={page.url.pathname === href ? 'page' : undefined}>{label}</a>
			{/each}
		</nav>
	</header>

	<aside class="protection panel" aria-label="Protection" data-testid="protection">
		<h2>Protection</h2>
		{#if error}
			<p class="error">Server unreachable: {error}</p>
		{:else if !metrics}
			<p class="muted">Loading…</p>
		{:else}
			{#if metrics.readOnly}
				<p class="error"><strong>The archive is read-only.</strong> See the catalog runbook.</p>
			{/if}
			<p>
				<strong>{metrics.contents}</strong> originals ·
				{#if below === 0}
					<span class="ok">all safe to format or better</span>
				{:else}
					<a class="error" href="/ingests?unsafe" data-testid="unsafe-link"><strong>{below}</strong> not safe yet: see which</a>
				{/if}
			</p>
			<ul class="levels">
				{#each LEVELS as l (l)}
					{#if metrics.byLevel[l]}
						<li><span class="level {l}">{levelText[l]}</span> {metrics.byLevel[l]}</li>
					{/if}
				{/each}
			</ul>
			<h3>Copies</h3>
			<ul class="locs">
				{#each metrics.locations as l (l.id)}
					<li>
						<strong>{l.id}</strong>: {l.current} verified, last check {fmtAge(l.oldestS)}
						{#if l.failed}<span class="error"> · {l.failed} failed</span>{/if}
					</li>
				{/each}
			</ul>
			{#if metrics.poolFill !== undefined}
				<p class:error={metrics.poolFill > 0.8}>Pool {Math.round(metrics.poolFill * 100)} % full</p>
			{/if}
			{#if metrics.openIngests}<p>{metrics.openIngests} ingest(s) in progress</p>{/if}
			{#if metrics.renderJobs}<p>{metrics.renderJobs} render(s) waiting</p>{/if}
		{/if}
	</aside>

	<main>
		{@render children()}
	</main>
</div>

<style>
	.shell {
		display: grid;
		grid-template-columns: 1fr 18rem;
		grid-template-rows: auto 1fr;
		grid-template-areas: 'head head' 'main side';
		gap: 1rem;
		max-width: 80rem;
		margin: 0 auto;
		padding: 1rem;
	}
	header { grid-area: head; display: flex; align-items: baseline; gap: 2rem; }
	.brand { font-size: 1.2rem; letter-spacing: 0.02em; }
	nav { display: flex; gap: 1rem; }
	nav a { text-decoration: none; color: var(--muted); padding: 0.2rem 0; border-bottom: 2px solid transparent; }
	nav a[aria-current='page'] { color: var(--ink); border-bottom-color: var(--accent); }
	main { grid-area: main; min-width: 0; }
	.protection { grid-area: side; align-self: start; position: sticky; top: 1rem; }
	.protection h2 { margin-top: 0; }
	.protection h3 { font-size: 0.9rem; margin: 0.8rem 0 0.3rem; color: var(--muted); }
	ul { list-style: none; margin: 0; padding: 0; display: grid; gap: 0.3rem; }
	.ok { color: var(--l-safe); }
	@media (max-width: 52rem) {
		.shell { grid-template-columns: 1fr; grid-template-areas: 'head' 'side' 'main'; }
		.protection { position: static; }
	}
</style>
