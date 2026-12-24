<script lang="ts">
	import {
		api,
		type CardSession,
		type Ingest,
		type UploadCardInference
	} from '#lib/api.ts';
	import {
		cameraConfidenceText,
		cardStatusText,
		fmtBytes,
		fmtDate,
		levelNext,
		levelText
	} from '#lib/format.ts';
	import { page } from '$app/state';
	import {
		BrowserIngest,
		collectFromDataTransfer,
		collectFromFiles,
		inferLabel,
		mergeSelected,
		type FilePhase,
		type IngestProgress,
		type SelectedFile
	} from '#lib/ingest.ts';
	import { hashFile } from '#lib/hash.ts';
	import { live } from '#lib/live.svelte.ts';

	interface CustodyReport {
		total: number;
		newFiles: number;
		oneCopy: number;
		safe: number;
		safeToFormat: boolean;
		files: { path: string; level: string; size: number }[];
	}

	let ingests = $state<Ingest[]>([]);
	let cards = $state<CardSession[]>([]);
	let error = $state('');

	let selected = $state<SelectedFile[]>([]);
	let label = $state('');
	let projectTags = $state('');
	let dragOver = $state(false);
	let runner = $state<BrowserIngest | null>(null);
	let progress = $state<IngestProgress | null>(null);
	let preInference = $state<UploadCardInference | null>(null);
	let checkingCustody = $state(false);
	let custodyProgress = $state('');
	let custodyReport = $state<CustodyReport | null>(null);

	let fileInput = $state<HTMLInputElement>();
	let folderInput = $state<HTMLInputElement>();

	function loadData() {
		Promise.all([api.ingests(), api.cards()])
			.then(([i, c]) => {
				ingests = i.sort((a, b) => b.id.localeCompare(a.id));
				cards = c;
				error = '';
			})
			.catch((e) => (error = e.message));
	}

	$effect(() => {
		void live.custody;
		loadData();
	});

	// `?unsafe` (from the protection panel): only ingests whose card may not be formatted yet.
	const unsafeOnly = $derived(page.url.searchParams.has('unsafe'));
	const shown = $derived(
		unsafeOnly ? ingests.filter((i) => !i.level || i.level in levelNext) : ingests
	);

	const busy = $derived(
		progress !== null &&
			['hashing', 'opening', 'uploading', 'verifying', 'sealing'].includes(progress.phase)
	);
	const inSession = $derived(
		progress !== null && progress.phase !== 'idle' && progress.phase !== 'done' && progress.phase !== 'cancelled'
	);
	const selectedBytes = $derived(selected.reduce((n, x) => n + x.file.size, 0));
	const activeInference = $derived(progress?.cardInference ?? preInference);

	async function runPreInference(items: SelectedFile[]) {
		if (!items.length) {
			preInference = null;
			return;
		}
		try {
			const res = await api.inferCard({
				files: items.map((s) => ({ path: s.path, size: s.file.size })),
				label: label || null
			});
			preInference = res;
			if (!label && res.suggested_label) {
				label = res.suggested_label;
			}
		} catch {
			// Best-effort pre-upload camera/structure hint.
		}
	}

	function addSelection(added: SelectedFile[]) {
		if (!added.length) return;
		if (progress && (progress.phase === 'done' || progress.phase === 'cancelled')) {
			progress = null;
			runner = null;
			selected = [];
			preInference = null;
		}
		selected = mergeSelected(selected, added);
		if (!label) {
			const inferred = inferLabel(selected);
			if (inferred) label = inferred;
		}
		void runPreInference(selected);
	}

	function onFileChange(e: Event) {
		const input = e.currentTarget as HTMLInputElement;
		if (input.files?.length) addSelection(collectFromFiles(input.files));
		input.value = '';
	}

	async function onDrop(e: DragEvent) {
		e.preventDefault();
		dragOver = false;
		if (inSession || !e.dataTransfer) return;
		const items = await collectFromDataTransfer(e.dataTransfer);
		addSelection(items);
	}

	function clearSelection() {
		selected = [];
		label = '';
		projectTags = '';
		progress = null;
		runner = null;
		preInference = null;
		custodyReport = null;
		custodyProgress = '';
	}

	async function checkFolderCustody() {
		if (!selected.length || checkingCustody || inSession) return;
		checkingCustody = true;
		custodyReport = null;
		error = '';
		try {
			const hashed: { path: string; size: number; cid: string }[] = [];
			for (let i = 0; i < selected.length; i++) {
				const s = selected[i];
				custodyProgress = `Hashing ${i + 1}/${selected.length}: ${s.path}`;
				const d = await hashFile(s.file, { both: false });
				hashed.push({ path: s.path, size: s.file.size, cid: d.id });
			}
			custodyProgress = 'Checking archive custody…';
			const archived = new Set(await api.have(hashed.map((h) => h.cid)));
			const levelByCid = new Map<string, string>();
			for (const cid of archived) {
				const w = await api.whereis(cid).catch(() => null);
				levelByCid.set(cid, w?.level ?? 'Ingested');
			}
			let newFiles = 0;
			let oneCopy = 0;
			let safe = 0;
			const files = hashed.map((h) => {
				if (!archived.has(h.cid)) {
					newFiles++;
					return { path: h.path, level: 'None', size: h.size };
				}
				const lvl = levelByCid.get(h.cid) ?? 'Ingested';
				if (lvl === 'SafeToFormat' || lvl === 'Archived') safe++;
				else oneCopy++;
				return { path: h.path, level: lvl, size: h.size };
			});
			custodyReport = {
				total: hashed.length,
				newFiles,
				oneCopy,
				safe,
				safeToFormat: hashed.length > 0 && newFiles === 0 && oneCopy === 0,
				files
			};
		} catch (e) {
			error = (e as Error).message;
		} finally {
			checkingCustody = false;
			custodyProgress = '';
		}
	}

	async function startUpload() {
		if (!selected.length || inSession) return;
		const tagsToApply = projectTags
			.split(/[,;\n]+/)
			.map((s) => s.trim())
			.filter(Boolean);
		const r = new BrowserIngest(selected, label, (p) => {
			progress = p;
			if (p.phase === 'done') {
				const cids = p.files.map((f) => f.cid).filter((c): c is string => Boolean(c));
				if (tagsToApply.length && cids.length) {
					void api
						.updateTags({ contents: cids, add: tagsToApply, remove: [] })
						.catch((e) => {
							error = `Ingest sealed, but applying tags failed: ${(e as Error).message}`;
						})
						.finally(loadData);
				} else {
					loadData();
				}
			}
		});
		runner = r;
		await r.start();
	}

	const phaseLabel: Record<string, string> = {
		hashing: 'Hashing files (BLAKE3 + XXH64)',
		opening: 'Opening ingest & checking duplicates',
		uploading: 'Uploading new files',
		verifying: 'Re-reading files for verification',
		sealing: 'Sealing ingest',
		paused: 'Paused',
		done: 'Ingest sealed',
		failed: 'Upload paused on error',
		cancelled: 'Cancelled'
	};

	const filePhaseText = (f: { phase: FilePhase; uploaded: number; size: number; error?: string }) => {
		switch (f.phase) {
			case 'queued':
				return 'queued';
			case 'hashing':
				return 'hashing…';
			case 'hashed':
				return 'hashed';
			case 'already-archived':
				return 'already archived';
			case 'uploading':
				return f.size ? `uploading ${Math.round((f.uploaded / f.size) * 100)}%` : 'uploading…';
			case 'uploaded':
				return 'uploaded';
			case 'verifying':
				return 'verifying…';
			case 'verified':
				return 'verified';
			case 'error':
				return f.error ?? 'error';
		}
	};

	const progressPct = $derived.by(() => {
		if (!progress) return 0;
		const t = progress.totalBytes || 1;
		switch (progress.phase) {
			case 'hashing':
				return Math.round((progress.hashedBytes / t) * 100);
			case 'opening':
				return 100;
			case 'uploading':
				return progress.uploadTotalBytes
					? Math.round((progress.uploadedBytes / progress.uploadTotalBytes) * 100)
					: 100;
			case 'verifying':
				return Math.round((progress.verifiedBytes / t) * 100);
			case 'sealing':
			case 'done':
				return 100;
			default:
				return progress.uploadTotalBytes
					? Math.round((progress.uploadedBytes / progress.uploadTotalBytes) * 100)
					: Math.round((progress.hashedBytes / t) * 100);
		}
	});

	// IDs start with their time (ULID-like): newest first is ID order.
	const when = (i: Ingest) => i.dir?.split('/').pop()?.split('_')[0] ?? '';
