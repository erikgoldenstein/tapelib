<script lang="ts">
	// J4 in one action: proxies of a selection, written into a folder the person picks (with
	// `checkout.json`, so the desktop app and `tape` can relink and send the project later).
	// Browsers without folder access get one download link per proxy instead.
	import { api, proxyUrl } from '#lib/api.ts';

	let { contents }: { contents: string[] } = $props();

	type Item = {
		content: string;
		recipe: string;
		file_name: string;
		original_width?: number | null;
		original_height?: number | null;
		proxy_width?: number | null;
		proxy_height?: number | null;
	};
	let busy = $state(false);
	let status = $state('');
	let error = $state('');
	let target = $state('auto-540p');
	let links = $state<Item[]>([]);
	let missing = $state<string[]>([]);

	const TARGETS = [
		{ id: 'auto-540p', label: 'Auto ~540p (Laptop)' },
		{ id: 'auto-720p', label: 'Auto ~720p (Balanced)' },
		{ id: 'auto-1080p', label: 'Auto ~1080p (Detail)' },
		{ id: '', label: 'Server default' }
	];

	type DirHandle = {
		getFileHandle(name: string, o: { create: boolean }): Promise<{
			createWritable(): Promise<WritableStream<Uint8Array>>;
		}>;
	};
	const picker = (): (() => Promise<DirHandle>) | undefined =>
		(globalThis as unknown as { showDirectoryPicker?: () => Promise<DirHandle> }).showDirectoryPicker;

	async function run() {
		busy = true;
		error = '';
		status = '';
		links = [];
		try {
			const c = await api.checkout(contents, target || undefined);
			missing = c.missing;
			const items = c.items as Item[];
			const pick = picker();
			if (!pick) {
				links = items;
				status = `${items.length} proxies ready to download.`;
				return;
			}
			const dir = await pick();
			for (const [i, it] of items.entries()) {
				status = `Writing ${i + 1} of ${items.length}: ${it.file_name}`;
				const res = await fetch(proxyUrl(it.content, it.recipe));
				if (!res.ok || !res.body) throw new Error(`${it.file_name}: ${res.status} ${res.statusText}`);
				const out = await (await dir.getFileHandle(it.file_name, { create: true })).createWritable();
				await res.body.pipeTo(out);
			}
			const manifestBytes = new TextEncoder().encode(JSON.stringify(c, null, 2));
			for (const name of ['manifest.json', 'checkout.json']) {
				const manifest = await (await dir.getFileHandle(name, { create: true })).createWritable();
				const w = manifest.getWriter();
				await w.write(manifestBytes);
				await w.close();
			}
			status = `Checked out ${items.length} proxies (${target || 'default'}); they work offline from that folder.`;
		} catch (e) {
			if ((e as Error).name !== 'AbortError') error = (e as Error).message;
		} finally {
			busy = false;
		}
	}
</script>

<div class="checkout" data-testid="checkout">
	<select bind:value={target} disabled={busy} aria-label="Proxy target resolution">
		{#each TARGETS as t (t.id)}
			<option value={t.id}>{t.label}</option>
		{/each}
	</select>
	<button type="button" class="small" disabled={busy || !contents.length} onclick={run}>
		{busy ? 'Checking out…' : `Check out ${contents.length} for editing`}
	</button>
	{#if status}<span class="muted small-text" role="status">{status}</span>{/if}
	{#if error}<span class="error small-text" role="alert">{error}</span>{/if}
	{#if missing.length}
		<span class="error small-text">{missing.length} selected clip(s) have no proxy yet; the worker makes them.</span>
	{/if}
	{#if links.length}
		<ul class="links">
			{#each links as it (it.content + it.recipe)}
				<li>
					<a href={proxyUrl(it.content, it.recipe)} download={it.file_name}>{it.file_name}</a>
					{#if it.original_width && it.proxy_width}
						<span class="muted small-text">({it.original_width}×{it.original_height} → {it.proxy_width}×{it.proxy_height})</span>
					{/if}
				</li>
			{/each}
		</ul>
	{/if}
</div>

<style>
	.checkout {
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem;
		align-items: center;
	}
	.links {
		flex-basis: 100%;
		margin: 0;
		padding-left: 1.2rem;
	}
</style>
