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
	let authExpired = $state(false);

	const nav = [
		['/', 'Library'],
		['/ingests', 'Upload & Ingest'],
		['/edit', 'Proxies & Edit'],
		['/devices', 'Devices & Clocks'],
		['/settings', 'Settings & Pairing']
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
		const onAuthExpired = () => {
			authExpired = true;
		};
		window.addEventListener('tapelib:auth-expired', onAuthExpired);
		let seenOpen = false;
		const stop = onJournal(
			(e) => noteEvent(e.kind, e.payload),
			(isOpen) => {
				live.connected = isOpen;
				if (isOpen) {
					authExpired = false;
					if (seenOpen) {
						// Reconnected after a drop: trigger a fresh reload of custody, library, and analysis.
						noteEvent('lagged');
					}
					seenOpen = true;
				}
			}
		);
		return () => {
			window.removeEventListener('tapelib:auth-expired', onAuthExpired);
			stop();
		};
	});

	const below = $derived(
		metrics
			? (['None', 'Ingested', 'TravelSafe'] as const).reduce(
					(n, l) => n + (metrics!.byLevel[l] ?? 0),
					0
				)
			: 0
	);

	const connected = $derived(metrics !== null && !error);
</script>

<svelte:head>
	<link rel="icon" href={favicon} />
	<title>tapelib</title>
</svelte:head>

