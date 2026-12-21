<script lang="ts">
	import { api, type Ingest } from '#lib/api.ts';
	import { fmtBytes, levelText } from '#lib/format.ts';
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
	import { live } from '#lib/live.svelte.ts';

	let ingests = $state<Ingest[]>([]);
	let error = $state('');

	let selected = $state<SelectedFile[]>([]);
	let label = $state('');
	let dragOver = $state(false);
	let runner = $state<BrowserIngest | null>(null);
	let progress = $state<IngestProgress | null>(null);

	let fileInput = $state<HTMLInputElement>();
	let folderInput = $state<HTMLInputElement>();

	function loadIngests() {
		api
			.ingests()
			.then((i) => {
				ingests = i.sort((a, b) => b.id.localeCompare(a.id));
				error = '';
			})
			.catch((e) => (error = e.message));
	}

	$effect(() => {
		void live.version;
		loadIngests();
	});

	const busy = $derived(
		progress !== null &&
			['hashing', 'opening', 'uploading', 'verifying', 'sealing'].includes(progress.phase)
	);
	const inSession = $derived(
		progress !== null && progress.phase !== 'idle' && progress.phase !== 'done' && progress.phase !== 'cancelled'
	);
	const selectedBytes = $derived(selected.reduce((n, x) => n + x.file.size, 0));

	function addSelection(added: SelectedFile[]) {
		if (!added.length) return;
		if (progress && (progress.phase === 'done' || progress.phase === 'cancelled')) {
			progress = null;
			runner = null;
			selected = [];
		}
		selected = mergeSelected(selected, added);
		if (!label) {
			const inferred = inferLabel(selected);
			if (inferred) label = inferred;
		}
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
		progress = null;
		runner = null;
	}

	async function startUpload() {
		if (!selected.length || inSession) return;
		const r = new BrowserIngest(selected, label, (p) => {
			progress = p;
			if (p.phase === 'done') loadIngests();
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
		resumable chunked upload, second-read verification, and seal).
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
			<div class="selected-bar">
				<label>
					Label <input type="text" bind:value={label} placeholder="optional (e.g. card or shoot name)" />
				</label>
				<span class="muted">{selected.length} file(s) · {fmtBytes(selectedBytes)}</span>
				<div class="actions">
					<button type="button" class="primary" onclick={startUpload}>Start ingest</button>
					<button type="button" onclick={clearSelection}>Clear</button>
				</div>
			</div>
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
