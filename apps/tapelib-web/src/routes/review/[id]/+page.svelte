<script lang="ts">
	// Review one clip: plays prebuilt proxy or live-transcoded/remuxed fragmented MP4, and shows
	// every piece of technical, camera, card, custody, derivative, and raw metadata.
	import { page } from '$app/state';
	import {
		api,
		originalUrl,
		posterUrl,
		type AnalysisExecutor,
		type ClipAnalysis,
		type ClipFields,
		type ClipMarker,
		type ContentMetadata,
		type ContentTranscriptResponse,
		type LutCatalog,
		type Proposal,
		type SceneChapter,
		type SelectReel,
		type VisualMomentMatch
	} from '#lib/api.ts';
	import { live } from '#lib/live.svelte.ts';
	import {
		cameraConfidenceText,
		cardStatusText,
		clipLargeArrays,
		fileName,
		fmtBitrate,
		fmtBytes,
		fmtDate,
		fmtDuration,
		fmtMetaValue,
		hasLargeArray,
		levelText
	} from '#lib/format.ts';
	import VideoPlayer from '#lib/player/VideoPlayer.svelte';
	import type { PlayerConfig } from '#lib/player/types.ts';

	const id = $derived(page.params.id ?? '');
	const browsingProject = $derived(page.url.searchParams.get('project') ?? undefined);
	let meta = $state<ContentMetadata | null>(null);
	let lutCatalog = $state<LutCatalog | null>(null);
	let analysis = $state<ClipAnalysis | null>(null);
	let clipFields = $state<ClipFields | null>(null);
	let clipProposals = $state<Proposal[]>([]);
	let transcript = $state<ContentTranscriptResponse | null>(null);
	let similarClips = $state<VisualMomentMatch[]>([]);
	let chapters = $state<SceneChapter[]>([]);
	let markers = $state<ClipMarker[]>([]);
	let selectReels = $state<SelectReel[]>([]);
	let targetReelId = $state('');
	let newReelName = $state('');
	let markInS = $state<number | null>(null);
	let markOutS = $state<number | null>(null);
	let selectLabel = $state('');
	let selectNotice = $state('');
	let markerLabel = $state('');
	let markerNote = $state('');
	let markerColor = $state('BLUE');
	let markerError = $state('');
	let transcriptQuery = $state('');
	let queueNotice = $state('');
	let playerRef = $state<{ seekTo: (t: number) => void; currentTime: () => number } | null>(null);

	const MARKER_COLORS = ['BLUE', 'GREEN', 'YELLOW', 'ORANGE', 'RED', 'PURPLE', 'CYAN', 'MAGENTA'];

	function fmtTc(sec: number): string {
		const s = Math.max(0, sec);
		const m = Math.floor(s / 60);
		const rem = (s % 60).toFixed(1).padStart(4, '0');
		return `${m}:${rem}`;
	}

	async function addMarkerAtPlayhead() {
		if (!id || !markerLabel.trim()) return;
		markerError = '';
		const t = playerRef?.currentTime() ?? 0;
		try {
			const created = await api.createMarker(id, {
				start_s: Number(t.toFixed(2)),
				duration_s: 0,
				label: markerLabel.trim(),
				note: markerNote.trim(),
				color: markerColor
			});
			markers = [...markers, created].sort((a, b) => a.start_s - b.start_s);
			markerLabel = '';
			markerNote = '';
		} catch (e) {
			markerError = e instanceof Error ? e.message : String(e);
		}
	}

	async function removeClipMarker(markerId: string) {
		if (!id) return;
		markerError = '';
		try {
			await api.deleteMarker(id, markerId);
			markers = markers.filter((m) => m.id !== markerId);
		} catch (e) {
			markerError = e instanceof Error ? e.message : String(e);
		}
	}

	async function addRangeToSelects(startS: number, endS: number, labelText?: string) {
		if (!id) return;
		const lo = Math.max(0, Math.min(startS, endS));
		const hi = Math.max(lo + 0.2, Math.max(startS, endS));
		selectNotice = '';
		try {
			const item = {
				id: '',
				content_id: id,
				start_s: Number(lo.toFixed(2)),
				end_s: Number(hi.toFixed(2)),
				label: (labelText ?? selectLabel).trim() || displayName
			};
			let reel = selectReels.find((r) => r.id === targetReelId);
			if (!reel) {
				const name = newReelName.trim() || 'Selects Reel';
				reel = await api.createSelect({ name, items: [item] });
				selectReels = [reel, ...selectReels];
				targetReelId = reel.id;
				newReelName = '';
			} else {
				const updated = await api.updateSelect(reel.id, {
					items: [...(reel.items ?? []), item]
				});
				selectReels = selectReels.map((r) => (r.id === updated.id ? updated : r));
				reel = updated;
			}
			selectLabel = '';
			selectNotice = `Added ${fmtTc(lo)}–${fmtTc(hi)} to "${reel.name}" (${(reel.items ?? []).length} clips). Export on Proxies & Edit.`;
		} catch (e) {
			selectNotice = e instanceof Error ? e.message : String(e);
		}
	}
	const initialTime = $derived.by(() => {
		const raw = page.url.searchParams.get('t');
		if (!raw) return null;
		const v = Number(raw);
		return Number.isFinite(v) && v >= 0 ? v : null;
	});
	const filteredTranscript = $derived.by(() => {
		const segs = transcript?.segments ?? [];
		const q = transcriptQuery.trim().toLowerCase();
		if (!q) return segs;
		return segs.filter((s) => s.text.toLowerCase().includes(q));
	});
	async function queueSemanticAnalyzer(analyzer: 'speech.whisper' | 'visual.embed') {
		if (!id) return;
		queueNotice = '';
		try {
			await api.enqueueAnalysis(id, analyzer, true);
			queueNotice = `Queued ${analyzer} job for worker execution.`;
		} catch (e) {
			queueNotice = e instanceof Error ? e.message : String(e);
		}
	}
	let proposalBusy = $state<string | null>(null);
	let analysisMode = $state<AnalysisExecutor>('both');
	let analyzing = $state(false);
	let loading = $state(true);
	let loadError = $state('');
	let copied = $state('');
	let newTag = $state('');
	let tagBusy = $state(false);
	let tagError = $state('');
	let expandedMetaKeys = $state<Record<string, boolean>>({});
	let showFullRawJson = $state(false);

	function toggleMetaKey(key: string) {
		expandedMetaKeys = { ...expandedMetaKeys, [key]: !expandedMetaKeys[key] };
	}

	async function addTag() {
		const t = newTag.trim();
		if (!t || !meta || tagBusy) return;
		tagBusy = true;
		tagError = '';
		try {
			const idx = await api.updateTags({ contents: [meta.id], add: [t], remove: [] });
			meta = { ...meta, tags: idx.by_content[meta.id] ?? meta.tags };
			newTag = '';
		} catch (e) {
			tagError = e instanceof Error ? e.message : String(e);
		} finally {
			tagBusy = false;
		}
	}

	let lastRemovedTag = $state<string | null>(null);

	async function removeTag(tag: string) {
		if (!meta || tagBusy) return;
		tagBusy = true;
		tagError = '';
		try {
			const idx = await api.updateTags({ contents: [meta.id], add: [], remove: [tag] });
			meta = { ...meta, tags: idx.by_content[meta.id] ?? [] };
			lastRemovedTag = tag;
		} catch (e) {
			tagError = e instanceof Error ? e.message : String(e);
		} finally {
			tagBusy = false;
		}
	}

	async function undoRemoveTag() {
		if (!meta || !lastRemovedTag || tagBusy) return;
		const restore = lastRemovedTag;
		tagBusy = true;
		tagError = '';
		try {
			const idx = await api.updateTags({ contents: [meta.id], add: [restore], remove: [] });
			meta = { ...meta, tags: idx.by_content[meta.id] ?? meta.tags };
			lastRemovedTag = null;
		} catch (e) {
			tagError = e instanceof Error ? e.message : String(e);
		} finally {
			tagBusy = false;
		}
	}

	let loadGen = 0;
	let activeAbort: AbortController | null = null;

	async function refreshAnalysisAndProposals(expectedGen = loadGen) {
		const targetId = id;
		if (!targetId) return;
		const [a, f, p, tr, sim, ch, mk, reels] = await Promise.all([
			api.clipAnalysis(targetId).catch(() => null),
			api.clipFields(targetId).catch(() => null),
			api.proposals(targetId).catch(() => [] as Proposal[]),
			api.clipTranscript(targetId).catch(() => null),
			api.clipSimilar(targetId).catch(() => [] as VisualMomentMatch[]),
			api.clipChapters(targetId).catch(() => [] as SceneChapter[]),
			api.clipMarkers(targetId).catch(() => [] as ClipMarker[]),
			api.selects().catch(() => [] as SelectReel[])
		]);
		if (expectedGen !== loadGen || id !== targetId) return;
		if (a) analysis = a;
		if (f) clipFields = f;
		clipProposals = p;
		transcript = tr;
		similarClips = sim;
		chapters = ch;
		markers = mk;
		selectReels = reels;
		if (!targetReelId && reels.length > 0) targetReelId = reels[0].id;
	}

	async function load(forceInspect = false) {
		const targetId = id;
		if (!targetId) return;
		activeAbort?.abort();
		activeAbort = new AbortController();
		const gen = ++loadGen;
		loading = true;
		loadError = '';
		meta = null;
		analysis = null;
		clipFields = null;
		clipProposals = [];

		// Kick off secondary panel requests immediately in parallel without blocking initial render!
		void api
			.luts()
			.then((lc) => {
				if (gen === loadGen && id === targetId) lutCatalog = lc;
			})
			.catch(() => {});
		void api
			.clipAnalysis(targetId)
			.then((a) => {
				if (gen === loadGen && id === targetId) analysis = a;
			})
			.catch(() => {});
		void api
			.clipFields(targetId)
			.then((f) => {
				if (gen === loadGen && id === targetId) clipFields = f;
			})
			.catch(() => {});
		void api
			.proposals(targetId)
			.then((p) => {
				if (gen === loadGen && id === targetId) clipProposals = p;
			})
			.catch(() => {});

		try {
			// Phase 1 (instant, <20ms): pure ReadPool + LibraryMemo + cached/disk MediaInspection!
			const fast = await api.metadata(targetId, false, browsingProject);
			if (gen !== loadGen || id !== targetId) return;
			meta = fast;
			if (fast.analysis_mode) {
				analysisMode = fast.analysis_mode;
			}
			loading = false;

			// Phase 2 (background): if deep GStreamer inspection wasn't cached yet, fetch it
			// asynchronously and merge ONLY stream/camera fields so live tag edits are never overwritten.
			if (forceInspect || (!fast.media && !fast.media_error)) {
				void api
					.metadata(targetId, true, browsingProject)
					.then((deep) => {
						if (gen !== loadGen || id !== targetId || !meta || meta.id !== deep.id) return;
						meta = {
							...meta,
							media: deep.media,
							media_error: deep.media_error,
							camera: deep.camera ?? meta.camera,
							color_profile: deep.color_profile ?? meta.color_profile,
							resolved_lut: deep.resolved_lut ?? meta.resolved_lut,
							streamable: deep.streamable,
							stream_presets: deep.stream_presets
						};
					})
					.catch(() => {});
			}
		} catch (e) {
			if (gen !== loadGen || id !== targetId) return;
			loadError = (e as Error).message;
			loading = false;
		}
	}

	async function runAnalyzeNow(force = false) {
		if (!id || analyzing) return;
		analyzing = true;
		try {
			analysis = await api.analyzeClip(id, force);
			await refreshAnalysisAndProposals();
		} catch (e) {
			loadError = (e as Error).message;
		} finally {
			analyzing = false;
		}
	}

	async function decideProposal(pid: string, accept: boolean) {
		if (proposalBusy) return;
		proposalBusy = pid;
		try {
			if (accept) {
				await api.acceptProposal(pid);
			} else {
				await api.rejectProposal(pid);
			}
			await refreshAnalysisAndProposals();
		} catch (e) {
			loadError = (e as Error).message;
		} finally {
			proposalBusy = null;
		}
	}

	$effect(() => {
		void id;
		load();
	});

	$effect(() => {
		const rev = live.analysis;
		if (rev > 0 && id && (!live.lastAnalysisContent || live.lastAnalysisContent === id)) {
			void refreshAnalysisAndProposals();
		}
	});

	const proxyDerivative = $derived(
		meta?.derivatives.find(
			(d) => d.recipe === 'h264-gop12-half' || d.recipe === 'h264-gop12-quarter'
		) ?? null
	);

	const primaryVideo = $derived(meta?.media?.video.find((v) => !v.is_image) ?? null);
	const fps = $derived(
		primaryVideo && primaryVideo.fps > 1
			? primaryVideo.fps
			: typeof meta?.probe?.fields?.fps === 'number'
				? (meta.probe.fields.fps as number)
				: 25
	);
	const totalDuration = $derived(
		meta?.media?.duration_s ?? meta?.clip?.duration_s ?? null
	);
	const displayName = $derived(
		meta?.clip?.primary
			? fileName(meta.clip.primary)
			: meta?.holder?.file_name ?? (id ? `${id.slice(0, 16)}…` : 'Clip')
	);
	const probeEntries = $derived(
		meta?.probe ? Object.entries(meta.probe.fields).sort(([a], [b]) => a.localeCompare(b)) : []
	);
	const containerTags = $derived(
		meta?.media ? Object.entries(meta.media.tags).sort(([a], [b]) => a.localeCompare(b)) : []
	);
	const playerConfig = $derived<PlayerConfig | null>(
		meta && (meta.streamable || proxyDerivative)
			? {
					contentId: meta.id,
					fileName: displayName,
					posterUrl: posterUrl(meta.id, undefined, 960),
					originalUrl: originalUrl(meta.id),
					durationS: totalDuration,
					fps,
					proxyRecipe: proxyDerivative?.recipe ?? null,
					streamable: meta.streamable,
					streamPresets: meta.stream_presets
				}
			: null
	);

	async function copyText(label: string, text: string) {
		try {
			await navigator.clipboard.writeText(text);
			copied = label;
			setTimeout(() => {
				if (copied === label) copied = '';
			}, 1500);
		} catch {
			// Clipboard API unavailable in non-secure context.
		}
	}