<div class="shell">
	<aside class="rail">
		<div class="rail-top">
			<div class="brand-row">
				<strong class="brand">tapelib</strong>
				<button type="button" class="refresh-btn" onclick={load}>Refresh</button>
			</div>

			<div class="conn-card">
				<div class="conn-row">
					<span class="dot" class:online={connected} class:offline={!connected}></span>
					<span class="conn-label">{connected ? 'Connected' : error ? 'Offline' : 'Connecting…'}</span>
					<span class="pill-muted">Web</span>
				</div>
				{#if live.connected}
					<div class="conn-sub">Live updates active</div>
				{:else if connected}
					<div class="conn-sub muted">Reconnecting live stream…</div>
				{/if}
			</div>

			<nav aria-label="Main">
				{#each nav as [href, label] (href)}
					{@const active = href === '/' ? page.url.pathname === '/' || page.url.pathname.startsWith('/review/') : page.url.pathname.startsWith(href)}
					<a {href} class:active aria-current={active ? 'page' : undefined}>{label}</a>
				{/each}
			</nav>
		</div>

		<section class="protection" aria-label="Protection" data-testid="protection">
			<h2>Protection</h2>
			{#if error}
				<p class="error small">Server unreachable: {error}</p>
			{:else if !metrics}
				<p class="muted small">Loading…</p>
			{:else}
				{#if metrics.readOnly}
					<p class="error small"><strong>The archive is read-only.</strong> See the catalog runbook.</p>
				{/if}
				{#if metrics.journalDamaged}
					<p class="error small"><strong>Journal chain damage detected.</strong> Inspect logs and stop writes immediately.</p>
				{/if}
				{#if metrics.sealChanged > 0}
					<p class="error small"><strong>{metrics.sealChanged} sealed file(s) changed.</strong> Check fixity logs and run <code>tape repair</code>.</p>
				{/if}
				<p class="prot-summary">
					<strong>{metrics.contents}</strong> originals ·
					{#if below === 0}
						<span class="ok">all safe to format or better</span>
					{:else}
						<a class="error" href="/ingests?unsafe" data-testid="unsafe-link">
							<strong>{below}</strong> not safe yet: see which
						</a>
					{/if}
				</p>
				<ul class="levels">
					{#each LEVELS as l (l)}
						{#if metrics.byLevel[l]}
							<li><span class="level {l}">{levelText[l]}</span> <span>{metrics.byLevel[l]}</span></li>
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
					<p class="small" class:error={metrics.poolFill > 0.8}>
						Pool {Math.round(metrics.poolFill * 100)} % full
					</p>
				{/if}
				{#if metrics.openIngests}<p class="small">{metrics.openIngests} ingest(s) in progress</p>{/if}
				{#if metrics.renderJobs}<p class="small">{metrics.renderJobs} render(s) waiting</p>{/if}
			{/if}
		</section>
	</aside>

	<main>
		{#if authExpired}
			<div class="auth-banner" role="alert">
				<span>Your session has expired. Sign in again to continue.</span>
				<button type="button" class="primary" onclick={() => window.location.reload()}>Sign in again</button>
			</div>
		{/if}
		{@render children()}
	</main>
</div>

<style>
	.auth-banner {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.75rem;
		padding: 0.65rem 0.9rem;
		margin-bottom: 0.9rem;
		border-radius: 8px;
		background: #3a1f1f;
		border: 1px solid #8a3d3d;
		color: #fbd5d5;
	}
	.shell {
		display: grid;
		grid-template-columns: 252px minmax(0, 1fr);
		min-height: 100vh;
		background: var(--bg);
	}
	.rail {
		position: sticky;
		top: 0;
		height: 100vh;
		overflow-y: auto;
		background: var(--panel);
		border-right: 1px solid var(--line);
		padding: 1rem;
		display: flex;
		flex-direction: column;
		justify-content: space-between;
		gap: 1.25rem;
	}
	.rail-top {
		display: flex;
		flex-direction: column;
		gap: 0.9rem;
	}
	.brand-row {
		display: flex;
		align-items: center;
		justify-content: space-between;
	}
	.brand {
		font-size: 1.15rem;
		font-weight: 600;
		letter-spacing: 0.01em;
		color: var(--ink);
	}
	.refresh-btn {
		font-size: 0.78rem;
		padding: 0.22rem 0.55rem;
		background: transparent;
		border-color: transparent;
		color: var(--muted);
	}
	.refresh-btn:hover {
		background: var(--hover);
		color: var(--ink);
	}
	.conn-card {
		padding: 0.6rem 0.65rem;
		border-radius: 8px;
		background: var(--elevated);
		border: 1px solid var(--line);
		display: flex;
		flex-direction: column;
		gap: 0.2rem;
	}
	.conn-row {
		display: flex;
		align-items: center;
		gap: 0.45rem;
		font-size: 0.8rem;
	}
	.dot {
		width: 8px;
		height: 8px;
		border-radius: 999px;
		flex-shrink: 0;
	}
	.dot.online { background: var(--l-safe); }
	.dot.offline { background: var(--l-none); }
	.conn-label { font-weight: 600; color: var(--ink); }
	.pill-muted {
		margin-left: auto;
		font-size: 0.7rem;
		padding: 0.05rem 0.45rem;
		border-radius: 999px;
		background: var(--panel);
		border: 1px solid var(--line);
		color: var(--muted);
	}
	.conn-sub {
		font-size: 0.72rem;
		color: var(--tertiary);
	}
	nav {
		display: flex;
		flex-direction: column;
		gap: 0.25rem;
	}
	nav a {
		text-decoration: none;
		color: var(--muted);
		padding: 0.5rem 0.75rem;
		border-radius: 7px;
		font-size: 0.88rem;
		font-weight: 500;
		transition: background 100ms ease, color 100ms ease;
	}
	nav a:hover {
		background: var(--hover);
		color: var(--ink);
		text-decoration: none;
	}
	nav a.active {
		background: var(--accent-fill);
		color: #fff;
		font-weight: 600;
	}
	.protection {
		padding: 0.75rem;
		border-radius: 8px;
		background: var(--elevated);
		border: 1px solid var(--line);
		display: flex;
		flex-direction: column;
		gap: 0.45rem;
	}
	.protection h2 {
		margin: 0;
		font-size: 0.72rem;
		text-transform: uppercase;
		letter-spacing: 0.06em;
		color: var(--tertiary);
	}
	.protection h3 {
		margin: 0.35rem 0 0;
		font-size: 0.72rem;
		text-transform: uppercase;
		letter-spacing: 0.05em;
		color: var(--tertiary);
	}
	.prot-summary {
		margin: 0;
		font-size: 0.82rem;
	}
	.small {
		margin: 0;
		font-size: 0.78rem;
	}
	ul {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		gap: 0.25rem;
		font-size: 0.78rem;
	}
	.levels li {
		display: flex;
		align-items: center;
		justify-content: space-between;
	}
	.locs li {
		color: var(--muted);
		line-height: 1.35;
	}
	.ok { color: #5fd19a; }
	main {
		min-width: 0;
		padding: 1.5rem 1.75rem;
		max-width: 82rem;
		width: 100%;
	}
	@media (max-width: 56rem) {
		.shell {
			grid-template-columns: 1fr;
		}
		.rail {
			position: static;
			height: auto;
			border-right: none;
			border-bottom: 1px solid var(--line);
		}
		nav {
			flex-direction: row;
			flex-wrap: wrap;
		}
		main {
			padding: 1rem;
		}
	}
</style>
