<script lang="ts">
	import { onMount } from 'svelte';
	import {
		api,
		lutUrl,
		type AnalyzersOverview,
		type Health,
		type LutCatalog,
		type Role,
		type TagIndex,
		type WorkOverview,
		type WorkersStatus
	} from '#lib/api.ts';
	import { fmtAge, fmtBytes, fmtDate } from '#lib/format.ts';
	import { live } from '#lib/live.svelte.ts';

	const webCommit: string =
		((import.meta as unknown as { env?: Record<string, string | undefined> }).env
			?.VITE_TAPELIB_GIT_REV ?? '').trim();

	let workersStatus = $state<WorkersStatus | null>(null);
	let workOverview = $state<WorkOverview | null>(null);
	let analyzersOverview = $state<AnalyzersOverview | null>(null);
	let lutCatalog = $state<LutCatalog>({ luts: [], rules: [] });
	let tagIndex = $state<TagIndex>({ tags: [], by_content: {} });
	let health = $state<Health | null>(null);
	let loading = $state(true);
	let error = $state('');

	// LUT upload & default camera/profile rule form
	let lutFiles = $state<FileList | null>(null);
	let lutDisplayName = $state('');
	let lutBusy = $state(false);
	let lutNotice = $state('');
	let lutError = $state('');
	let ruleProject = $state('');
	let ruleCamera = $state('Panasonic Lumix S9');
	let ruleProfile = $state('v-log');
	let ruleLutId = $state('');

	let logFilter = $state<'all' | 'work' | 'errors' | 'live'>('all');
	let logSearch = $state('');

	// Admin single-use pairing URI minting (matches tapelib-desktop Settings & Pairing).
	let deviceName = $state('workstation');
	let role = $state<Role>('worker');
	let directServer = $state('https://10.0.10.209:7443');
	let minting = $state(false);
	let mintedUri = $state('');
	let copied = $state(false);
	let mintError = $state('');

	const roles: { value: Role; label: string }[] = [
		{ value: 'worker', label: 'Worker' },
		{ value: 'analyzer', label: 'Analyzer (Least-Privilege)' },
		{ value: 'admin', label: 'Admin' },
		{ value: 'agent', label: 'Agent (Ingest)' },
		{ value: 'reader', label: 'Reader' }
	];

	const analysisModeLabel: Record<string, string> = {
		both: 'Host + Worker (cooperating)',
		worker: 'Worker nodes only',
		host: 'Archive host only',
		off: 'Disabled'
	};

	function fmtDurationMs(ms?: number): string {
		const totalMs = Math.max(0, Math.round(ms ?? 0));
		if (totalMs === 0) return '0s';
		if (totalMs < 1000) return `${totalMs}ms`;
		const s = totalMs / 1000;
		if (s < 60) return `${s.toFixed(1)}s`;
		const m = Math.floor(s / 60);
		const remS = Math.round(s % 60);
		if (m < 60) return `${m}m ${remS}s`;
		const h = Math.floor(m / 60);
		return `${h}h ${m % 60}m`;
	}

	async function load() {
		try {
			const [w, o, h, an, lc, ti] = await Promise.all([
				api.workers(),
				api.jobsOverview(150),
				api.health(),
				api.analyzers().catch(() => null),
				api.luts().catch(() => ({ luts: [], rules: [] })),
				api.tags().catch(() => ({ tags: [], by_content: {} }))
			]);
			workersStatus = w;
			workOverview = o;
			health = h;
			analyzersOverview = an;
			lutCatalog = { luts: lc.luts ?? [], rules: lc.rules ?? [] };
			tagIndex = ti;
			const luts = lutCatalog.luts ?? [];
			if (!ruleLutId && luts.length > 0) {
				ruleLutId = luts[0].id;
			}
			error = '';
		} catch (e) {
			error = (e as Error).message;
		} finally {
			loading = false;
		}
	}

	async function uploadCubeLut() {
		const file = lutFiles?.[0];
		if (!file || lutBusy) return;
		lutBusy = true;
		lutError = '';
		lutNotice = '';
		try {
			const entry = await api.uploadLut(file, lutDisplayName || undefined);
			lutDisplayName = '';
			lutFiles = null;
			lutNotice = `Uploaded ${entry.name} (${entry.size}³).`;
			lutCatalog = await api.luts();
			if (!ruleLutId) ruleLutId = entry.id;
		} catch (e) {
			lutError = (e as Error).message;
		} finally {
			lutBusy = false;
		}
	}

	async function removeLut(id: string) {
		if (lutBusy) return;
		lutBusy = true;
		lutError = '';
		try {
			await api.deleteLut(id);
			const lc = await api.luts();
			lutCatalog = { luts: lc.luts ?? [], rules: lc.rules ?? [] };
			if (ruleLutId === id) ruleLutId = (lutCatalog.luts ?? [])[0]?.id ?? '';
		} catch (e) {
			lutError = (e as Error).message;
		} finally {
			lutBusy = false;
		}
	}

	async function saveLutRule() {
		if (!ruleLutId || !ruleProfile.trim() || lutBusy) return;
		lutBusy = true;
		lutError = '';
		lutNotice = '';
		try {
			await api.upsertLutRule({
				project: ruleProject.trim() || null,
				camera: ruleCamera.trim() || '*',
				profile: ruleProfile.trim(),
				lut_id: ruleLutId
			});
			lutNotice = 'Saved default LUT rule.';
			lutCatalog = await api.luts();
		} catch (e) {
			lutError = (e as Error).message;
		} finally {
			lutBusy = false;
		}
	}

	async function removeLutRule(id: string) {
		if (lutBusy) return;
		lutBusy = true;
		lutError = '';
		try {
			await api.deleteLutRule(id);
			lutCatalog = await api.luts();
		} catch (e) {
			lutError = (e as Error).message;
		} finally {
			lutBusy = false;
		}
	}

	const filteredLogs = $derived.by(() => {
		const list = workOverview?.logs ?? [];
		const q = logSearch.trim().toLowerCase();
		return list.filter((entry) => {
			if (
				logFilter === 'work' &&
				!['derivative.created', 'render.created', 'asset.health', 'seal', 'fixity.sweep', 'verification'].includes(
					entry.kind
				)
			) {
				return false;
			}
			if (logFilter === 'errors' && entry.level !== 'error' && entry.level !== 'warn') {
				return false;
			}
			if (logFilter === 'live' && entry.source !== 'live') {
				return false;
			}
			if (q) {
				const hay = `${entry.kind} ${entry.actor} ${entry.summary} ${entry.detail ?? ''}`.toLowerCase();
				if (!hay.includes(q)) return false;
			}
			return true;
		});
	});

	$effect(() => {
		void live.custody;
		void live.library;
		void live.analysis;
		void load();
	});

	onMount(() => {
		const id = setInterval(() => void load(), 15_000);
		return () => clearInterval(id);
	});

	async function mintToken() {
		const name = deviceName.trim();
		const server = directServer.trim();
		if (!name || !server || minting) return;
		minting = true;
		mintError = '';
		mintedUri = '';
		try {
			const origin = typeof window !== 'undefined' ? window.location.origin : undefined;
			const res = await api.createEnrollToken({
				name,
				role,
				server,
				enroll_url: origin && origin.startsWith('https://') ? origin : null,
				ttl_secs: 600
			});
			mintedUri = res.uri;
		} catch (e) {
			mintError = (e as Error).message;
		} finally {
			minting = false;
		}
	}

	async function copyText(text: string) {
		try {
			await navigator.clipboard.writeText(text);
			copied = true;
			setTimeout(() => (copied = false), 1500);
		} catch {
			// Clipboard API unavailable in non-secure context.
		}
	}