</script>

<h1>Ingests and imports</h1>

<section class="panel upload" aria-label="Upload footage" data-testid="upload-panel">
	<h2>Upload footage</h2>
	<p class="muted">
		Files and folders go through the verified ingest protocol (BLAKE3 + XXH64, deduplication,
		SD card &amp; camera inference, resumable chunked upload, second-read verification, and seal).
	</p>

	{#if !inSession && progress?.phase !== 'done'}
		<div
			class="dropzone"
			class:over={dragOver}
			role="region"
			aria-label="Drop files or folders to ingest"
			ondragover={(e) => {
				e.preventDefault();
				dragOver = true;
			}}
			ondragleave={() => (dragOver = false)}
			ondrop={onDrop}
		>
			<p class="drop-title">Drop files or a folder here</p>
			<div class="actions">
				<button type="button" onclick={() => fileInput?.click()}>Choose files</button>
				<button type="button" onclick={() => folderInput?.click()}>Choose folder</button>
			</div>
			<input
				bind:this={fileInput}
				class="sr-only"
				type="file"
				multiple
				aria-label="Upload files"
				onchange={onFileChange}
			/>
			<input
				bind:this={folderInput}
				class="sr-only"
				type="file"
				multiple
				webkitdirectory
				aria-label="Upload folder"
				onchange={onFileChange}
			/>
		</div>

		{#if selected.length}
			{#if preInference}
				<div class="inference-banner" data-testid="card-inference">
					<span class="card-badge {preInference.status}">
						{cardStatusText[preInference.status] ?? preInference.status}
					</span>
					<span>{preInference.summary}</span>
				</div>
			{/if}
			<div class="selected-bar">
				<label>
					Label <input type="text" bind:value={label} placeholder="optional (e.g. card or shoot name)" />
				</label>
				<label>
					Project tag(s) <input type="text" bind:value={projectTags} placeholder="optional (e.g. animal-documentary-part-10)" />
				</label>
				<span class="muted">{selected.length} file(s) · {fmtBytes(selectedBytes)}</span>
				<div class="actions">
					<button type="button" class="primary" disabled={checkingCustody} onclick={startUpload}>Start ingest</button>
					<button type="button" disabled={checkingCustody} onclick={checkFolderCustody}>
						{checkingCustody ? custodyProgress || 'Checking…' : 'Check safe to format'}
					</button>
					<button type="button" disabled={checkingCustody} onclick={clearSelection}>Clear</button>
				</div>
			</div>
			{#if custodyReport}
				<div class="custody-report" class:safe={custodyReport.safeToFormat} data-testid="custody-report">
					<div class="custody-head">
						<span class="level {custodyReport.safeToFormat ? 'SafeToFormat' : 'None'}">
							{custodyReport.safeToFormat ? 'Safe to format' : 'NOT safe to format'}
						</span>
						<span>
							{custodyReport.total} file(s): {custodyReport.safe} safe · {custodyReport.oneCopy} one-copy · {custodyReport.newFiles} new
						</span>
					</div>
					<p class="muted small-note">
						Automatic SD card drive detection and safe eject require native <code>tapelib-desktop</code>.
					</p>
				</div>
			{/if}
			<details class="file-list" open={selected.length <= 8}>
				<summary>Selected files ({selected.length})</summary>
				<ul>
					{#each selected as s (s.path)}
						<li><code>{s.path}</code> <span class="muted">{fmtBytes(s.file.size)}</span></li>
					{/each}
				</ul>
			</details>
		{/if}
	{/if}

	{#if progress}
		<div class="status" data-testid="upload-status">
			<div class="status-head">
				<strong>{phaseLabel[progress.phase] ?? progress.phase}</strong>
				<span class="muted">
					{#if progress.phase === 'uploading'}
						{fmtBytes(progress.uploadedBytes)} / {fmtBytes(progress.uploadTotalBytes)}
						{#if progress.alreadyArchivedFiles}
							· {progress.alreadyArchivedFiles} already archived
						{/if}
					{:else if progress.phase === 'hashing'}
						{fmtBytes(progress.hashedBytes)} / {fmtBytes(progress.totalBytes)}
					{:else if progress.phase === 'verifying'}
						{fmtBytes(progress.verifiedBytes)} / {fmtBytes(progress.totalBytes)}
					{:else if progress.phase === 'done' && progress.sealed}
						{progress.sealed.report.new_files} new, {progress.sealed.report.already_archived_files} already archived ·
						<span class="level {progress.sealed.level}">{levelText[progress.sealed.level]}</span>
					{:else}
						{progress.totalFiles} file(s) · {fmtBytes(progress.totalBytes)}
					{/if}
				</span>
			</div>

			{#if activeInference}
				<div class="inference-banner" data-testid="card-inference">
					<span class="card-badge {activeInference.status}">
						{cardStatusText[activeInference.status] ?? activeInference.status}
					</span>
					<span>{activeInference.summary}</span>
				</div>
			{/if}

			{#if progress.phase !== 'done' && progress.phase !== 'cancelled'}
				<progress max="100" value={progressPct}></progress>
			{/if}

			{#if progress.currentFile && busy}
				<p class="muted current"><code>{progress.currentFile}</code></p>
			{/if}

			{#if progress.error}
				<p class="error" role="alert">{progress.error}</p>
			{/if}

			<div class="actions">
				{#if busy}
					<button type="button" onclick={() => runner?.pause()}>Pause</button>
					<button type="button" onclick={() => runner?.cancel()}>Cancel</button>
				{:else if progress.phase === 'paused'}
					<button type="button" class="primary" onclick={() => runner?.resume()}>Resume</button>
					<button type="button" onclick={() => runner?.cancel()}>Cancel</button>
				{:else if progress.phase === 'failed'}
					<button type="button" class="primary" onclick={() => runner?.retry()}>Retry</button>
					<button type="button" onclick={() => runner?.cancel()}>Cancel</button>
				{:else if progress.phase === 'done' || progress.phase === 'cancelled'}
					<button type="button" onclick={clearSelection}>Upload more</button>
				{/if}
			</div>

			{#if progress.files.length}
				<details class="file-list">
					<summary>Files ({progress.files.length})</summary>
					<ul>
						{#each progress.files as f (f.path)}
							<li>
								<code>{f.path}</code>
								<span class="muted">{fmtBytes(f.size)} · {filePhaseText(f)}</span>
							</li>
						{/each}
					</ul>
				</details>
			{/if}
		</div>
	{/if}
</section>

{#if error}<p class="error" role="alert">{error}</p>{/if}

{#if cards.length}
	<section class="cards-section" aria-label="Inferred SD cards" data-testid="cards">
		<h2>Inferred SD cards</h2>
		<p class="muted section-sub">
			Cards are linked across uploads whenever old files remain on the card. A formatted card has no
			overlapping files and starts a new card session.
		</p>
		<ul class="card-list">
			{#each cards as card (card.id)}
				<li class="panel card-item">
					<div class="card-top">
						<div class="card-title">
							<strong>{card.label}</strong>
							{#if card.camera}
								<span class="meta-pill" title={`${cameraConfidenceText[card.camera.confidence] ?? card.camera.confidence}: ${card.camera.evidence}`}>
									{card.camera.name}
								</span>
							{/if}
							{#if card.card_structure}
								<span class="meta-pill muted">{card.card_structure}</span>
							{/if}
							{#if card.formatted_from}
								<span class="card-badge formatted-new-card">Formatted (new card)</span>
							{/if}
						</div>
						{#if card.latest_level}
							<span class="level {card.latest_level}">{levelText[card.latest_level] ?? card.latest_level}</span>
						{/if}
					</div>
					<p class="muted card-stats">
						{card.total_unique_files} unique file(s) · {fmtBytes(card.total_bytes)} ·
						{card.ingests.length} read(s) · last seen {fmtDate(card.last_seen)}
					</p>
					<details class="reads-list" open={card.ingests.length > 1}>
						<summary>Card read history ({card.ingests.length})</summary>
						<ul>
							{#each card.ingests as step (step.ingest_id)}
								<li>
									<span class="card-badge {step.status}">{cardStatusText[step.status] ?? step.status}</span>
									<span>
										<code>{step.ingest_id.slice(0, 10)}</code> · {fmtDate(step.detected_at)} ·
										{step.new_files} new, {step.old_files_still_on_card} old still on card
										{#if step.removed_since_previous > 0}
											· {step.removed_since_previous} removed since previous read
										{/if}
									</span>
								</li>
							{/each}
						</ul>
					</details>
				</li>
			{/each}
		</ul>
	</section>
{/if}

<h2>All ingests</h2>
{#if unsafeOnly}
	<p data-testid="unsafe-filter">
		Showing the {shown.length} ingest(s) not safe to format yet, with what each still needs.
		<a href="/ingests">Show all</a>
	</p>
{/if}
<table data-testid="ingests">
	<thead><tr><th>When</th><th>Source</th><th>State</th><th>Protection</th><th>Notes</th></tr></thead>
	<tbody>
		{#each shown as i (i.id)}
			<tr>
				<td>{when(i) || i.id.slice(0, 10)}</td>
				<td>{i.source_kind ?? '—'}</td>
				<td>{i.state}</td>
				<td>
					{#if i.level}<span class="level {i.level}">{levelText[i.level]}</span>{:else}—{/if}
				</td>
				<td>
					{#if i.state === 'sealed' && (!i.level || i.level in levelNext)}<span>{levelNext[i.level ?? 'None']}</span>{/if}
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

<style>
	.upload {
		margin-bottom: 1.5rem;
	}
	.upload h2 {
		margin-top: 0;
	}
	.dropzone {
		border: 2px dashed var(--line);
		border-radius: 8px;
		padding: 1.25rem;
		text-align: center;
		transition: border-color 0.15s ease, background-color 0.15s ease;
	}
	.dropzone.over {
		border-color: var(--accent);
		background: color-mix(in srgb, var(--accent) 8%, transparent);
	}
	.drop-title {
		margin: 0 0 0.6rem;
	}
	.actions {
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem;
		justify-content: center;
	}
	.status .actions,
	.selected-bar .actions {
		justify-content: flex-start;
	}
	.selected-bar {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 0.75rem 1rem;
		margin-top: 0.9rem;
	}
	.selected-bar label {
		display: inline-flex;
		align-items: center;
		gap: 0.4rem;
	}
	.inference-banner {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.5rem;
		margin-top: 0.75rem;
		padding: 0.55rem 0.75rem;
		border: 1px solid var(--line);
		border-radius: 8px;
		background: var(--bg);
		font-size: 0.88rem;
	}
	.card-badge {
		display: inline-block;
		padding: 0.08rem 0.5rem;
		border-radius: 999px;
		font-size: 0.76rem;
		font-weight: 600;
		white-space: nowrap;
		background: color-mix(in srgb, var(--accent) 16%, transparent);
		color: var(--accent);
	}
	.card-badge.unformatted-continuation,
	.card-badge.duplicate-read {
		background: color-mix(in srgb, var(--l-ingested) 16%, transparent);
		color: var(--l-ingested);
	}
	.card-badge.new-card,
	.card-badge.formatted-new-card {
		background: color-mix(in srgb, var(--l-safe) 16%, transparent);
		color: var(--l-safe);
	}
	.meta-pill {
		font-size: 0.78rem;
		padding: 0.08rem 0.5rem;
		border: 1px solid var(--line);
		border-radius: 999px;
		background: var(--bg);
	}
	.cards-section { margin-bottom: 1.5rem; }
	.section-sub { margin: 0 0 0.75rem; font-size: 0.9rem; }
	.card-list { list-style: none; padding: 0; margin: 0; display: grid; gap: 0.65rem; }
	.card-top { display: flex; justify-content: space-between; align-items: center; gap: 0.6rem; flex-wrap: wrap; }
	.card-title { display: flex; align-items: center; gap: 0.45rem; flex-wrap: wrap; }
	.card-stats { margin: 0.35rem 0 0; font-size: 0.88rem; }
	.reads-list { margin-top: 0.5rem; font-size: 0.86rem; }
	.reads-list summary { cursor: pointer; color: var(--muted); }
	.reads-list ul { list-style: none; padding: 0; margin: 0.4rem 0 0; display: grid; gap: 0.35rem; }
	.reads-list li { display: flex; align-items: center; gap: 0.5rem; flex-wrap: wrap; }

	.status {
		display: grid;
		gap: 0.6rem;
		margin-top: 0.75rem;
	}
	.status-head {
		display: flex;
		flex-wrap: wrap;
		justify-content: space-between;
		gap: 0.5rem;
		align-items: baseline;
	}
	progress {
		width: 100%;
		height: 0.65rem;
		accent-color: var(--accent);
	}
	.current {
		margin: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.file-list {
		margin-top: 0.5rem;
		font-size: 0.9rem;
	}
	.file-list summary {
		cursor: pointer;
		color: var(--muted);
	}
	.file-list ul {
		list-style: none;
		padding: 0;
		margin: 0.4rem 0 0;
		max-height: 12rem;
		overflow: auto;
		display: grid;
		gap: 0.2rem;
	}
	.file-list li {
		display: flex;
		justify-content: space-between;
		gap: 1rem;
	}
	.custody-report {
		margin-top: 0.65rem;
		padding: 0.7rem 0.85rem;
		border-radius: 8px;
		background: var(--elevated);
		border: 1px solid var(--l-none);
		display: grid;
		gap: 0.35rem;
	}
	.custody-report.safe {
		border-color: var(--l-safe);
	}
	.custody-head {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.6rem;
		font-size: 0.86rem;
	}
	.small-note {
		margin: 0;
		font-size: 0.78rem;
	}
	.sr-only {
		position: absolute;
		width: 1px;
		height: 1px;
		padding: 0;
		margin: -1px;
		overflow: hidden;
		clip: rect(0, 0, 0, 0);
		white-space: nowrap;
		border: 0;
	}
</style>