</script>

<nav class="crumbs" aria-label="Breadcrumb">
	<a href="/">← Shoots</a>
	{#if meta?.shoot_name}
		<span class="muted">/ {meta.shoot_name}</span>
	{/if}
</nav>

{#if loadError}
	<p class="error" role="alert">{loadError}</p>
{/if}

<header class="clip-head">
	<div class="title-row">
		<h1>{displayName}</h1>
		{#if meta}
			<span class="level {meta.level}">{levelText[meta.level] ?? meta.level}</span>
		{/if}
	</div>
	{#if meta}
		<div class="summary-strip" data-testid="metadata-summary">
			{#if meta.camera}
				<span class="chip" title={`Camera inferred from ${cameraConfidenceText[meta.camera.confidence] ?? meta.camera.confidence}: ${meta.camera.evidence}`}>
					<strong>{meta.camera.name}</strong>
					<span class="muted">({cameraConfidenceText[meta.camera.confidence] ?? meta.camera.confidence})</span>
				</span>
			{/if}
			{#if meta.color_profile}
				<span
					class="chip"
					class:log-chip={meta.color_profile.is_log}
					class:rtl-chip={meta.color_profile.baked_lut}
					data-testid="color-profile-chip"
					title={meta.color_profile.evidence}
				>
					<strong>{meta.color_profile.label}</strong>
					{#if meta.color_profile.primaries}<span class="muted">· {meta.color_profile.primaries}</span>{/if}
				</span>
			{/if}
			{#if meta.resolved_lut}
				<span class="chip ok-chip" data-testid="resolved-lut-chip" title={`Matched via ${meta.resolved_lut.matched_scope}`}>
					LUT: <strong>{meta.resolved_lut.lut.name}</strong>
					<span class="muted">({meta.resolved_lut.matched_scope})</span>
				</span>
			{/if}
			{#if meta.lens_estimate}
				{@const lens = meta.lens_estimate}
				<span
					class="chip"
					data-testid="lens-estimate-chip"
					title={`${lens.evidence} · Horizontal FoV ~${lens.horizontal_fov_deg.toFixed(0)}° · Confidence ${Math.round(lens.confidence * 100)}%`}
				>
					<strong>{lens.source === 'metadata-exact' ? '' : '~'}{Math.round(lens.focal_mm_ff)}mm FF eq.</strong>
					<span class="muted">· {lens.angle_class}</span>
				</span>
			{/if}
			{#if primaryVideo}
				<span class="chip tabular">{primaryVideo.width}×{primaryVideo.height}{#if primaryVideo.fps > 0} · {primaryVideo.fps.toFixed(primaryVideo.fps % 1 === 0 ? 0 : 2)} fps{/if}</span>
				<span class="chip">{primaryVideo.codec.replace('video/x-', '').toUpperCase()}</span>
			{/if}
			{#if totalDuration !== null}
				<span class="chip tabular">{fmtDuration(totalDuration)}</span>
			{/if}
			{#if meta.size !== null && meta.size !== undefined}
				<span class="chip tabular">{fmtBytes(meta.size)}</span>
			{/if}
			{#if meta.media?.container}
				<span class="chip">{meta.media.container}</span>
			{/if}
			{#if meta.card}
				<a class="chip link-chip" href="/ingests">Card: {meta.card.label}</a>
			{/if}
			{#each meta.tags as t (t)}
				<span class="chip tag-chip">
					#{t}
					<button type="button" class="tag-x" aria-label={`Remove ${t}`} onclick={() => removeTag(t)}>×</button>
				</span>
			{/each}
			<form class="inline-tag-form" onsubmit={(e) => { e.preventDefault(); addTag(); }}>
				<input type="text" bind:value={newTag} placeholder="+ project tag" aria-label="Add project tag" />
				<button type="submit" class="small" disabled={!newTag.trim() || tagBusy}>Add</button>
			</form>
			{#if lastRemovedTag}
				<span class="chip">
					Removed #{lastRemovedTag}
					<button type="button" class="small" onclick={undoRemoveTag} disabled={tagBusy}>Undo</button>
				</span>
			{/if}
			{#if tagError}
				<span class="error" role="alert">{tagError}</span>
			{/if}
		</div>
	{/if}
</header>

<section class="panel player-panel" aria-label="Video player" data-testid="player-panel">
	{#if playerConfig}
		<VideoPlayer
			bind:this={playerRef}
			config={playerConfig}
			{analysis}
			{analysisMode}
			{analyzing}
			onAnalyzeNow={runAnalyzeNow}
			luts={lutCatalog?.luts ?? []}
			defaultLut={meta?.resolved_lut ?? null}
			{initialTime}
			{markers}
		/>
	{:else if loading}
		<p class="muted">Inspecting media…</p>
	{:else}
		<p class="muted">
			This file is not a streamable video.
			<a href={originalUrl(id)} download={displayName}>Download original</a>
		</p>
	{/if}
</section>

{#if meta}
	<div class="meta-grid" data-testid="metadata-inspector">
		<!-- Scene Chapters & Subclip Selects -->
		<section class="panel meta-card" data-testid="chapters-selects-panel">
			<div class="card-head">
				<h2>Scene Chapters &amp; Selects</h2>
				<a class="small-text" href="/edit">Open Select Reels →</a>
			</div>
			<div class="select-bar">
				<button type="button" class="small" onclick={() => (markInS = playerRef?.currentTime() ?? 0)}>
					In: {markInS != null ? fmtTc(markInS) : '—'}
				</button>
				<button type="button" class="small" onclick={() => (markOutS = playerRef?.currentTime() ?? 0)}>
					Out: {markOutS != null ? fmtTc(markOutS) : '—'}
				</button>
				<select bind:value={targetReelId} aria-label="Target select reel">
					<option value="">+ New reel…</option>
					{#each selectReels as r (r.id)}
						<option value={r.id}>{r.name} ({(r.items ?? []).length})</option>
					{/each}
				</select>
				{#if !targetReelId}
					<input type="text" bind:value={newReelName} placeholder="Reel name" aria-label="New reel name" />
				{/if}
				<input type="text" bind:value={selectLabel} placeholder="Subclip label (optional)" aria-label="Subclip label" />
				<button
					type="button"
					class="primary small"
					disabled={markInS == null || markOutS == null || Math.abs(markOutS - markInS) < 0.1}
					onclick={() => markInS != null && markOutS != null && addRangeToSelects(markInS, markOutS)}
				>
					+ Add Select
				</button>
			</div>
			{#if selectNotice}
				<p class="muted small-text">{selectNotice}</p>
			{/if}
			{#if chapters.length > 0}
				<div class="chapter-grid">
					{#each chapters as ch (ch.index)}
						<div class="chapter-card">
							<button
								type="button"
								class="chapter-thumb"
								onclick={() => playerRef?.seekTo(ch.start_s)}
								title={`Jump to ${ch.label} (${fmtTc(ch.start_s)} – ${fmtTc(ch.end_s)})`}
							>
								<img src={posterUrl(id, (ch.start_s + ch.end_s) * 0.5, 220)} alt="" loading="lazy" />
								<span class="sim-badge tabular">{fmtTc(ch.start_s)} · {ch.duration_s.toFixed(1)}s</span>
							</button>
							<div class="chapter-meta">
								<span class="chapter-title">{ch.label}</span>
								<button
									type="button"
									class="small"
									onclick={() => addRangeToSelects(ch.start_s, ch.end_s, `${displayName} · ${ch.label}`)}
								>
									+ Select
								</button>
							</div>
						</div>
					{/each}
				</div>
			{:else}
				<p class="muted small-text">Analyze clip quality to auto-slice scene chapters, or mark In/Out above.</p>
			{/if}
		</section>

		<!-- Timecode Markers & Review Notes -->
		<section class="panel meta-card" data-testid="markers-panel">
			<div class="card-head">
				<h2>Timecode Markers &amp; Notes</h2>
				<span class="pill-muted tabular">{markers.length}</span>
			</div>
			<form class="marker-form" onsubmit={(e) => { e.preventDefault(); addMarkerAtPlayhead(); }}>
				<select bind:value={markerColor} aria-label="Marker color">
					{#each MARKER_COLORS as c (c)}
						<option value={c}>{c}</option>
					{/each}
				</select>
				<input type="text" bind:value={markerLabel} placeholder="Marker title at playhead…" aria-label="Marker title" />
				<input type="text" bind:value={markerNote} placeholder="Note (optional)" aria-label="Marker note" />
				<button type="submit" class="primary small" disabled={!markerLabel.trim()}>Pin Marker</button>
			</form>
			{#if markerError}
				<p class="error small-text" role="alert">{markerError}</p>
			{/if}
			{#if markers.length > 0}
				<ul class="transcript-list">
					{#each markers as mk (mk.id)}
						<li>
							<button type="button" class="ts-jump tabular" onclick={() => playerRef?.seekTo(mk.start_s)}>
								{fmtTc(mk.start_s)}
							</button>
							<span class="marker-dot" data-color={mk.color}></span>
							<span class="ts-text">
								<strong>{mk.label}</strong>{#if mk.note} — {mk.note}{/if}
							</span>
							<button type="button" class="tag-x" aria-label={`Delete marker ${mk.label}`} onclick={() => removeClipMarker(mk.id)}>×</button>
						</li>
					{/each}
				</ul>
			{:else}
				<p class="muted small-text">No timecode markers yet. Markers export directly to OTIO &amp; FCP7 XML for Resolve/Premiere.</p>
			{/if}
		</section>

		<!-- Semantic Speech Transcript & Visual Similarity -->
		<section class="panel meta-card" data-testid="semantic-panel">
			<div class="card-head">
				<h2>Speech Transcript &amp; Visual Concepts</h2>
				<div class="semantic-actions">
					<button type="button" class="small" onclick={() => queueSemanticAnalyzer('speech.whisper')}>
						Transcribe (Whisper)
					</button>
					<button type="button" class="small" onclick={() => queueSemanticAnalyzer('visual.embed')}>
						Embed Visuals (CLIP)
					</button>
				</div>
			</div>
			{#if queueNotice}
				<p class="muted small-text">{queueNotice}</p>
			{/if}
			{#if transcript?.visual_tags?.length}
				<div class="tag-row">
					{#each transcript.visual_tags as vt (vt.label)}
						<a
							class="chip link-chip"
							href={`/?q=${encodeURIComponent(`visual:${vt.label}`)}`}
							title={`Zero-shot visual confidence ${Math.round(vt.score * 100)}%`}
						>
							{vt.label} ({Math.round(vt.score * 100)}%)
						</a>
					{/each}
				</div>
			{/if}
			{#if transcript?.segments?.length}
				<input
					type="search"
					class="transcript-filter"
					bind:value={transcriptQuery}
					placeholder="Filter transcript…"
					aria-label="Filter transcript"
				/>
				<ul class="transcript-list">
					{#each filteredTranscript as seg, idx (idx)}
						<li>
							<button
								type="button"
								class="ts-jump tabular"
								onclick={() => playerRef?.seekTo(seg.start_s)}
							>
								{Math.floor(seg.start_s / 60)}:{String(Math.floor(seg.start_s % 60)).padStart(2, '0')}
							</button>
							<span class="ts-text">{seg.text}</span>
						</li>
					{/each}
				</ul>
			{:else}
				<p class="muted small-text">
					No transcript indexed yet. Run <code>whisper_worker.py</code> or click <strong>Transcribe (Whisper)</strong> to queue it.
				</p>
			{/if}

			{#if similarClips.length > 0}
				<h3>Visually similar clips</h3>
				<div class="similar-strip">
					{#each similarClips as sim (sim.content_id)}
						<a
							class="similar-card"
							href={`/review/${sim.content_id}?t=${sim.time_s.toFixed(1)}`}
							title={`${Math.round(sim.score * 100)}% visual match at ${sim.time_s.toFixed(1)}s`}
						>
							<img src={posterUrl(sim.content_id, sim.time_s, 220)} alt="" loading="lazy" />
							<span class="sim-badge tabular">{Math.round(sim.score * 100)}%</span>
						</a>
					{/each}
				</div>
			{/if}
		</section>

		<!-- Modular Analysis Proposals & Field Candidates -->
		{#if clipProposals.length > 0 || clipFields}
			<section class="panel meta-card" data-testid="proposals-and-fields">
				<div class="card-head">
					<h2>Field Candidates &amp; Proposals</h2>
					{#if clipProposals.length > 0}
						<span class="pill-muted tabular">{clipProposals.filter((p) => p.status === 'pending').length} pending</span>
					{/if}
				</div>

				{#if clipFields}
					{@const timeCands = clipFields.capture_time.candidates ?? []}
					{@const timeConfs = clipFields.capture_time.conflicts ?? []}
					{@const locCands = clipFields.location.candidates ?? []}
					{@const locConfs = clipFields.location.conflicts ?? []}
					{@const projCands = clipFields.project.candidates ?? []}
					<dl class="kv">
						<dt>Capture time ({timeCands.length})</dt>
						<dd>
							{#each timeCands as c (c.id)}
								<div class="cand-row">
									<code class="tabular">{fmtDate(c.value)}</code>
									<span class="chip small">{c.source.tier}</span>
									{#if clipFields.capture_time.effective === c.id}
										<span class="chip small ok-chip">effective</span>
									{/if}
								</div>
							{/each}
							{#each timeConfs as conf, i (i)}
								<div class="conflict-note">Conflict: {conf.reason}</div>
							{/each}
						</dd>

						{#if locCands.length > 0}
							<dt>Location ({locCands.length})</dt>
							<dd>
								{#each locCands as c (c.id)}
									<div class="cand-row">
										<code class="tabular">{c.value.lat.toFixed(5)}, {c.value.lon.toFixed(5)}</code>
										<span class="chip small">{c.source.tier}</span>
										{#if clipFields.location.effective === c.id}
											<span class="chip small ok-chip">effective</span>
										{/if}
									</div>
								{/each}
								{#each locConfs as conf, i (i)}
									<div class="conflict-note">Conflict: {conf.reason}</div>
								{/each}
							</dd>
						{/if}

						{#if projCands.length > 0}
							<dt>Project</dt>
							<dd>
								{#each projCands as c (c.id)}
									<div class="cand-row">
										<span>{c.value}</span>
										<span class="chip small">{c.source.tier}</span>
										{#if clipFields.project.effective === c.id}
											<span class="chip small ok-chip">effective</span>
										{/if}
									</div>
								{/each}
							</dd>
						{/if}
					</dl>
				{/if}

				{#if clipProposals.length > 0}
					<div class="proposals-list" data-testid="proposals-list">
						<h3>Stage-2 Proposals</h3>
						{#each clipProposals as prop (prop.id)}
							<div class="proposal-row" data-testid="proposal-row">
								<div class="proposal-info">
									<strong>{prop.kind}</strong>
									<span class="muted small">{prop.reason}</span>
									<span class="chip small">{prop.status ?? 'pending'}</span>
								</div>
								{#if (prop.status ?? 'pending') === 'pending'}
									<div class="proposal-actions">
										<button
											type="button"
											class="small"
											disabled={proposalBusy === prop.id}
											onclick={() => decideProposal(prop.id, true)}
										>
											Accept
										</button>
										<button
											type="button"
											class="small"
											disabled={proposalBusy === prop.id}
											onclick={() => decideProposal(prop.id, false)}
										>
											Reject
										</button>
									</div>
								{/if}
							</div>
						{/each}
					</div>
				{/if}
			</section>
		{/if}

		<!-- 1. Media & Streams (GStreamer Discoverer) -->
		<section class="panel meta-card">
			<div class="card-head">
				<h2>Media &amp; Streams</h2>
				{#if meta.media_error}
					<button type="button" class="small" onclick={() => load(true)}>Retry inspect</button>
				{/if}
			</div>
			{#if meta.media}
				<dl class="kv">
					<dt>Container</dt>
					<dd><code>{meta.media.container ?? '—'}</code></dd>
					<dt>Duration</dt>
					<dd class="tabular">
						{fmtDuration(meta.media.duration_s)}
						{#if meta.media.duration_s !== null && meta.media.duration_s !== undefined}
							<span class="muted">({meta.media.duration_s.toFixed(3)} s)</span>
						{/if}
					</dd>
					<dt>Seekable</dt>
					<dd>{meta.media.seekable ? 'Yes' : 'No'}</dd>
				</dl>

				{#each meta.media.video as v, i (i)}
					<h3>Video stream #{i + 1}{v.is_image ? ' (image)' : ''}</h3>
					<dl class="kv">
						<dt>Codec</dt>
						<dd><code>{v.codec}</code></dd>
						<dt>Resolution</dt>
						<dd class="tabular">{v.width} × {v.height} <span class="muted">(PAR {v.par_num}:{v.par_den})</span></dd>
						<dt>Frame rate</dt>
						<dd class="tabular">
							{#if v.fps > 0}
								{v.fps.toFixed(3)} fps <span class="muted">({v.fps_num}/{v.fps_den})</span>
							{:else}
								variable / unspecified
							{/if}
						</dd>
						{#if v.bitrate || v.max_bitrate}
							<dt>Bitrate</dt>
							<dd class="tabular">
								{fmtBitrate(v.bitrate)}
								{#if v.max_bitrate}<span class="muted"> (max {fmtBitrate(v.max_bitrate)})</span>{/if}
							</dd>
						{/if}
						{#if v.depth}
							<dt>Bit depth</dt>
							<dd class="tabular">{v.depth}-bit</dd>
						{/if}
						<dt>Scan</dt>
						<dd>{v.interlaced ? 'Interlaced' : 'Progressive'}</dd>
						<dt>Caps</dt>
						<dd><code class="wrap">{v.caps}</code></dd>
						{#each Object.entries(v.tags) as [tk, tv] (tk)}
							<dt>{tk}</dt>
							<dd>{tv}</dd>
						{/each}
					</dl>
				{/each}

				{#each meta.media.audio as a, i (i)}
					<h3>Audio stream #{i + 1}</h3>
					<dl class="kv">
						<dt>Codec</dt>
						<dd><code>{a.codec}</code></dd>
						<dt>Channels / Rate</dt>
						<dd class="tabular">{a.channels} ch · {a.sample_rate.toLocaleString()} Hz</dd>
						{#if a.bitrate}
							<dt>Bitrate</dt>
							<dd class="tabular">{fmtBitrate(a.bitrate)}</dd>
						{/if}
						{#if a.depth}
							<dt>Depth</dt>
							<dd class="tabular">{a.depth}-bit</dd>
						{/if}
						{#if a.language}
							<dt>Language</dt>
							<dd>{a.language}</dd>
						{/if}
						<dt>Caps</dt>
						<dd><code class="wrap">{a.caps}</code></dd>
						{#each Object.entries(a.tags) as [tk, tv] (tk)}
							<dt>{tk}</dt>
							<dd>{tv}</dd>
						{/each}
					</dl>
				{/each}

				{#if meta.media.subtitles.length}
					<h3>Subtitles</h3>
					<ul>
						{#each meta.media.subtitles as sub, i (i)}
							<li><code>{sub.codec}</code> {sub.language ?? ''}</li>
						{/each}
					</ul>
				{/if}

				{#if containerTags.length}
					<h3>Container tags</h3>
					<dl class="kv">
						{#each containerTags as [k, v] (k)}
							{@const big = hasLargeArray(v, 16)}
							{@const open = Boolean(expandedMetaKeys[`ctag:${k}`])}
							<dt>{k}</dt>
							<dd class="wrap">
								{fmtMetaValue(v, open ? null : 16)}
								{#if big}
									<button type="button" class="copy-btn" onclick={() => toggleMetaKey(`ctag:${k}`)}>
										{open ? 'Clip' : 'Open'}
									</button>
								{/if}
							</dd>
						{/each}
					</dl>
				{/if}
			{:else if meta.media_error}
				<p class="muted">Deep media inspection unavailable: {meta.media_error}</p>
			{:else}
				<p class="muted">No container streams inspected.</p>
			{/if}
		</section>

		<!-- 2. Camera, Timing & Embedded Probe Metadata -->
		<section class="panel meta-card">
			<h2>Camera &amp; File Probe</h2>
			<dl class="kv">
				<dt>Inferred camera</dt>
				<dd>
					{#if meta.camera}
						<strong>{meta.camera.name}</strong>
						<span class="muted">
							· {cameraConfidenceText[meta.camera.confidence] ?? meta.camera.confidence}
							({meta.camera.evidence})
						</span>
					{:else}
						<span class="muted">Unknown</span>
					{/if}
				</dd>
				{#if meta.color_profile}
					<dt>Color profile</dt>
					<dd>
						<strong>{meta.color_profile.label}</strong>
						{#if meta.color_profile.primaries}<span class="muted"> · {meta.color_profile.primaries}</span>{/if}
						{#if meta.color_profile.baked_lut}
							<span class="muted"> · baked camera LUT{#if meta.color_profile.baked_lut_name} ({meta.color_profile.baked_lut_name}{#if meta.color_profile.baked_lut_opacity != null}, {meta.color_profile.baked_lut_opacity}%{/if}){/if}</span>
						{:else if meta.color_profile.is_log}
							<span class="muted"> · ungraded Log</span>
						{/if}
						<div class="muted small-note">{meta.color_profile.evidence}</div>
					</dd>
				{/if}
				{#if meta.resolved_lut}
					<dt>Default LUT</dt>
					<dd>
						<strong>{meta.resolved_lut.lut.name}</strong>
						<span class="muted"> ({meta.resolved_lut.matched_scope})</span>
					</dd>
				{/if}
				{#if meta.lens_estimate}
					{@const lens = meta.lens_estimate}
					<dt>Lens angle (35mm FF eq.)</dt>
					<dd data-testid="lens-estimate-detail">
						<strong>
							{lens.source === 'metadata-exact' ? '' : '~'}{lens.focal_mm_ff.toFixed(0)}mm
						</strong>
						<span class="muted">
							({lens.focal_min_mm_ff.toFixed(0)}–{lens.focal_max_mm_ff.toFixed(0)}mm · {lens.angle_class} · ~{lens.horizontal_fov_deg.toFixed(0)}° H-FoV · {Math.round(lens.confidence * 100)}% conf)
						</span>
						{#if lens.prior_range_mm_ff}
							<div class="muted small-note">
								Prior range: {lens.prior_range_mm_ff[0].toFixed(0)}–{lens.prior_range_mm_ff[1].toFixed(0)}mm FF eq.
								{#if lens.lens_label}· {lens.lens_label}{/if}
								(crop {lens.crop_factor.toFixed(2)}×)
							</div>
						{/if}
						<div class="muted small-note">{lens.evidence}</div>
					</dd>
				{/if}
				{#if meta.clip}
					<dt>Device (organizer)</dt>
					<dd>{meta.clip.device ?? '—'}</dd>
					<dt>Corrected time</dt>
					<dd>{fmtDate(meta.clip.time)} <span class="muted">({meta.clip.confidence})</span></dd>
					{#if meta.clip.raw_time}
						<dt>Raw time</dt>
						<dd>
							<code>{meta.clip.raw_time.civil}</code>
							<span class="muted">({meta.clip.raw_time.source})</span>
						</dd>
					{/if}
					<dt>Primary path</dt>
					<dd><code class="wrap">{meta.clip.primary}</code></dd>
				{/if}
			</dl>

			{#if meta.probe}
				<h3>Embedded metadata fields ({probeEntries.length})</h3>
				<p class="muted small-note">
					Tool: <code>{meta.probe.tool}</code>
					{#if meta.probe.readers.length}· Readers: {meta.probe.readers.join(', ')}{/if}
				</p>
				{#if probeEntries.length}
					<dl class="kv">
						{#each probeEntries as [k, v] (k)}
							{@const big = hasLargeArray(v, 16)}
							{@const open = Boolean(expandedMetaKeys[`probe:${k}`])}
							<dt>{k}</dt>
							<dd class="wrap">
								{fmtMetaValue(v, open ? null : 16)}
								{#if big}
									<button type="button" class="copy-btn" onclick={() => toggleMetaKey(`probe:${k}`)}>
										{open ? 'Clip' : 'Open'}
									</button>
								{/if}
							</dd>
						{/each}
					</dl>
				{:else}
					<p class="muted">No EXIF/QuickTime/BWF fields extracted by static probe.</p>
				{/if}
				{#if meta.probe.errors.length}
					<h3>Probe notes</h3>
					<ul class="muted note-list">
						{#each meta.probe.errors as [reader, msg] (reader + msg)}
							<li><code>{reader}</code>: {msg}</li>
						{/each}
					</ul>
				{/if}
			{:else}
				<p class="muted">No catalog probe recorded yet.</p>
			{/if}
		</section>

		<!-- 3. Custody, SD Card & Protection -->
		<section class="panel meta-card">
			<h2>Custody, Card &amp; Protection</h2>
			<dl class="kv">
				<dt>Content ID (BLAKE3)</dt>
				<dd>
					<code class="wrap">{meta.id}</code>
					<button type="button" class="copy-btn" onclick={() => copyText('cid', meta!.id)}>
						{copied === 'cid' ? 'Copied' : 'Copy'}
					</button>
				</dd>
				<dt>XXH64 (ASC MHL)</dt>
				<dd><code>{meta.xxh64 ?? '—'}</code></dd>
				<dt>NLE asset tag</dt>
				<dd>
					<code>{meta.asset_tag}</code>
					<button type="button" class="copy-btn" onclick={() => copyText('tag', meta!.asset_tag)}>
						{copied === 'tag' ? 'Copied' : 'Copy'}
					</button>
				</dd>
				<dt>Exact size</dt>
				<dd class="tabular">
					{#if meta.size !== null && meta.size !== undefined}
						{fmtBytes(meta.size)} <span class="muted">({meta.size.toLocaleString()} bytes)</span>
					{:else}—{/if}
				</dd>
				{#if meta.holder}
					<dt>Archive storage</dt>
					<dd><code class="wrap">originals/{meta.holder.dir}/files/{meta.holder.path}</code></dd>
				{/if}
				<dt>Protection</dt>
				<dd>
					<span class="level {meta.level}">{levelText[meta.level] ?? meta.level}</span>
					{#if meta.current_copies.length}
						<span class="muted"> · verified on {meta.current_copies.join(', ')}</span>
					{/if}
				</dd>
			</dl>

			{#if meta.card}
				<h3>Inferred SD card session</h3>
				<dl class="kv">
					<dt>Card</dt>
					<dd><strong>{meta.card.label}</strong> <span class="muted">({meta.card.ingests.length} read(s), {meta.card.total_unique_files} unique file(s))</span></dd>
					{#if meta.card.card_structure}
						<dt>Card layout</dt>
						<dd>{meta.card.card_structure}</dd>
					{/if}
					{#if meta.card.formatted_from}
						<dt>Format history</dt>
						<dd>Formatted from prior card <code>{meta.card.formatted_from.slice(0, 12)}…</code></dd>
					{/if}
					<dt>Read status</dt>
					<dd>
						{#each meta.card.ingests as step (step.ingest_id)}
							<div class="step-line">
								<code>{step.ingest_id.slice(0, 10)}</code> · {cardStatusText[step.status] ?? step.status}
								<span class="muted">({step.new_files} new, {step.old_files_still_on_card} old)</span>
							</div>
						{/each}
					</dd>
				</dl>
			{/if}

			{#if meta.verifications.length}
				<h3>Verifications</h3>
				<table>
					<thead><tr><th>Location</th><th>Verified</th><th>Method</th><th>Uncached</th></tr></thead>
					<tbody>
						{#each meta.verifications as v (v.location)}
							<tr>
								<td><strong>{v.location}</strong></td>
								<td>{fmtDate(v.at)}</td>
								<td>{v.method ?? '—'}</td>
								<td>{v.uncached === null || v.uncached === undefined ? '—' : v.uncached ? 'yes' : 'no'}</td>
							</tr>
						{/each}
					</tbody>
				</table>
			{/if}

			{#if meta.ingests.length}
				<h3>Ingest &amp; carrier provenance</h3>
				{#each meta.ingests as ing (ing.id)}
					<dl class="kv sub-block">
						<dt>Ingest</dt>
						<dd><code>{ing.id}</code> · {ing.source_kind} · {ing.state}</dd>
						<dt>Detected</dt>
						<dd>{fmtDate(ing.detected_at)}</dd>
						{#if ing.carrier?.label}<dt>Carrier label</dt><dd>{ing.carrier.label}</dd>{/if}
						{#if ing.carrier?.filesystem}<dt>Filesystem</dt><dd>{ing.carrier.filesystem}</dd>{/if}
						{#if ing.carrier?.volume_serial}<dt>Volume serial</dt><dd><code>{ing.carrier.volume_serial}</code></dd>{/if}
						{#if ing.carrier?.sd_cid}<dt>SD CID</dt><dd><code>{ing.carrier.sd_cid}</code></dd>{/if}
						{#if ing.reduced_guarantee}<dt>Guarantee note</dt><dd class="muted">{ing.reduced_guarantee}</dd>{/if}
					</dl>
				{/each}
			{/if}

			{#if meta.occurrences.length}
				<h3>Occurrences ({meta.occurrences.length})</h3>
				<table>
					<thead><tr><th>Path</th><th>Ingest</th><th>Modified</th></tr></thead>
					<tbody>
						{#each meta.occurrences as o (o.ingest + o.path)}
							<tr>
								<td><code class="wrap">{o.path}</code></td>
								<td><code>{o.ingest.slice(0, 10)}</code></td>
								<td class="muted">
									{#if o.mtime_ns}
										{fmtDate(new Date(Number(BigInt(o.mtime_ns) / 1_000_000n)).toISOString())}
									{:else}—{/if}
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			{/if}
		</section>

		<!-- 4. Derivatives, Health & Sidecars -->
		<section class="panel meta-card">
			<h2>Derivatives, Health &amp; Sidecars</h2>
			<dl class="kv">
				<dt>Decode health</dt>
				<dd>
					{#if meta.health}
						{#if meta.health.ok}
							<span class="ok-badge">OK</span>
						{:else}
							<span class="error">Failed</span>
						{/if}
						<span class="muted"> · {meta.health.tool}</span>
						{#if meta.health.error}<div class="error">{meta.health.error}</div>{/if}
					{:else}
						<span class="muted">Not scanned by worker yet</span>
					{/if}
				</dd>
			</dl>

			<h3>Derivatives ({meta.derivatives.length})</h3>
			{#if meta.derivatives.length}
				<table>
					<thead><tr><th>Recipe</th><th>Details</th><th>File</th></tr></thead>
					<tbody>
						{#each meta.derivatives as d (d.recipe)}
							<tr>
								<td><code>{d.recipe}</code> <span class="muted">v{d.version}</span></td>
								<td class="muted wrap">{fmtMetaValue(d.made, 16)}</td>
								<td><a class="open-btn" href={d.url} target="_blank" rel="noopener">Open</a></td>
							</tr>
						{/each}
					</tbody>
				</table>
			{:else}
				<p class="muted">No prebuilt proxies or derivatives yet — live transcoding is active above.</p>
			{/if}

			{#if meta.clip?.sidecars.length}
				<h3>Sidecars ({meta.clip.sidecars.length})</h3>
				<ul>
					{#each meta.clip.sidecars as [spath, scid] (spath)}
						<li>
							<code>{spath}</code>
							<a href={originalUrl(scid)}>download</a>
						</li>
					{/each}
				</ul>
			{/if}
		</section>
	</div>

	<details class="panel raw-json">
		<summary>
			<span>Raw metadata JSON</span>
			<span class="raw-actions">
				<button
					type="button"
					class="small"
					onclick={(e) => {
						e.preventDefault();
						showFullRawJson = !showFullRawJson;
					}}
				>
					{showFullRawJson ? 'Clip arrays (16)' : 'Open full arrays'}
				</button>
				<button
					type="button"
					class="small"
					onclick={(e) => {
						e.preventDefault();
						copyText('json', JSON.stringify(meta, null, 2));
					}}
				>
					{copied === 'json' ? 'Copied JSON' : 'Copy JSON'}
				</button>
			</span>
		</summary>
		<pre>{JSON.stringify(showFullRawJson ? meta : clipLargeArrays(meta, 16), null, 2)}</pre>
	</details>
{/if}

<style>
	.select-bar, .marker-form { display: flex; gap: 0.4rem; flex-wrap: wrap; align-items: center; margin-bottom: 0.6rem; }
	.select-bar input, .marker-form input { flex: 1 1 120px; min-width: 110px; font-size: 0.84rem; }
	.chapter-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(150px, 1fr)); gap: 0.55rem; }
	.chapter-card { border: 1px solid var(--border); border-radius: 7px; overflow: hidden; background: var(--elevated); }
	.chapter-thumb { position: relative; display: block; width: 100%; padding: 0; border: 0; border-radius: 0; aspect-ratio: 16 / 9; background: #10100f; }
	.chapter-thumb img { width: 100%; height: 100%; object-fit: cover; display: block; }
	.chapter-meta { display: flex; align-items: center; justify-content: space-between; gap: 0.3rem; padding: 0.3rem 0.45rem; font-size: 0.78rem; }
	.chapter-title { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; color: var(--muted); }
	.marker-dot { width: 9px; height: 9px; border-radius: 50%; flex-shrink: 0; background: #3b82f6; }
	.marker-dot[data-color='RED'] { background: #e5484d; }
	.marker-dot[data-color='ORANGE'] { background: #f76b15; }
	.marker-dot[data-color='YELLOW'] { background: #f5d90a; }
	.marker-dot[data-color='GREEN'] { background: #30a46c; }
	.marker-dot[data-color='CYAN'] { background: #00a2c7; }
	.marker-dot[data-color='PURPLE'] { background: #8e4ec6; }
	.marker-dot[data-color='MAGENTA'] { background: #d6409f; }
	.semantic-actions { display: flex; gap: 0.4rem; flex-wrap: wrap; }
	.tag-row { display: flex; gap: 0.35rem; flex-wrap: wrap; margin-bottom: 0.6rem; }
	.transcript-filter { width: 100%; margin-bottom: 0.5rem; font-size: 0.85rem; }
	.transcript-list { list-style: none; padding: 0; margin: 0; max-height: 220px; overflow-y: auto; display: flex; flex-direction: column; gap: 0.3rem; }
	.transcript-list li { display: flex; align-items: baseline; gap: 0.5rem; font-size: 0.86rem; }
	.ts-jump { padding: 0.08rem 0.4rem; font-size: 0.78rem; color: var(--accent); flex-shrink: 0; }
	.ts-text { color: var(--ink); line-height: 1.35; }
	.similar-strip { display: grid; grid-template-columns: repeat(auto-fill, minmax(112px, 1fr)); gap: 0.45rem; margin-top: 0.35rem; }
	.similar-card { position: relative; display: block; border-radius: 6px; overflow: hidden; border: 1px solid var(--border); aspect-ratio: 16 / 9; background: #10100f; }
	.similar-card img { width: 100%; height: 100%; object-fit: cover; display: block; }
	.sim-badge { position: absolute; right: 4px; bottom: 4px; padding: 1px 5px; border-radius: 4px; font-size: 0.7rem; font-weight: 600; background: rgba(0, 0, 0, 0.78); color: #fff; }
	.small-text { font-size: 0.82rem; }
	.crumbs { display: flex; gap: 0.4rem; align-items: center; margin-bottom: 0.6rem; font-size: 0.9rem; }
	.clip-head { margin-bottom: 1rem; }
	.title-row { display: flex; align-items: center; gap: 0.75rem; flex-wrap: wrap; }
	.title-row h1 { margin: 0; }
	.summary-strip { display: flex; flex-wrap: wrap; gap: 0.45rem; margin-top: 0.6rem; }
	.chip {
		display: inline-flex;
		align-items: center;
		gap: 0.3rem;
		padding: 0.15rem 0.55rem;
		border: 1px solid var(--line);
		border-radius: 999px;
		background: var(--panel);
		font-size: 0.82rem;
	}
	.link-chip { text-decoration: none; color: var(--accent); }
	.log-chip { border-color: color-mix(in srgb, #eab55a 55%, transparent); color: #f2c97d; }
	.rtl-chip { border-color: color-mix(in srgb, #9364e8 55%, transparent); color: #cbb2ff; }
	.tag-chip { background: color-mix(in srgb, var(--accent) 12%, transparent); border-color: color-mix(in srgb, var(--accent) 35%, transparent); }
	.tag-x { border: none; background: none; padding: 0 0.1rem; font-size: 0.9rem; color: var(--muted); }
	.inline-tag-form { display: inline-flex; gap: 0.3rem; align-items: center; }
	.inline-tag-form input { font-size: 0.82rem; padding: 0.15rem 0.5rem; width: 10.5rem; }
	.tabular { font-variant-numeric: tabular-nums; }

	.player-panel { margin-bottom: 1.25rem; }

	.meta-grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(22rem, 1fr)); gap: 1rem; margin-bottom: 1rem; }
	.meta-card h2 { margin-top: 0; }
	.meta-card h3 { font-size: 0.88rem; color: var(--muted); margin: 1rem 0 0.4rem; text-transform: uppercase; letter-spacing: 0.03em; }
	.card-head { display: flex; justify-content: space-between; align-items: center; gap: 0.5rem; }

	.kv { display: grid; grid-template-columns: minmax(7.5rem, 10rem) 1fr; gap: 0.3rem 0.75rem; margin: 0; font-size: 0.9rem; }
	.kv dt { color: var(--muted); }
	.kv dd { margin: 0; min-width: 0; }
	.sub-block { padding: 0.5rem 0; border-top: 1px solid var(--line); }
	.sub-block:first-of-type { border-top: none; padding-top: 0; }
	.wrap { overflow-wrap: anywhere; word-break: break-word; }
	.copy-btn { font-size: 0.75rem; padding: 0.08rem 0.45rem; margin-left: 0.35rem; }
	.open-btn {
		display: inline-block;
		font-size: 0.78rem;
		padding: 0.14rem 0.5rem;
		border: 1px solid var(--line);
		border-radius: 5px;
		text-decoration: none;
		white-space: nowrap;
	}
	.open-btn:hover { border-color: var(--accent); }
	.raw-actions { display: inline-flex; gap: 0.4rem; align-items: center; }
	.small { font-size: 0.8rem; padding: 0.15rem 0.5rem; }
	.small-note { font-size: 0.82rem; margin: 0 0 0.45rem; }
	.note-list { margin: 0.25rem 0 0; padding-left: 1.1rem; font-size: 0.85rem; }
	.step-line { font-size: 0.85rem; margin-bottom: 0.15rem; }
	.ok-badge { color: var(--l-safe); font-weight: 600; }
	.cand-row {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.35rem;
		font-size: 0.84rem;
		margin-bottom: 0.2rem;
	}
	.ok-chip {
		border-color: color-mix(in srgb, var(--l-safe) 45%, transparent);
		color: var(--l-safe);
	}
	.conflict-note {
		margin-top: 0.2rem;
		font-size: 0.82rem;
		color: var(--warn, #e5a93c);
	}
	.proposals-list {
		display: flex;
		flex-direction: column;
		gap: 0.45rem;
	}
	.proposal-row {
		display: flex;
		justify-content: space-between;
		align-items: center;
		gap: 0.75rem;
		padding: 0.45rem 0.6rem;
		border: 1px solid var(--line);
		border-radius: 6px;
		background: var(--bg);
	}
	.proposal-info {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.4rem;
		font-size: 0.84rem;
		min-width: 0;
	}
	.proposal-actions {
		display: flex;
		gap: 0.35rem;
		flex-shrink: 0;
	}

	.raw-json summary {
		display: flex;
		justify-content: space-between;
		align-items: center;
		cursor: pointer;
		font-weight: 600;
	}
	.raw-json pre {
		margin: 0.75rem 0 0;
		padding: 0.75rem;
		background: var(--bg);
		border-radius: 6px;
		overflow: auto;
		max-height: 28rem;
		font-size: 0.8rem;
		line-height: 1.4;
	}
</style>