</script>

<header class="page-head">
	<div>
		<h1>Settings &amp; Pairing</h1>
		<p class="muted subtitle">
			Connected worker nodes, server content-analysis configuration, and single-use mTLS device pairing.
		</p>
	</div>
	<button type="button" onclick={load}>Refresh</button>
</header>

{#if error}
	<p class="error" role="alert">{error}</p>
{/if}

<section class="panel stack" aria-label="Connected worker nodes" data-testid="workers-panel">
	<div class="section-head">
		<h2>Connected Worker Nodes</h2>
		{#if workersStatus}
			<span class="pill-muted">
				{workersStatus.workers.filter((w) => w.online).length} online · {workersStatus.workers.length} seen
			</span>
		{/if}
	</div>

	{#if loading && !workersStatus}
		<p class="muted">Checking connected worker nodes…</p>
	{:else if !workersStatus || workersStatus.workers.length === 0}
		<div class="empty-box">
			<p class="muted">
				No worker nodes have checked in since the server started. Workers appear here automatically
				as soon as <code>tapelib-worker</code> or <code>tapelib-render</code> polls the server over mTLS.
			</p>
		</div>
	{:else}
		<ul class="worker-list">
			{#each workersStatus.workers as w (w.name)}
				<li class="worker-card" data-testid="worker-node">
					<div class="worker-top">
						<div class="worker-id">
							<span class="dot" class:online={w.online} class:offline={!w.online}></span>
							<strong>worker:{w.name}</strong>
							<span class="status-pill" class:online={w.online} class:offline={!w.online}>
								{w.online ? 'Online' : 'Offline'}
							</span>
							{#if w.driver}
								<span class="hw-pill" title="Acceleration driver">{w.driver}</span>
							{:else if w.encoder}
								<span class="hw-pill">{w.encoder}</span>
							{/if}
							{#if w.encoder && w.driver}
								<span class="cap-pill" title="Selected encoder">{w.encoder}</span>
							{/if}
						</div>
						<span class="muted small tabular">Last seen {fmtAge(w.last_seen_s_ago)} ago</span>
					</div>

					<div class="worker-meta">
						{#if w.compute}
							<span class="cap-pill" data-testid="worker-compute">Compute: {w.compute}</span>
						{/if}
						<span class="cap-pill tabular" data-testid="worker-used-time">
							Used time: {fmtDurationMs(w.used_compute_ms)}
						</span>
						{#each w.capabilities as cap (cap)}
							<span class="cap-pill">{cap}</span>
						{/each}
						<span class="muted small tabular">
							{w.jobs_completed ?? (w.derivatives_uploaded + w.renders_uploaded)} job(s) · {w.derivatives_uploaded} derivative(s) · {w.renders_uploaded} render(s)
						</span>
						<span class="muted small">
							Last request: <code>{w.last_route}</code>
						</span>
						<span class="muted small">
							Cert serial: <code>{w.serial}</code>
						</span>
					</div>
				</li>
			{/each}
		</ul>
	{/if}
</section>

<section class="panel stack" aria-label="Jobs waiting to run" data-testid="pending-jobs-panel">
	<div class="section-head">
		<h2>Jobs Waiting to Run</h2>
		{#if workOverview}
			<div class="head-pills">
				<span class="pill-muted tabular">{workOverview.total_waiting} waiting</span>
				{#if workOverview.quarantined > 0}
					<span class="status-pill offline tabular">{workOverview.quarantined} quarantined</span>
				{/if}
			</div>
		{/if}
	</div>

	{#if !workOverview}
		<p class="muted">Loading job queues…</p>
	{:else}
		<div class="queue-grid">
			{#each workOverview.pending as q (`${q.kind}:${q.recipe}`)}
				{@const total = q.waiting + q.completed}
				{@const pct = total > 0 ? Math.round((q.completed / total) * 100) : 100}
				<div class="queue-card" data-testid="job-queue-row">
					<div class="queue-top">
						<div class="queue-name">
							<strong>{q.kind}</strong>
							<span class="muted small">{q.recipe}</span>
						</div>
						<span class="cap-pill">{q.executor}</span>
					</div>
					<div class="queue-bar" aria-hidden="true">
						<span class="queue-fill" style={`width:${pct}%`}></span>
					</div>
					<div class="queue-counts tabular">
						<span class:waiting-hot={q.waiting > 0}>{q.waiting} waiting</span>
						<span class="muted">{q.completed} completed</span>
					</div>
				</div>
			{/each}
		</div>
	{/if}
</section>

{#if analyzersOverview}
	<section class="panel stack" aria-label="Registered content analyzers" data-testid="analyzers-panel">
		<div class="section-head">
			<h2>Modular Content Analyzers</h2>
			<span class="pill-muted tabular">
				rev {analyzersOverview.revision.revision} · {analyzersOverview.analyzers.length} registered
			</span>
		</div>
		<div class="queue-grid">
			{#each analyzersOverview.analyzers as a (a.manifest.id)}
				<div class="queue-card" data-testid="analyzer-card">
					<div class="queue-top">
						<div class="queue-name">
							<strong>{a.manifest.id}</strong>
							<span class="muted small">v{a.manifest.version} · {a.manifest.input?.rendition ?? 'original'}</span>
						</div>
						<span class="cap-pill">{a.manifest.compute}</span>
					</div>
					<div class="queue-counts tabular">
						<span class:waiting-hot={a.queue.pending + a.queue.leased > 0}>
							{a.queue.pending} pending · {a.queue.leased} leased
						</span>
						<span class="muted">{a.queue.completed} done</span>
					</div>
				</div>
			{/each}
		</div>
	</section>
{/if}

<section class="panel stack" aria-label="Work history and logs" data-testid="work-log-panel">
	<div class="section-head">
		<h2>Work History &amp; Logs</h2>
		<span class="pill-muted tabular">{filteredLogs.length} / {workOverview?.logs.length ?? 0} entries</span>
	</div>

	<div class="log-controls">
		<div class="roles">
			<button type="button" class="chip-btn" class:active={logFilter === 'all'} onclick={() => (logFilter = 'all')}>
				All
			</button>
			<button type="button" class="chip-btn" class:active={logFilter === 'work'} onclick={() => (logFilter = 'work')}>
				Completed Work
			</button>
			<button type="button" class="chip-btn" class:active={logFilter === 'errors'} onclick={() => (logFilter = 'errors')}>
				Errors &amp; Warnings
			</button>
			<button type="button" class="chip-btn" class:active={logFilter === 'live'} onclick={() => (logFilter = 'live')}>
				Live Activity
			</button>
		</div>
		<input
			type="search"
			class="log-search"
			bind:value={logSearch}
			placeholder="Filter logs by clip, recipe, worker, or error…"
			aria-label="Filter work logs"
		/>
	</div>

	{#if !workOverview}
		<p class="muted">Loading work history…</p>
	{:else if filteredLogs.length === 0}
		<div class="empty-box">
			<p class="muted">No work log entries match this filter yet.</p>
		</div>
	{:else}
		<ul class="log-list">
			{#each filteredLogs as entry, idx (`${entry.source}-${entry.seq ?? idx}-${entry.ts}`)}
				<li class="log-row" data-testid="work-log-entry">
					<div class="log-head">
						<span class={`log-level lvl-${entry.level}`}>{entry.level}</span>
						<span class="cap-pill">{entry.kind}</span>
						<span class="log-summary">{entry.summary}</span>
						<span class="log-right muted small tabular">
							{#if entry.seq}#{entry.seq} · {/if}{entry.actor} · {fmtDate(entry.ts)}
						</span>
					</div>
					{#if entry.detail}
						<details class="log-detail">
							<summary>Raw payload / details ({entry.source})</summary>
							<pre>{entry.detail}</pre>
						</details>
					{/if}
				</li>
			{/each}
		</ul>
	{/if}
</section>

<section class="panel stack" aria-label="Color LUTs and default camera/profile rules" data-testid="luts-panel">
	<div class="section-head">
		<h2>Color LUTs &amp; Default Camera/Profile Rules</h2>
		<span class="pill-muted tabular">
			{(lutCatalog.luts ?? []).length} LUT(s) · {(lutCatalog.rules ?? []).length} rule(s)
		</span>
	</div>
	<p class="muted small">
		Upload 3D <code>.cube</code> LUTs and assign defaults per camera and color profile (e.g. Lumix S9 <code>v-log</code>, Sony ZV-1 <code>s-log3</code>/<code>s-log2</code>/<code>hlg2</code>, DJI Osmo Nano <code>d-log-m</code>). Rules can be scoped per project: the currently browsed project wins, otherwise the clip's most specific project wins, then global defaults. Baked-in Lumix Real Time LUT clips are never double-graded by <code>v-log</code> rules.
	</p>

	<form
		class="lut-form"
		onsubmit={(e) => {
			e.preventDefault();
			uploadCubeLut();
		}}
	>
		<input type="file" accept=".cube" aria-label="Upload .cube LUT file" bind:files={lutFiles} />
		<input type="text" bind:value={lutDisplayName} placeholder="Optional display name" aria-label="LUT display name" />
		<button type="submit" class="primary" disabled={!lutFiles?.length || lutBusy}>
			{lutBusy ? 'Uploading…' : 'Upload .cube LUT'}
		</button>
	</form>

	{#if lutError}<p class="error" role="alert">{lutError}</p>{/if}
	{#if lutNotice}<p class="muted small">{lutNotice}</p>{/if}

	{#if (lutCatalog.luts ?? []).length > 0}
		<div class="lut-list" data-testid="lut-list">
			{#each lutCatalog.luts ?? [] as l (l.id)}
				<div class="lut-row" data-testid="lut-item">
					<div>
						<strong>{l.name}</strong>
						<span class="muted small tabular"> · {l.size}³ · {fmtBytes(l.byte_len)} · <code>{l.file_name}</code></span>
					</div>
					<div class="lut-row-actions">
						<a class="small-link" href={lutUrl(l.id)} download={l.file_name}>Download</a>
						<button type="button" class="small" disabled={lutBusy} onclick={() => removeLut(l.id)}>Delete</button>
					</div>
				</div>
			{/each}
		</div>

		<h3>Default Camera / Profile Mapping Rules</h3>
		<form
			class="lut-rule-form"
			onsubmit={(e) => {
				e.preventDefault();
				saveLutRule();
			}}
		>
			<label>
				<span>Project (optional)</span>
				<input
					type="text"
					list="lut-project-list"
					bind:value={ruleProject}
					placeholder="Global default"
					aria-label="LUT rule project"
				/>
				<datalist id="lut-project-list">
					{#each tagIndex.tags as t (t.tag)}
						<option value={t.tag}></option>
					{/each}
				</datalist>
			</label>
			<label>
				<span>Camera</span>
				<input
					type="text"
					list="lut-camera-list"
					bind:value={ruleCamera}
					placeholder="Panasonic Lumix S9"
					aria-label="LUT rule camera"
				/>
				<datalist id="lut-camera-list">
					<option value="Panasonic Lumix S9"></option>
					<option value="Sony ZV-1"></option>
					<option value="DJI Osmo Nano"></option>
					<option value="*"></option>
				</datalist>
			</label>
			<label>
				<span>Color profile</span>
				<input
					type="text"
					list="lut-profile-list"
					bind:value={ruleProfile}
					placeholder="v-log"
					aria-label="LUT rule color profile"
				/>
				<datalist id="lut-profile-list">
					<option value="v-log"></option>
					<option value="s-log3"></option>
					<option value="s-log2"></option>
					<option value="hlg2"></option>
					<option value="d-log-m"></option>
					<option value="*"></option>
				</datalist>
			</label>
			<label>
				<span>LUT</span>
				<select bind:value={ruleLutId} aria-label="LUT rule target">
					{#each lutCatalog.luts ?? [] as l (l.id)}
						<option value={l.id}>{l.name}</option>
					{/each}
				</select>
			</label>
			<button type="submit" class="primary" disabled={!ruleLutId || lutBusy}>Save rule</button>
		</form>

		{#if (lutCatalog.rules ?? []).length > 0}
			<div class="lut-list" data-testid="lut-rules-list">
				{#each lutCatalog.rules ?? [] as r (r.id)}
					{@const lutName = (lutCatalog.luts ?? []).find((l) => l.id === r.lut_id)?.name ?? r.lut_id}
					<div class="lut-row" data-testid="lut-rule-row">
						<div>
							<span class="cap-pill">{r.project ? `#${r.project}` : 'Global default'}</span>
							<strong>{r.camera || '*'}</strong>
							<span class="muted"> · <code>{r.profile}</code> → </span>
							<strong>{lutName}</strong>
						</div>
						<button type="button" class="small" disabled={lutBusy} onclick={() => removeLutRule(r.id)}>Remove</button>
					</div>
				{/each}
			</div>
		{/if}
	{:else}
		<div class="empty-box">
			<p class="muted">No <code>.cube</code> LUTs uploaded yet. Upload a 3D <code>.cube</code> file above to configure camera/profile defaults.</p>
		</div>
	{/if}
</section>

<section class="panel stack" aria-label="Server & analysis status" data-testid="server-settings-panel">
	<div class="section-head">
		<h2>Server &amp; Content Analysis</h2>
		{#if health}
			<span class="pill-muted">
				v{health.version}{#if health.commit} · {health.commit}{/if}
			</span>
		{/if}
	</div>
	{#if health || workersStatus}
		<dl class="kv">
			<dt>Instance commit</dt>
			<dd data-testid="instance-commit">
				<code>{health?.commit ?? '—'}</code>
				{#if webCommit && webCommit !== health?.commit}
					<span class="muted small"> (Web UI: <code>{webCommit}</code>)</span>
				{/if}
			</dd>
			<dt>Archive location</dt>
			<dd><code>{workersStatus?.host_location ?? health?.location ?? '—'}</code></dd>
			<dt>Signed in as</dt>
			<dd><code>{health?.you ?? '—'}</code></dd>
			<dt>Journal position</dt>
			<dd class="tabular">#{health?.journal_seq ?? 0}</dd>
			<dt>Content analysis executor</dt>
			<dd>
				<strong>{workersStatus?.analysis_mode ?? '—'}</strong>
				{#if workersStatus?.analysis_mode}
					<span class="muted">
						— {analysisModeLabel[workersStatus.analysis_mode] ?? workersStatus.analysis_mode}
					</span>
				{/if}
			</dd>
			<dt>Online CSR enrollment</dt>
			<dd>
				{workersStatus?.enrollment_enabled ? 'Enabled (tls.ca_key configured)' : 'Disabled'}
			</dd>
		</dl>
	{/if}
</section>

<section class="panel stack" aria-label="Pair another device" data-testid="pairing-panel">
	<div class="section-head">
		<h2>Pair Another Device (Admin)</h2>
		<span class="pill-muted">tapelib-enroll://v1</span>
	</div>
	<p class="muted small">
		Generate a 10-minute, single-use pairing URI for a worker node, laptop, or desktop client.
		The enrolling device generates its own private key locally and pins the CA fingerprint.
	</p>

	<form
		class="pair-form"
		onsubmit={(e) => {
			e.preventDefault();
			void mintToken();
		}}
	>
		<div class="field-row">
			<label for="pair-name">Device name</label>
			<input id="pair-name" type="text" bind:value={deviceName} placeholder="e.g. g0 or workstation" />
		</div>
		<div class="field-row">
			<label for="pair-server">Direct mTLS URL</label>
			<input id="pair-server" type="text" bind:value={directServer} placeholder="https://10.0.10.209:7443" />
		</div>
		<div class="role-row">
			<div class="roles">
				{#each roles as r (r.value)}
					<button
						type="button"
						class="chip-btn"
						class:active={role === r.value}
						onclick={() => (role = r.value)}
					>
						{r.label}
					</button>
				{/each}
			</div>
			<button
				type="submit"
				class="primary"
				disabled={minting || !deviceName.trim() || !directServer.trim() || workersStatus?.enrollment_enabled === false}
			>
				{minting ? 'Generating…' : 'Generate Pairing URI'}
			</button>
		</div>
	</form>

	{#if mintError}
		<p class="error small" role="alert">{mintError}</p>
	{/if}

	{#if mintedUri}
		<div class="minted-box">
			<code class="uri">{mintedUri}</code>
			<button type="button" onclick={() => copyText(mintedUri)}>
				{copied ? 'Copied' : 'Copy URI'}
			</button>
		</div>
		{#if role === 'worker'}
			<p class="muted small">
				Redeem on the worker node:
				<code>sudo tapelib enroll redeem '{mintedUri}' --out-dir /var/lib/tapelib-pki</code>
			</p>
		{/if}
	{/if}

	<p class="muted small note">
		Local NLE Extension Bridge and direct mTLS client enrollment for this computer are available in native <code>tapelib-desktop</code>.
	</p>
</section>

<style>
	.page-head {
		display: flex;
		align-items: flex-end;
		justify-content: space-between;
		gap: 1rem;
		margin-bottom: 1.1rem;
		flex-wrap: wrap;
	}
	.page-head h1 { margin: 0; }
	.subtitle { margin: 0.2rem 0 0; font-size: 0.86rem; }
	.stack {
		display: grid;
		gap: 0.8rem;
		margin-bottom: 1rem;
	}
	.section-head {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.75rem;
	}
	.section-head h2 {
		margin: 0;
		font-size: 0.82rem;
		text-transform: uppercase;
		letter-spacing: 0.06em;
		color: var(--tertiary);
	}
	.pill-muted {
		font-size: 0.74rem;
		padding: 0.1rem 0.55rem;
		border-radius: 999px;
		background: var(--elevated);
		border: 1px solid var(--line);
		color: var(--muted);
	}
	.empty-box {
		padding: 0.85rem;
		border-radius: 8px;
		background: var(--elevated);
		border: 1px solid var(--line);
	}
	.empty-box p { margin: 0; font-size: 0.86rem; }
	.worker-list {
		list-style: none;
		padding: 0;
		margin: 0;
		display: grid;
		gap: 0.65rem;
	}
	.worker-card {
		padding: 0.75rem 0.85rem;
		border-radius: 8px;
		background: var(--elevated);
		border: 1px solid var(--line);
		display: grid;
		gap: 0.45rem;
	}
	.worker-top {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.65rem;
		flex-wrap: wrap;
	}
	.worker-id {
		display: flex;
		align-items: center;
		gap: 0.45rem;
		flex-wrap: wrap;
	}
	.dot {
		width: 8px;
		height: 8px;
		border-radius: 999px;
	}
	.dot.online { background: var(--l-safe); }
	.dot.offline { background: var(--l-none); }
	.status-pill,
	.hw-pill,
	.cap-pill {
		font-size: 0.72rem;
		font-weight: 600;
		padding: 0.06rem 0.48rem;
		border-radius: 999px;
	}
	.status-pill.online {
		background: color-mix(in srgb, #3b9a6d 22%, transparent);
		color: #5fd19a;
	}
	.status-pill.offline {
		background: color-mix(in srgb, #c44b4b 22%, transparent);
		color: #f28b8b;
	}
	.hw-pill {
		background: color-mix(in srgb, var(--accent-fill) 32%, transparent);
		color: var(--accent);
	}
	.cap-pill {
		background: var(--panel);
		border: 1px solid var(--border);
		color: var(--ink);
		font-weight: 500;
	}
	.worker-meta {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.55rem;
	}
	.kv {
		display: grid;
		grid-template-columns: 12rem minmax(0, 1fr);
		gap: 0.4rem 1rem;
		margin: 0;
		font-size: 0.86rem;
	}
	.kv dt { color: var(--muted); }
	.kv dd { margin: 0; }
	.pair-form {
		display: grid;
		gap: 0.65rem;
	}
	.field-row {
		display: grid;
		grid-template-columns: 8.5rem minmax(0, 1fr);
		align-items: center;
		gap: 0.65rem;
	}
	.field-row label {
		font-size: 0.84rem;
		color: var(--muted);
	}
	.role-row {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.65rem;
		flex-wrap: wrap;
	}
	.roles {
		display: flex;
		gap: 0.4rem;
		flex-wrap: wrap;
	}
	.chip-btn {
		font-size: 0.8rem;
		padding: 0.25rem 0.65rem;
		border-radius: 999px;
	}
	.chip-btn.active {
		background: var(--accent-fill);
		border-color: var(--accent-fill);
		color: #fff;
		font-weight: 600;
	}
	.minted-box {
		display: flex;
		align-items: center;
		gap: 0.65rem;
		padding: 0.6rem 0.75rem;
		border-radius: 7px;
		background: var(--elevated);
		border: 1px solid var(--l-safe);
	}
	.uri {
		flex: 1;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		font-size: 0.78rem;
	}
	.small {
		margin: 0;
		font-size: 0.8rem;
	}
	.note {
		color: var(--tertiary);
	}
	.tabular {
		font-variant-numeric: tabular-nums;
	}
	.head-pills {
		display: flex;
		align-items: center;
		gap: 0.45rem;
	}
	.queue-grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(13.5rem, 1fr));
		gap: 0.65rem;
	}
	.queue-card {
		padding: 0.7rem 0.8rem;
		border-radius: 8px;
		background: var(--elevated);
		border: 1px solid var(--line);
		display: grid;
		gap: 0.45rem;
	}
	.queue-top {
		display: flex;
		align-items: flex-start;
		justify-content: space-between;
		gap: 0.5rem;
	}
	.queue-name {
		display: grid;
		gap: 0.08rem;
	}
	.queue-name strong {
		text-transform: capitalize;
	}
	.queue-bar {
		height: 5px;
		border-radius: 999px;
		background: var(--panel);
		overflow: hidden;
	}
	.queue-fill {
		display: block;
		height: 100%;
		background: var(--l-safe);
	}
	.queue-counts {
		display: flex;
		justify-content: space-between;
		font-size: 0.78rem;
	}
	.waiting-hot {
		color: var(--accent);
		font-weight: 600;
	}
	.log-controls {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.65rem;
		flex-wrap: wrap;
	}
	.log-search {
		min-width: 14rem;
		flex: 1;
		max-width: 24rem;
		font-size: 0.82rem;
	}
	.log-list {
		list-style: none;
		padding: 0;
		margin: 0;
		display: grid;
		gap: 0.4rem;
		max-height: 28rem;
		overflow-y: auto;
	}
	.log-row {
		padding: 0.55rem 0.75rem;
		border-radius: 7px;
		background: var(--elevated);
		border: 1px solid var(--line);
		display: grid;
		gap: 0.3rem;
	}
	.log-head {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.45rem;
		font-size: 0.82rem;
	}
	.log-summary {
		color: var(--ink);
		flex: 1;
		min-width: 12rem;
	}
	.log-right {
		margin-left: auto;
		white-space: nowrap;
	}
	.log-level {
		font-size: 0.68rem;
		font-weight: 700;
		text-transform: uppercase;
		padding: 0.05rem 0.42rem;
		border-radius: 4px;
	}
	.log-level.lvl-ok {
		background: color-mix(in srgb, #3b9a6d 22%, transparent);
		color: #5fd19a;
	}
	.log-level.lvl-info {
		background: color-mix(in srgb, var(--accent-fill) 30%, transparent);
		color: var(--accent);
	}
	.log-level.lvl-warn {
		background: color-mix(in srgb, #c98a2e 24%, transparent);
		color: #f2c16b;
	}
	.log-level.lvl-error {
		background: color-mix(in srgb, #c44b4b 24%, transparent);
		color: #f28b8b;
	}
	.log-detail summary {
		font-size: 0.74rem;
		color: var(--tertiary);
		cursor: pointer;
	}
	.log-detail pre {
		margin: 0.3rem 0 0;
		padding: 0.5rem;
		border-radius: 6px;
		background: var(--input);
		border: 1px solid var(--line);
		font-size: 0.74rem;
		color: var(--muted);
		overflow-x: auto;
		white-space: pre-wrap;
		word-break: break-all;
	}
	.lut-form {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 0.5rem;
	}
	.lut-list {
		display: grid;
		gap: 0.4rem;
	}
	.lut-row {
		display: flex;
		align-items: center;
		justify-content: space-between;
		flex-wrap: wrap;
		gap: 0.5rem;
		padding: 0.45rem 0.65rem;
		border-radius: 7px;
		background: var(--elevated);
		border: 1px solid var(--line);
		font-size: 0.84rem;
	}
	.lut-row-actions {
		display: flex;
		align-items: center;
		gap: 0.5rem;
	}
	.lut-rule-form {
		display: flex;
		flex-wrap: wrap;
		align-items: flex-end;
		gap: 0.55rem;
	}
	.lut-rule-form label {
		display: grid;
		gap: 0.2rem;
		font-size: 0.78rem;
		color: var(--muted);
	}
	.small-link {
		font-size: 0.8rem;
	}
	@media (max-width: 42rem) {
		.kv,
		.field-row {
			grid-template-columns: 1fr;
		}
	}
</style>
