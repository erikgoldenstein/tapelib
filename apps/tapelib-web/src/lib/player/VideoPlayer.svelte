<script lang="ts">
	import { onMount } from 'svelte';
	import {
		lutUrl,
		type AnalysisExecutor,
		type ClipAnalysis,
		type ClipMarker,
		type LutEntry,
		type ResolvedLut,
		type SegmentObservation
	} from '#lib/api.ts';
	import { fetchCubeLut, LutVideoRenderer } from './lut.ts';
	import {
		LENS_PRESETS,
		buildSelectsOtio,
		cameraModeLabel,
		cloneFilter,
		deriveCameraMode,
		dominantInstabilityBand,
		dominantMoveDirection,
		extractMoments,
		lensPreset,
		matchesSegment,
		segArtifactTags,
		segArtifacts,
		segMotion,
		segShake,
		unobservableReasonLabel,
		type SelectFilter,
		type SelectLensId
	} from '#lib/analysis.ts';
	import { fmtDuration } from '#lib/format.ts';
	import { PlayerController } from './controller.svelte.ts';
	import { SPEED_PRESETS, type PlayerConfig } from './types.ts';

	let {
		config,
		analysis = null,
		analysisMode = 'both',
		analyzing = false,
		onAnalyzeNow,
		luts = [],
		defaultLut = null,
		initialTime = null,
		markers = []
	}: {
		config: PlayerConfig;
		analysis?: ClipAnalysis | null;
		analysisMode?: AnalysisExecutor;
		analyzing?: boolean;
		onAnalyzeNow?: (force?: boolean) => void;
		luts?: LutEntry[];
		defaultLut?: ResolvedLut | null;
		initialTime?: number | null;
		markers?: ClipMarker[];
	} = $props();

	const MARKER_HEX: Record<string, string> = {
		RED: '#e5484d',
		ORANGE: '#f76b15',
		YELLOW: '#f5d90a',
		GREEN: '#30a46c',
		CYAN: '#00a2c7',
		BLUE: '#3b82f6',
		PURPLE: '#8e4ec6',
		MAGENTA: '#d6409f'
	};

	let hoveredSeg = $state<SegmentObservation | null>(null);
	let activeLens = $state<SelectLensId>('cinematic-smooth');
	let filter = $state<SelectFilter>(cloneFilter(LENS_PRESETS[0].filter));
	let showFilterTuning = $state(false);

	function selectLens(id: SelectLensId) {
		activeLens = id;
		if (id === 'custom') {
			showFilterTuning = true;
		} else {
			filter = cloneFilter(lensPreset(id).filter);
		}
	}

	function markCustom() {
		activeLens = 'custom';
	}

	const matchedSegFlags = $derived(
		analysis ? analysis.segments.map((s) => matchesSegment(s, filter)) : []
	);
	const hasArtifacts = $derived(
		Boolean(analysis && analysis.segments.some((s) => s.artifacts != null))
	);
	const hasDynamics = $derived(
		Boolean(analysis && analysis.segments.some((s) => s.dynamics != null))
	);
	const hasZoom = $derived(
		Boolean(analysis && analysis.segments.some((s) => s.zoom_level != null))
	);
	const displayZoomLevels = $derived.by(() => {
		const segs = analysis?.segments ?? [];
		const out: number[] = [];
		let held = 1.0;
		let prevSpan: number | undefined;
		for (const seg of segs) {
			if (seg.scene_cut || (prevSpan !== undefined && seg.coverage_span !== prevSpan)) {
				held = 1.0;
			}
			prevSpan = seg.coverage_span;
			if (seg.zoom_level != null) {
				held = seg.zoom_level;
			}
			out.push(held);
		}
		return out;
	});
	const zoomScaleMax = $derived(Math.max(2.0, analysis?.zoom_max ?? 2.0));
	const matchedMoments = $derived(analysis ? extractMoments(analysis, filter) : []);
	const activeLensLabel = $derived(
		activeLens === 'custom' ? 'Custom' : lensPreset(activeLens).label
	);

	function segPosStyle(seg: SegmentObservation, idx: number): string {
		const dur = Math.max(analysis?.duration_s ?? 0, 0.01);
		const segs = analysis?.segments ?? [];
		const prevEnd = idx > 0 ? segs[idx - 1].end_s : 0;
		const nextStart = idx + 1 < segs.length ? segs[idx + 1].start_s : dur;
		const rawDur = Math.max(0.01, seg.end_s - seg.start_s);
		// Sparse long-clip bursts leave large unanalyzed gaps between narrow 0.8s islands;
		// visually expand each burst to its representative bin so long clips have uniform,
		// legible bar widths just like short continuous clips.
		const isSparse =
			nextStart - seg.end_s > rawDur * 0.75 || seg.start_s - prevEnd > rawDur * 0.75;
		const visStart = isSparse ? (idx === 0 ? 0 : (prevEnd + seg.start_s) * 0.5) : seg.start_s;
		const visEnd = isSparse
			? idx + 1 === segs.length
				? dur
				: (seg.end_s + nextStart) * 0.5
			: seg.end_s;
		const left = Math.max(0, Math.min(100, (visStart / dur) * 100));
		const width = Math.max(0.6, Math.min(100 - left, ((visEnd - visStart) / dur) * 100));
		return `left:${left.toFixed(3)}%;width:${width.toFixed(3)}%`;
	}

	function exportSelectsOtio() {
		if (!analysis || matchedMoments.length === 0) return;
		const json = buildSelectsOtio(
			config.fileName,
			config.contentId,
			config.fps,
			analysis.duration_s,
			matchedMoments,
			activeLensLabel
		);
		const blob = new Blob([json], { type: 'application/json' });
		const url = URL.createObjectURL(blob);
		const a = document.createElement('a');
		const stem = config.fileName.replace(/\.[^.]+$/, '');
		a.href = url;
		a.download = `${stem}-${activeLens}-selects.otio`;
		a.click();
		setTimeout(() => URL.revokeObjectURL(url), 1000);
	}
	// Initialize controller once; subsequent prop changes flow through `updateConfig`.
	// svelte-ignore state_referenced_locally
	const ctrl = new PlayerController(config);

	$effect(() => {
		ctrl.updateConfig(config);
	});

	$effect(() => {
		ctrl.bindVideo(ctrl.video);
	});

	onMount(() => ctrl.startLifecycle());

	let scrubTrack = $state<HTMLElement>();
	let dragging = $state(false);
	let hoverRatio = $state<number | null>(null);
	let dragTime = $state(0);
	let menuOpen = $state<'speed' | 'quality' | 'lut' | null>(null);

	// Real-time WebGL2 3D .cube LUT overlay (auto-selected from camera/profile/project default)
	let lutCanvas = $state<HTMLCanvasElement>();
	let lutOverrideId = $state<string | null | undefined>(undefined);
	let lutBypass = $state(false);
	let lutError = $state('');
	let lutRenderer: LutVideoRenderer | null = null;
	let lastLutContentId = '';

	$effect(() => {
		if (config.contentId !== lastLutContentId) {
			lastLutContentId = config.contentId;
			lutOverrideId = undefined;
			lutBypass = false;
			lutError = '';
		}
	});

	const activeLutId = $derived<string | null>(
		lutBypass ? null : lutOverrideId !== undefined ? lutOverrideId : (defaultLut?.lut.id ?? null)
	);
	const activeLutEntry = $derived<LutEntry | null>(
		activeLutId
			? (luts.find((l) => l.id === activeLutId) ??
				(defaultLut?.lut.id === activeLutId ? defaultLut.lut : null))
			: null
	);

	$effect(() => {
		const vid = ctrl.video;
		const canvas = lutCanvas;
		const id = activeLutId;
		if (!vid || !canvas || !id) {
			lutRenderer?.destroy();
			lutRenderer = null;
			return;
		}
		const renderer = new LutVideoRenderer(canvas, vid);
		lutRenderer = renderer;
		let cancelled = false;
		lutError = '';
		void fetchCubeLut(lutUrl(id))
			.then((parsed) => {
				if (!cancelled) renderer.setLut(parsed);
			})
			.catch((e) => {
				if (!cancelled) lutError = (e as Error).message;
			});
		return () => {
			cancelled = true;
			renderer.destroy();
			if (lutRenderer === renderer) lutRenderer = null;
		};
	});

	const effectiveTime = $derived(dragging ? dragTime : ctrl.currentTime);
	let appliedInitialKey = '';
	$effect(() => {
		if (initialTime != null && Number.isFinite(initialTime) && initialTime > 0) {
			const key = `${config.contentId}:${initialTime.toFixed(2)}`;
			if (key !== appliedInitialKey) {
				appliedInitialKey = key;
				ctrl.seekTo(initialTime);
			}
		}
	});

	export function seekTo(timeSec: number) {
		if (Number.isFinite(timeSec)) ctrl.seekTo(Math.max(0, timeSec));
	}

	export function currentTime(): number {
		return ctrl.currentTime;
	}
	const playedPct = $derived(
		ctrl.duration > 0 ? Math.max(0, Math.min(100, (effectiveTime / ctrl.duration) * 100)) : 0
	);
	const hoverTime = $derived(
		hoverRatio !== null && ctrl.duration > 0 ? hoverRatio * ctrl.duration : null
	);

	function ratioFromEvent(e: PointerEvent): number {
		if (!scrubTrack) return 0;
		const r = scrubTrack.getBoundingClientRect();
		if (r.width <= 0) return 0;
		return Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
	}

	function onTrackDown(e: PointerEvent) {
		if (ctrl.duration <= 0) return;
		(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
		dragging = true;
		dragTime = ratioFromEvent(e) * ctrl.duration;
	}

	function onTrackMove(e: PointerEvent) {
		const ratio = ratioFromEvent(e);
		hoverRatio = ratio;
		if (dragging && ctrl.duration > 0) {
			dragTime = ratio * ctrl.duration;
		}
	}

	function onTrackUp(e: PointerEvent) {
		if (!dragging) return;
		dragging = false;
		if (ctrl.duration > 0) {
			ctrl.seekTo(ratioFromEvent(e) * ctrl.duration);
		}
	}

	const canPip = $derived(
		typeof document !== 'undefined' && 'pictureInPictureEnabled' in document
	);
</script>

<svelte:window
	onkeydown={(e) => ctrl.handleKeyDown(e)}
	onclick={() => {
		if (menuOpen) menuOpen = null;
	}}
/>

<div class="player-shell" bind:this={ctrl.container} data-testid="video-player">
	<!-- Video viewport -->
	<div
		class="viewport"
		role="region"
		aria-label="Video viewport"
		ondblclick={() => ctrl.toggleFullscreen()}
	>
		{#if ctrl.hasSource}
			<!-- svelte-ignore a11y_media_has_caption -->
			<video
				bind:this={ctrl.video}
				poster={config.posterUrl}
				preload="metadata"
				playsinline
				onclick={() => ctrl.togglePlay()}
				onloadstart={() => ctrl.onLoadStart()}
				onloadedmetadata={() => ctrl.onLoadedMetadata()}
				oncanplay={() => ctrl.onCanPlay()}
				onplay={() => ctrl.onPlay()}
				onplaying={() => ctrl.onPlaying()}
				onpause={() => ctrl.onPause()}
				onwaiting={() => ctrl.onWaiting()}
				ontimeupdate={() => ctrl.onTimeUpdate()}
				onprogress={() => ctrl.onProgress()}
				onended={() => ctrl.onEnded()}
				onerror={() => ctrl.onError()}
			></video>
			{#if activeLutId}
				<canvas
					class="lut-canvas"
					bind:this={lutCanvas}
					data-testid="lut-canvas"
					aria-hidden="true"
				></canvas>
			{/if}
		{/if}

		{#if ctrl.buffering}
			<div class="center-overlay" aria-live="polite" data-testid="player-buffering">
				<span class="spinner" aria-hidden="true"></span>
				<span class="overlay-label">Buffering…</span>
			</div>
		{:else if !ctrl.playing && ctrl.hasSource}
			<button
				type="button"
				class="big-play"
				aria-label="Play video"
				onclick={() => ctrl.togglePlay()}
			>
				▶
			</button>
		{/if}

		<!-- Always-visible speed indicator pill when playback speed != 1x -->
		{#if ctrl.playbackRate !== 1}
			<div class="speed-badge" data-testid="speed-indicator">{ctrl.playbackRate}×</div>
		{/if}

		{#if ctrl.osd}
			<div class="osd-toast" aria-live="polite">{ctrl.osd}</div>
		{/if}
	</div>

	<!-- Timeline bar with buffered ranges and hover timestamp -->
	<div class="scrubber-wrap">
		<div
			class="track"
			bind:this={scrubTrack}
			role="slider"
			tabindex="0"
			aria-label="Seek timeline"
			aria-valuemin="0"
			aria-valuemax={Math.round(ctrl.duration)}
			aria-valuenow={Math.round(effectiveTime)}
			data-testid="player-timeline"
			onpointerdown={onTrackDown}
			onpointermove={onTrackMove}
			onpointerup={onTrackUp}
			onpointerleave={() => (hoverRatio = null)}
			onkeydown={(e) => {
				if (e.key === 'ArrowRight') ctrl.skip(5);
				else if (e.key === 'ArrowLeft') ctrl.skip(-5);
			}}
		>
			<div class="track-bg"></div>
			{#each ctrl.buffered as r, i (i)}
				{#if ctrl.duration > 0}
					{@const left = Math.max(0, Math.min(100, (r.start / ctrl.duration) * 100))}
					{@const width = Math.max(0, Math.min(100 - left, ((r.end - r.start) / ctrl.duration) * 100))}
					<div class="track-buffered" style={`left:${left}%;width:${width}%`}></div>
				{/if}
			{/each}
			<div class="track-played" style={`width:${playedPct}%`}></div>
			{#if ctrl.duration > 0 && markers.length > 0}
				{#each markers as mk (mk.id)}
					{@const left = Math.max(0, Math.min(100, (mk.start_s / ctrl.duration) * 100))}
					<button
						type="button"
						class="track-marker"
						style={`left:${left}%;background:${MARKER_HEX[(mk.color ?? 'BLUE').toUpperCase()] ?? '#3b82f6'}`}
						title={`${fmtDuration(mk.start_s)} · ${mk.label}${mk.note ? ` — ${mk.note}` : ''}`}
						aria-label={`Jump to marker ${mk.label} at ${fmtDuration(mk.start_s)}`}
						onpointerdown={(e) => e.stopPropagation()}
						onclick={(e) => {
							e.stopPropagation();
							ctrl.seekTo(mk.start_s);
						}}
					></button>
				{/each}
			{/if}
			<div class="track-thumb" style={`left:${playedPct}%`}></div>

			{#if hoverTime !== null && hoverRatio !== null}
				<div class="hover-tip tabular" style={`left:${hoverRatio * 100}%`}>
					{fmtDuration(hoverTime)}
				</div>
			{/if}
		</div>

		{#if analysis && analysis.segments.length > 0}
			<div class="qa-panel" data-testid="analysis-timeline" aria-label="Granular clip metrics and selects">
				<!-- Intent lens bar (Cutdown-inspired dynamic re-scoring with zero re-analysis) -->
				<div class="lens-bar">
					<div class="lens-pills" role="group" aria-label="Creative intent lens">
						{#each LENS_PRESETS as preset (preset.id)}
							<button
								type="button"
								class="lens-btn"
								class:active={activeLens === preset.id}
								title={preset.hint}
								onclick={() => selectLens(preset.id)}
							>
								{preset.shortLabel}
							</button>
						{/each}
						<button
							type="button"
							class="lens-btn"
							class:active={activeLens === 'custom' || showFilterTuning}
							title="Adjust individual Focus, Exposure, Motion, Shake thresholds & invert toggles"
							onclick={() => (showFilterTuning = !showFilterTuning)}
						>
							{showFilterTuning ? 'Tune ▴' : 'Tune ▾'}
						</button>
					</div>

					<div class="lens-actions">
						<span class="match-count tabular">
							{matchedMoments.length} moment{matchedMoments.length === 1 ? '' : 's'}
							{#if matchedMoments.length > 0}
								· {matchedMoments.reduce((a, m) => a + (m.endS - m.startS), 0).toFixed(1)}s
							{/if}
						</span>
						{#if matchedMoments.length > 0}
							<button
								type="button"
								class="text-btn"
								title="Download matched moments as an OpenTimelineIO (.otio) rough cut with handles & markers"
								onclick={exportSelectsOtio}
							>
								Export .otio
							</button>
						{/if}
						{#if onAnalyzeNow && (analysisMode === 'host' || analysisMode === 'both')}
							<button
								type="button"
								class="text-btn"
								disabled={analyzing}
								title={analysis.version < 6 ? 'Upgrade to v6 physical camera/scene dynamics & micro-pair analysis' : 'Re-run granular clip analysis'}
								onclick={() => onAnalyzeNow?.(true)}
							>
								{analyzing ? 'Analyzing…' : analysis.version < 6 ? 'Upgrade to v6' : 'Re-analyze'}
							</button>
						{/if}
					</div>
				</div>

				<!-- Collapsible granular sliders + Invert toggles -->
				{#if showFilterTuning}
					<div class="tune-grid" data-testid="analysis-tune-grid">
						<div class="tune-row">
							<span class="tune-lbl lane-focus-txt">Focus</span>
							<label>min <input type="range" min="0" max="1" step="0.05" bind:value={filter.focus.min} oninput={markCustom} /> <span class="tabular">{Math.round(filter.focus.min * 100)}%</span></label>
							<label>max <input type="range" min="0" max="1" step="0.05" bind:value={filter.focus.max} oninput={markCustom} /> <span class="tabular">{Math.round(filter.focus.max * 100)}%</span></label>
							<label class="inv-chk"><input type="checkbox" bind:checked={filter.focus.invert} onchange={markCustom} /> Invert</label>
						</div>
						<div class="tune-row">
							<span class="tune-lbl lane-exp-txt">Exposure</span>
							<label>min <input type="range" min="0" max="1" step="0.05" bind:value={filter.exposure.min} oninput={markCustom} /> <span class="tabular">{Math.round(filter.exposure.min * 100)}%</span></label>
							<label>max <input type="range" min="0" max="1" step="0.05" bind:value={filter.exposure.max} oninput={markCustom} /> <span class="tabular">{Math.round(filter.exposure.max * 100)}%</span></label>
							<label class="inv-chk"><input type="checkbox" bind:checked={filter.exposure.invert} onchange={markCustom} /> Invert</label>
						</div>
						<div class="tune-row">
							<span class="tune-lbl lane-motion-txt">Motion</span>
							<label>min <input type="range" min="0" max="1" step="0.05" bind:value={filter.motion.min} oninput={markCustom} /> <span class="tabular">{Math.round(filter.motion.min * 100)}%</span></label>
							<label>max <input type="range" min="0" max="1" step="0.05" bind:value={filter.motion.max} oninput={markCustom} /> <span class="tabular">{Math.round(filter.motion.max * 100)}%</span></label>
							<label class="inv-chk"><input type="checkbox" bind:checked={filter.motion.invert} onchange={markCustom} /> Invert</label>
						</div>
						<div class="tune-row">
							<span class="tune-lbl lane-shake-txt">Shake</span>
							<label>min <input type="range" min="0" max="1" step="0.05" bind:value={filter.shake.min} oninput={markCustom} /> <span class="tabular">{Math.round(filter.shake.min * 100)}%</span></label>
							<label>max <input type="range" min="0" max="1" step="0.05" bind:value={filter.shake.max} oninput={markCustom} /> <span class="tabular">{Math.round(filter.shake.max * 100)}%</span></label>
							<label class="inv-chk"><input type="checkbox" bind:checked={filter.shake.invert} onchange={markCustom} /> Invert</label>
						</div>
						<div class="tune-row">
							<span class="tune-lbl lane-exp-txt">Overexp.</span>
							<label>min <input type="range" min="0" max="1" step="0.05" bind:value={filter.highlights.min} oninput={markCustom} /> <span class="tabular">{Math.round(filter.highlights.min * 100)}%</span></label>
							<label>max <input type="range" min="0" max="1" step="0.05" bind:value={filter.highlights.max} oninput={markCustom} /> <span class="tabular">{Math.round(filter.highlights.max * 100)}%</span></label>
							<label class="inv-chk"><input type="checkbox" bind:checked={filter.highlights.invert} onchange={markCustom} /> Invert</label>
						</div>
						<div class="tune-row">
							<span class="tune-lbl muted">Shadows</span>
							<label>min <input type="range" min="0" max="1" step="0.05" bind:value={filter.shadows.min} oninput={markCustom} /> <span class="tabular">{Math.round(filter.shadows.min * 100)}%</span></label>
							<label>max <input type="range" min="0" max="1" step="0.05" bind:value={filter.shadows.max} oninput={markCustom} /> <span class="tabular">{Math.round(filter.shadows.max * 100)}%</span></label>
							<label class="inv-chk"><input type="checkbox" bind:checked={filter.shadows.invert} onchange={markCustom} /> Invert</label>
						</div>
						<div class="tune-row">
							<span class="tune-lbl lane-art-txt">Artifacts</span>
							<label>min <input type="range" min="0" max="1" step="0.05" bind:value={filter.artifacts.min} oninput={markCustom} /> <span class="tabular">{Math.round(filter.artifacts.min * 100)}%</span></label>
							<label>max <input type="range" min="0" max="1" step="0.05" bind:value={filter.artifacts.max} oninput={markCustom} /> <span class="tabular">{Math.round(filter.artifacts.max * 100)}%</span></label>
							<label class="inv-chk"><input type="checkbox" bind:checked={filter.artifacts.invert} onchange={markCustom} /> Invert</label>
						</div>
						<div class="tune-extras">
							<label>Min length <input type="range" min="0.2" max="5" step="0.2" bind:value={filter.minDurationS} oninput={markCustom} /> <span class="tabular">{filter.minDurationS.toFixed(1)}s</span></label>
							<label>Handles <input type="range" min="0" max="3" step="0.5" bind:value={filter.handleS} oninput={markCustom} /> <span class="tabular">±{filter.handleS.toFixed(1)}s</span></label>
							<label class="inv-chk"><input type="checkbox" bind:checked={filter.impactsOnly} onchange={markCustom} /> Impacts only</label>
						</div>
					</div>
				{/if}

				<!-- 5 synchronized granular metric lanes with playhead -->
				<div class="lanes-wrap">
					<div class="lanes-playhead" style={`left:calc(4.4rem + (100% - 4.4rem) * ${playedPct / 100})`}></div>

					<!-- 1. Matched Selects Track -->
					<div class="lane-row">
						<span class="lane-label">Selects</span>
						<div class="lane-track lane-selects">
							{#each analysis.segments as seg, i (i)}
								{@const hit = matchedSegFlags[i]}
								<button
									type="button"
									class="lane-cell"
									class:hit
									class:impact-mark={Boolean(seg.impact)}
									class:cut-mark={seg.scene_cut}
									style={segPosStyle(seg, i)}
									onpointerenter={() => (hoveredSeg = seg)}
									onpointerleave={() => (hoveredSeg = null)}
									onclick={() => ctrl.seekTo(seg.start_s)}
									aria-label={`Seek to ${fmtDuration(seg.start_s)}`}
								></button>
							{/each}
						</div>
					</div>

					<!-- 2. Focus lane -->
					<div class="lane-row">
						<span class="lane-label lane-focus-txt">Focus</span>
						<div class="lane-track">
							{#each analysis.segments as seg, i (i)}
								{@const lowConf = (seg.valid_fraction ?? 1) < 0.2 || (seg.confidence?.sharpness ?? 1) < 0.2}
								<button
									type="button"
									class="bar-cell"
									class:low-conf={lowConf}
									style={segPosStyle(seg, i)}
									title={lowConf ? 'Low confidence — insufficient clear structure or heavy RF noise to reliably measure focus' : undefined}
									onpointerenter={() => (hoveredSeg = seg)}
									onpointerleave={() => (hoveredSeg = null)}
									onclick={() => ctrl.seekTo(seg.start_s)}
									aria-label={`Focus ${Math.round(seg.sharpness * 100)}% at ${fmtDuration(seg.start_s)}`}
								>
									<span class="bar-fill lane-focus-bg" style={`height:${Math.max(8, Math.round(seg.sharpness * 100))}%`}></span>
								</button>
							{/each}
						</div>
					</div>

					<!-- 3. Exposure lane (red cap on clipping) -->
					<div class="lane-row">
						<span class="lane-label lane-exp-txt">Exposure</span>
						<div class="lane-track">
							{#each analysis.segments as seg, i (i)}
								{@const clipped = (seg.highlight_clip ?? 0) > 0.22 || (seg.shadow_clip ?? 0) > 0.35}
								{@const lowConf = (seg.valid_fraction ?? 1) < 0.2 || (seg.confidence?.exposure ?? 1) < 0.2}
								<button
									type="button"
									class="bar-cell"
									class:low-conf={lowConf}
									style={segPosStyle(seg, i)}
									title={lowConf ? 'Low confidence — frame obscured or signal loss prevents reliable exposure measurement' : undefined}
									onpointerenter={() => (hoveredSeg = seg)}
									onpointerleave={() => (hoveredSeg = null)}
									onclick={() => ctrl.seekTo(seg.start_s)}
									aria-label={`Exposure ${Math.round(seg.exposure * 100)}% at ${fmtDuration(seg.start_s)}`}
								>
									<span
										class="bar-fill"
										class:lane-exp-bg={!clipped}
										class:lane-clip-bg={clipped}
										style={`height:${Math.max(8, Math.round(seg.exposure * 100))}%`}
									></span>
								</button>
							{/each}
						</div>
					</div>

					<!-- 4. Motion speed lane -->
					<div class="lane-row">
						<span class="lane-label lane-motion-txt">Motion</span>
						<div class="lane-track">
							{#each analysis.segments as seg, i (i)}
								{@const m = segMotion(seg)}
								{@const dyn = seg.dynamics}
								{@const lowConf = (seg.valid_fraction ?? 1) < 0.2 || (seg.confidence?.motion ?? 1) < 0.2 || dyn?.cam_unobservable != null}
								{@const dir = dyn ? dominantMoveDirection(dyn) : null}
								{@const tip = lowConf
									? `Camera uncertain (striped) — ${dyn?.cam_unobservable ? unobservableReasonLabel(dyn.cam_unobservable) : 'rigid camera motion unobservable'}`
									: dyn
										? `${cameraModeLabel(deriveCameraMode(dyn, seg.impact), dir)}${dyn.move_speed >= 0.04 ? ` · ${dyn.move_speed.toFixed(2)} fw/s` : ''}`
										: undefined}
								<button
									type="button"
									class="bar-cell"
									class:low-conf={lowConf}
									style={segPosStyle(seg, i)}
									title={tip}
									onpointerenter={() => (hoveredSeg = seg)}
									onpointerleave={() => (hoveredSeg = null)}
									onclick={() => ctrl.seekTo(seg.start_s)}
									aria-label={`Motion ${Math.round(m * 100)}% at ${fmtDuration(seg.start_s)}`}
								>
									<span class="bar-fill lane-motion-bg" style={`height:${Math.max(6, Math.round(m * 100))}%`}></span>
								</button>
							{/each}
						</div>
					</div>

					<!-- 5. Shake / Impact seismograph lane -->
					<div class="lane-row">
						<span class="lane-label lane-shake-txt">Shake</span>
						<div class="lane-track">
							{#each analysis.segments as seg, i (i)}
								{@const s = segShake(seg)}
								{@const dyn = seg.dynamics}
								{@const lowConf = !seg.impact && ((seg.valid_fraction ?? 1) < 0.2 || (seg.confidence?.shake ?? 1) < 0.2 || dyn?.cam_unobservable != null)}
								{@const band = dyn ? dominantInstabilityBand(dyn) : null}
								{@const tip = lowConf
									? `Instability uncertain (striped) — ${dyn?.cam_unobservable ? unobservableReasonLabel(dyn.cam_unobservable) : 'rigid camera tracking unavailable'}`
									: dyn && dyn.instability >= 0.25
										? `Instability ${dyn.instability.toFixed(1)}% · crop ~${Math.round(dyn.stab_crop * 100)}%${band ? ` (${band})` : ''}`
										: undefined}
								<button
									type="button"
									class="bar-cell"
									class:low-conf={lowConf}
									style={segPosStyle(seg, i)}
									title={tip}
									onpointerenter={() => (hoveredSeg = seg)}
									onpointerleave={() => (hoveredSeg = null)}
									onclick={() => ctrl.seekTo(seg.start_s)}
									aria-label={`Shake ${Math.round(s * 100)}% at ${fmtDuration(seg.start_s)}`}
								>
									<span
										class="bar-fill lane-shake-bg"
										class:impact-spike={Boolean(seg.impact)}
										style={`height:${Math.max(5, Math.round(s * 100))}%`}
									></span>
								</button>
							{/each}
						</div>
					</div>

					<!-- 5b. Orthogonal Scene Activity lane (world motion independent of camera!) -->
					{#if hasDynamics}
						<div class="lane-row" data-testid="scene-lane">
							<span class="lane-label lane-scene-txt">Scene</span>
							<div class="lane-track">
								{#each analysis.segments as seg, i (i)}
									{@const act = seg.dynamics?.activity ?? 0}
									{@const kind = seg.dynamics?.activity_kind ?? 'static'}
									<button
										type="button"
										class="bar-cell"
										style={segPosStyle(seg, i)}
										title={`Scene activity ${Math.round(act * 100)}% (${kind})`}
										onpointerenter={() => (hoveredSeg = seg)}
										onpointerleave={() => (hoveredSeg = null)}
										onclick={() => ctrl.seekTo(seg.start_s)}
										aria-label={`Scene activity ${Math.round(act * 100)}% (${kind}) at ${fmtDuration(seg.start_s)}`}
									>
										<span
											class="bar-fill"
											class:lane-scene-ambient={kind === 'ambient' || kind === 'static'}
											class:lane-scene-subject={kind === 'subject'}
											class:lane-scene-mixed={kind === 'mixed'}
											style={`height:${Math.max(5, Math.round(act * 100))}%`}
										></span>
									</button>
								{/each}
							</div>
						</div>
					{/if}

					<!-- 6. Orthogonal Artifacts lane (analog RF snow/tear/combing vs digital blockiness/banding) -->
					{#if hasArtifacts}
						<div class="lane-row" data-testid="artifacts-lane">
							<span class="lane-label lane-art-txt">Artifacts</span>
							<div class="lane-track">
								{#each analysis.segments as seg, i (i)}
									{@const a = segArtifacts(seg) ?? 0}
									{@const isDigital = (seg.digital_artifacts ?? 0) > (seg.analog_artifacts ?? 0)}
									<button
										type="button"
										class="bar-cell"
										style={segPosStyle(seg, i)}
										onpointerenter={() => (hoveredSeg = seg)}
										onpointerleave={() => (hoveredSeg = null)}
										onclick={() => ctrl.seekTo(seg.start_s)}
										aria-label={`Artifacts ${Math.round(a * 100)}% at ${fmtDuration(seg.start_s)}`}
									>
										<span
											class="bar-fill"
											class:lane-art-bg={!isDigital}
											class:lane-dig-bg={isDigital}
											style={`height:${Math.max(5, Math.round(a * 100))}%`}
										></span>
									</button>
								{/each}
							</div>
						</div>
					{/if}

					<!-- 7. Time-varying Zoom Level lane (relative magnification over time) -->
					{#if hasZoom}
						<div class="lane-row" data-testid="zoom-lane">
							<span class="lane-label lane-zoom-txt">Zoom</span>
							<div class="lane-track">
								{#each analysis.segments as seg, i (i)}
									{@const zl = displayZoomLevels[i] ?? 1.0}
									{@const lowConf = seg.zoom_level == null || (seg.zoom_confidence ?? 1) < 0.25}
									{@const normZ = Math.min(1, Math.max(0, Math.log2(Math.max(1, zl)) / Math.log2(zoomScaleMax)))}
									<button
										type="button"
										class="bar-cell"
										class:low-conf={lowConf}
										style={segPosStyle(seg, i)}
										title={lowConf ? 'Low confidence (striped) — insufficient wide-baseline anchors to measure zoom change' : undefined}
										onpointerenter={() => (hoveredSeg = seg)}
										onpointerleave={() => (hoveredSeg = null)}
										onclick={() => ctrl.seekTo(seg.start_s)}
										aria-label={`Zoom ${zl.toFixed(2)}× at ${fmtDuration(seg.start_s)}`}
									>
										<span
											class="bar-fill lane-zoom-bg"
											style={`height:${Math.max(14, Math.round(14 + normZ * 86))}%`}
										></span>
									</button>
								{/each}
							</div>
						</div>
					{/if}
				</div>

				<!-- Transparent hover readout + matched moment jump chips -->
				<div class="qa-readout">
					{#if hoveredSeg}
						{@const artTags = segArtifactTags(hoveredSeg)}
						{@const unmeasurable = (hoveredSeg.valid_fraction ?? 1) < 0.2}
						<span class="tabular">
							<strong>{fmtDuration(hoveredSeg.start_s)}–{fmtDuration(hoveredSeg.end_s)}</strong>
							{#if unmeasurable}
								· <span class="art-pill">SIGNAL LOSS / UNMEASURABLE</span>
							{:else}
								· <span class="lane-focus-txt">Focus {Math.round(hoveredSeg.sharpness * 100)}%</span>{#if (hoveredSeg.confidence?.sharpness ?? 1) < 0.2}<span class="muted"> (low conf)</span>{/if}
								· <span class="lane-exp-txt">Exp {Math.round(hoveredSeg.exposure * 100)}%</span>
								{#if (hoveredSeg.highlight_clip ?? 0) > 0.05 || (hoveredSeg.shadow_clip ?? 0) > 0.1}
									<span class="muted">(clip {Math.round(Math.max(hoveredSeg.highlight_clip ?? 0, hoveredSeg.shadow_clip ?? 0) * 100)}%)</span>
								{/if}
								{#if hoveredSeg.dynamics}
									{@const dyn = hoveredSeg.dynamics}
									{@const mode = deriveCameraMode(dyn, hoveredSeg.impact)}
									{@const dir = dominantMoveDirection(dyn)}
									{@const band = dominantInstabilityBand(dyn)}
									· <span class="lane-motion-txt">Camera {cameraModeLabel(mode, dir)}</span>{#if dyn.cam_unobservable}<span class="muted"> ({unobservableReasonLabel(dyn.cam_unobservable)})</span>{:else if dyn.move_speed >= 0.05}<span class="muted"> ({dyn.move_speed.toFixed(2)} fw/s)</span>{/if}
									{#if !dyn.cam_unobservable}
										· <span class="lane-shake-txt">Instab {dyn.instability.toFixed(1)}%</span>{#if dyn.instability >= 0.35}<span class="muted"> (crop {Math.round(dyn.stab_crop * 100)}%{#if band}, {band}{/if})</span>{/if}
									{/if}
									{#if dyn.activity >= 0.08}
										· <span class="lane-scene-txt">Scene {Math.round(dyn.activity * 100)}% {dyn.activity_kind}</span>
									{/if}
								{:else}
									· <span class="lane-motion-txt">Motion {Math.round(segMotion(hoveredSeg) * 100)}%</span>{#if (hoveredSeg.confidence?.motion ?? 1) < 0.2}<span class="muted"> (uncertain)</span>{/if}
									· <span class="lane-shake-txt">Shake {Math.round(segShake(hoveredSeg) * 100)}%</span>{#if !hoveredSeg.impact && (hoveredSeg.confidence?.shake ?? 1) < 0.2}<span class="muted"> (uncertain)</span>{/if}
								{/if}
								{#if hoveredSeg.zoom_level != null}
									· <span class="lane-zoom-txt">Zoom {hoveredSeg.zoom_level.toFixed(2)}×{#if hoveredSeg.zoom_rate != null && Math.abs(hoveredSeg.zoom_rate) >= 0.04} ({hoveredSeg.zoom_rate > 0 ? '+' : ''}{hoveredSeg.zoom_rate.toFixed(2)}/s){/if}</span>{#if (hoveredSeg.zoom_confidence ?? 1) < 0.25}<span class="muted"> (low conf)</span>{/if}
								{/if}
							{/if}
							{#if hoveredSeg.artifacts != null}
								· <span class="lane-art-txt">Artifacts {Math.round(hoveredSeg.artifacts * 100)}%</span>
								<span class="muted">(Analog {Math.round((hoveredSeg.analog_artifacts ?? 0) * 100)}% · Digital {Math.round((hoveredSeg.digital_artifacts ?? 0) * 100)}%{#if artTags.length} · {artTags.join(', ')}{/if})</span>
							{/if}
							{#if hoveredSeg.impact}<span class="impact-pill">IMPACT</span>{/if}
							{#if hoveredSeg.flags?.length}<span class="muted">· {hoveredSeg.flags.join(', ')}</span>{/if}
						</span>
					{:else}
						<span class="muted tabular">
							Mean: Focus {Math.round(analysis.mean_sharpness * 100)}% · Exp {Math.round(analysis.mean_exposure * 100)}% · Motion {Math.round((analysis.mean_motion ?? 0) * 100)}% · Peak Shake {Math.round((analysis.max_shake ?? (1 - analysis.mean_stability)) * 100)}%
							{#if analysis.mean_artifacts != null}
								· <span class="lane-art-txt">Artifacts {Math.round(analysis.mean_artifacts * 100)}%</span>
								(pk {Math.round((analysis.max_artifacts ?? analysis.mean_artifacts) * 100)}%, Analog {Math.round((analysis.mean_analog_artifacts ?? 0) * 100)}% · Digital {Math.round((analysis.mean_digital_artifacts ?? 0) * 100)}%)
							{/if}
							{#if (analysis.impact_times?.length ?? 0) > 0}
								· <span class="impact-pill">{analysis.impact_times!.length} impact(s)</span>
							{/if}
						</span>
					{/if}
				</div>

				{#if matchedMoments.length > 0}
					<div class="moment-chips" data-testid="matched-moments">
						{#each matchedMoments.slice(0, 12) as m, mi (mi)}
							<button
								type="button"
								class="moment-chip tabular"
								class:impact={m.hasImpact}
								onclick={() => ctrl.seekTo(m.startS)}
							>
								▶ {fmtDuration(m.startS)}–{fmtDuration(m.endS)}
								<span class="muted">({(m.endS - m.startS).toFixed(1)}s)</span>
								{#if m.hasImpact}<span>⚡</span>{/if}
							</button>
						{/each}
					</div>
				{:else}
					<div class="muted small-note">
						No segments match <strong>{activeLensLabel}</strong> — try another lens (e.g. Crash/Shaky or Clean) or click <strong>Tune</strong>.
					</div>
				{/if}
			</div>
		{:else if onAnalyzeNow && (analysisMode === 'host' || analysisMode === 'both')}
			<div class="qa-empty">
				<span class="muted">No granular clip metrics yet.</span>
				<button type="button" class="text-btn" disabled={analyzing} onclick={() => onAnalyzeNow?.(false)}>
					{analyzing ? 'Analyzing…' : 'Analyze clip'}
				</button>
			</div>
		{/if}
	</div>

	<!-- Modern control bar -->
	<div class="controls">
		<div class="ctrl-group">
			<button
				type="button"
				class="icon-btn"
				aria-label={ctrl.playing ? 'Pause' : 'Play'}
				onclick={() => ctrl.togglePlay()}
			>
				{ctrl.playing ? '⏸' : '▶'}
			</button>
			<button type="button" class="text-btn" title="Back 5s (J)" onclick={() => ctrl.skip(-5)}>
				−5s
			</button>
			<button type="button" class="text-btn" title="Forward 5s" onclick={() => ctrl.skip(5)}>
				+5s
			</button>
			<span class="time-readout tabular">
				{fmtDuration(effectiveTime)} <span class="sep">/</span> {fmtDuration(ctrl.duration || null)}
			</span>
			{#if ctrl.isLive && ctrl.bufferAheadS > 0.2}
				<span class="buf-pill tabular" title="Buffered ahead">
					+{Math.round(ctrl.bufferAheadS)}s buf
				</span>
			{/if}
		</div>

		<div class="ctrl-group right">
			<!-- Volume -->
			<div class="volume-box">
				<button
					type="button"
					class="icon-btn"
					aria-label={ctrl.muted ? 'Unmute' : 'Mute'}
					title="Mute (M)"
					onclick={() => ctrl.toggleMute()}
				>
					{ctrl.muted || ctrl.volume === 0 ? '🔇' : ctrl.volume < 0.5 ? '🔉' : '🔊'}
				</button>
				<input
					type="range"
					class="vol-slider"
					min="0"
					max="1"
					step="0.05"
					value={ctrl.muted ? 0 : ctrl.volume}
					aria-label="Volume"
					oninput={(e) => ctrl.setVolume(Number((e.currentTarget as HTMLInputElement).value))}
				/>
			</div>

			<!-- Playback speed -->
			<div class="menu-anchor">
				<button
					type="button"
					class="text-btn"
					class:accent-btn={ctrl.playbackRate !== 1}
					aria-label="Playback speed"
					aria-expanded={menuOpen === 'speed'}
					onclick={(e) => {
						e.stopPropagation();
						menuOpen = menuOpen === 'speed' ? null : 'speed';
					}}
				>
					{ctrl.playbackRate}×
				</button>
				{#if menuOpen === 'speed'}
					<div class="popover" role="menu" tabindex="-1" onclick={(e) => e.stopPropagation()} onkeydown={(e) => e.stopPropagation()}>
						<div class="pop-title">Playback speed</div>
						{#each SPEED_PRESETS as s (s)}
							<button
								type="button"
								class="pop-item"
								class:selected={ctrl.playbackRate === s}
								onclick={() => {
									ctrl.setSpeed(s);
									menuOpen = null;
								}}
							>
								<span>{s === 1 ? '1× (Normal)' : `${s}×`}</span>
								{#if ctrl.playbackRate === s}<span>✓</span>{/if}
							</button>
						{/each}
					</div>
				{/if}
			</div>

			<!-- LUT (3D .cube real-time preview) -->
			{#if luts.length > 0 || defaultLut}
				<div class="menu-anchor">
					<button
						type="button"
						class="text-btn"
						class:accent-btn={Boolean(activeLutEntry)}
						aria-label="Color LUT"
						aria-expanded={menuOpen === 'lut'}
						data-testid="lut-button"
						title={defaultLut ? `Default LUT (${defaultLut.matched_scope}): ${defaultLut.lut.name}` : 'Select viewing LUT'}
						onclick={(e) => {
							e.stopPropagation();
							menuOpen = menuOpen === 'lut' ? null : 'lut';
						}}
					>
						{activeLutEntry ? `LUT: ${activeLutEntry.name}` : 'LUT: Off'}
					</button>
					{#if menuOpen === 'lut'}
						<div class="popover quality-pop" role="menu" tabindex="-1" onclick={(e) => e.stopPropagation()} onkeydown={(e) => e.stopPropagation()}>
							<div class="pop-title">Viewing LUT (3D .cube)</div>
							{#if defaultLut}
								<button
									type="button"
									class="pop-item"
									class:selected={!lutBypass && lutOverrideId === undefined}
									onclick={() => {
										lutBypass = false;
										lutOverrideId = undefined;
										menuOpen = null;
									}}
								>
									<span class="opt-text">
										<strong>Auto: {defaultLut.lut.name}</strong>
										<small>{defaultLut.matched_scope}</small>
									</span>
									{#if !lutBypass && lutOverrideId === undefined}<span>✓</span>{/if}
								</button>
							{/if}
							<button
								type="button"
								class="pop-item"
								class:selected={!activeLutId}
								onclick={() => {
									lutBypass = true;
									menuOpen = null;
								}}
							>
								<span class="opt-text">
									<strong>Off (Original / Log)</strong>
									<small>Bypass viewing LUT</small>
								</span>
								{#if !activeLutId}<span>✓</span>{/if}
							</button>
							{#each luts as l (l.id)}
								<button
									type="button"
									class="pop-item"
									class:selected={!lutBypass && lutOverrideId === l.id}
									onclick={() => {
										lutBypass = false;
										lutOverrideId = l.id;
										menuOpen = null;
									}}
								>
									<span class="opt-text">
										<strong>{l.name}</strong>
										<small>{l.size}³ · {l.file_name}</small>
									</span>
									{#if !lutBypass && lutOverrideId === l.id}<span>✓</span>{/if}
								</button>
							{/each}
							{#if lutError}
								<div class="pop-title" style="color:var(--l-none);">{lutError}</div>
							{/if}
						</div>
					{/if}
				</div>
			{/if}

			<!-- Quality / ABR -->
			<div class="menu-anchor">
				<button
					type="button"
					class="text-btn"
					aria-label="Stream quality"
					aria-expanded={menuOpen === 'quality'}
					data-testid="quality-button"
					onclick={(e) => {
						e.stopPropagation();
						menuOpen = menuOpen === 'quality' ? null : 'quality';
					}}
				>
					{ctrl.activeQualityLabel}
				</button>
				{#if menuOpen === 'quality'}
					<div class="popover quality-pop" role="menu" tabindex="-1" onclick={(e) => e.stopPropagation()} onkeydown={(e) => e.stopPropagation()}>
						<div class="pop-title">Playback source &amp; quality</div>
						{#each ctrl.qualityOptions as opt (opt.key)}
							<button
								type="button"
								class="pop-item"
								class:selected={ctrl.activeOptionKey === opt.key}
								onclick={() => {
									ctrl.selectQuality(opt.choice);
									menuOpen = null;
								}}
							>
								<span class="opt-text">
									<strong>{opt.label}</strong>
									<small>{opt.description}</small>
								</span>
								{#if ctrl.activeOptionKey === opt.key}<span>✓</span>{/if}
							</button>
						{/each}
					</div>
				{/if}
			</div>

			{#if canPip}
				<button
					type="button"
					class="text-btn"
					title="Picture-in-Picture"
					onclick={() => ctrl.togglePip()}
				>
					PiP
				</button>
			{/if}
			<button
				type="button"
				class="text-btn"
				title="Fullscreen (F)"
				onclick={() => ctrl.toggleFullscreen()}
			>
				{ctrl.fullscreen ? 'Exit FS' : 'FS'}
			</button>
			<a class="dl-link" href={config.originalUrl} download={config.fileName}>Original ↓</a>
		</div>
	</div>

	{#if ctrl.error}
		<div class="player-error" role="alert">
			<span>{ctrl.error}</span>
			{#if config.streamable}
				<button
					type="button"
					class="text-btn"
					onclick={() => ctrl.selectQuality({ kind: 'live', tier: '480p' })}
				>
					Try 480p
				</button>
			{/if}
		</div>
	{/if}

	<p class="shortcuts muted">
		Space/K play · J −5s · L shuttle · ←/→ {ctrl.usesFmp4Offset ? '±2s' : `frame (${config.fps.toFixed(config.fps % 1 === 0 ? 0 : 2)} fps)`} · &lt;/&gt; speed · M mute · F fullscreen · 0–9 jump
	</p>
</div>

<style>
	.track-marker {
		position: absolute;
		top: 50%;
		width: 9px;
		height: 15px;
		padding: 0;
		border: 1.5px solid #10100f;
		border-radius: 3px;
		transform: translate(-50%, -50%);
		z-index: 4;
		cursor: pointer;
	}
	.track-marker:hover {
		transform: translate(-50%, -50%) scale(1.2);
	}
	.player-shell {
		display: grid;
		gap: 0.45rem;
		background: var(--panel);
	}
	.player-shell:fullscreen {
		background: #000;
		padding: 0.75rem;
		display: flex;
		flex-direction: column;
		justify-content: center;
	}
	.viewport {
		position: relative;
		background: #0a0a0a;
		border-radius: 8px;
		overflow: hidden;
		aspect-ratio: 16 / 9;
		max-height: 68vh;
		display: grid;
		place-items: center;
	}
	.player-shell:fullscreen .viewport {
		max-height: none;
		flex: 1;
	}
	video {
		width: 100%;
		height: 100%;
		object-fit: contain;
		cursor: pointer;
	}
	.lut-canvas {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
		object-fit: contain;
		pointer-events: none;
	}
	.center-overlay {
		position: absolute;
		display: inline-flex;
		align-items: center;
		gap: 0.5rem;
		padding: 0.45rem 0.9rem;
		border-radius: 999px;
		background: rgba(15, 15, 14, 0.78);
		color: #fff;
		font-size: 0.85rem;
		pointer-events: none;
	}
	.spinner {
		width: 1rem;
		height: 1rem;
		border: 2px solid rgba(255, 255, 255, 0.3);
		border-top-color: #fff;
		border-radius: 50%;
		animation: spin 0.75s linear infinite;
	}
	@keyframes spin {
		to { transform: rotate(360deg); }
	}
	.big-play {
		position: absolute;
		width: 3.4rem;
		height: 3.4rem;
		border-radius: 50%;
		border: 1px solid rgba(255, 255, 255, 0.28);
		background: rgba(15, 15, 14, 0.72);
		color: #fff;
		font-size: 1.25rem;
		display: grid;
		place-items: center;
		padding: 0 0 0 0.18rem;
	}
	.big-play:hover {
		background: var(--accent);
		border-color: var(--accent);
	}
	.speed-badge {
		position: absolute;
		top: 0.65rem;
		left: 0.65rem;
		padding: 0.15rem 0.55rem;
		border-radius: 999px;
		background: var(--accent);
		color: #fff;
		font-size: 0.78rem;
		font-weight: 700;
		font-variant-numeric: tabular-nums;
		pointer-events: none;
	}
	.osd-toast {
		position: absolute;
		top: 0.65rem;
		right: 0.65rem;
		padding: 0.22rem 0.65rem;
		border-radius: 6px;
		background: rgba(15, 15, 14, 0.82);
		color: #fff;
		font-size: 0.8rem;
		font-weight: 600;
		pointer-events: none;
	}

	.scrubber-wrap {
		padding: 0.25rem 0;
	}
	.track {
		position: relative;
		height: 1.1rem;
		display: flex;
		align-items: center;
		cursor: pointer;
		user-select: none;
		touch-action: none;
	}
	.track-bg,
	.track-buffered,
	.track-played {
		position: absolute;
		height: 5px;
		border-radius: 999px;
		transition: height 0.12s ease;
	}
	.track:hover .track-bg,
	.track:hover .track-buffered,
	.track:hover .track-played {
		height: 7px;
	}
	.track-bg {
		inset: auto 0;
		background: var(--line);
	}
	.track-buffered {
		background: color-mix(in srgb, var(--ink) 28%, transparent);
	}
	.track-played {
		left: 0;
		background: var(--accent);
	}
	.track-thumb {
		position: absolute;
		width: 13px;
		height: 13px;
		border-radius: 50%;
		background: var(--accent);
		border: 2px solid var(--panel);
		transform: translateX(-50%);
		box-shadow: 0 1px 3px rgba(0, 0, 0, 0.35);
	}
	.hover-tip {
		position: absolute;
		bottom: 1.35rem;
		transform: translateX(-50%);
		padding: 0.12rem 0.45rem;
		border-radius: 4px;
		background: #141413;
		color: #fff;
		font-size: 0.74rem;
		pointer-events: none;
		white-space: nowrap;
	}

	.controls {
		display: flex;
		align-items: center;
		justify-content: space-between;
		flex-wrap: wrap;
		gap: 0.5rem;
	}
	.ctrl-group {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.35rem;
	}
	.icon-btn,
	.text-btn {
		padding: 0.22rem 0.5rem;
		font-size: 0.82rem;
		line-height: 1.2;
		border-radius: 6px;
	}
	.accent-btn {
		background: var(--accent);
		border-color: var(--accent);
		color: #fff;
		font-weight: 600;
	}
	.time-readout {
		font-size: 0.84rem;
		margin: 0 0.25rem;
	}
	.sep {
		color: var(--muted);
	}
	.buf-pill {
		font-size: 0.74rem;
		padding: 0.08rem 0.45rem;
		border-radius: 999px;
		background: color-mix(in srgb, var(--l-safe) 16%, transparent);
		color: var(--l-safe);
	}
	.volume-box {
		display: inline-flex;
		align-items: center;
		gap: 0.25rem;
	}
	.vol-slider {
		width: 4.5rem;
		padding: 0;
		border: none;
		background: transparent;
		accent-color: var(--accent);
	}
	.menu-anchor {
		position: relative;
	}
	.popover {
		position: absolute;
		right: 0;
		bottom: calc(100% + 0.4rem);
		min-width: 10.5rem;
		background: var(--panel);
		border: 1px solid var(--line);
		border-radius: 8px;
		padding: 0.35rem;
		box-shadow: 0 8px 24px rgba(0, 0, 0, 0.22);
		z-index: 20;
		display: grid;
		gap: 0.15rem;
	}
	.quality-pop {
		min-width: 17.5rem;
	}
	.pop-title {
		font-size: 0.72rem;
		font-weight: 600;
		text-transform: uppercase;
		letter-spacing: 0.03em;
		color: var(--muted);
		padding: 0.25rem 0.45rem;
	}
	.pop-item {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.6rem;
		width: 100%;
		text-align: left;
		border: none;
		background: transparent;
		padding: 0.35rem 0.5rem;
		border-radius: 6px;
		font-size: 0.82rem;
	}
	.pop-item:hover {
		background: var(--bg);
	}
	.pop-item.selected {
		background: color-mix(in srgb, var(--accent) 14%, transparent);
		color: var(--accent);
	}
	.opt-text {
		display: grid;
		gap: 0.08rem;
	}
	.opt-text small {
		font-size: 0.72rem;
		color: var(--muted);
	}
	.dl-link {
		font-size: 0.82rem;
		margin-left: 0.2rem;
		white-space: nowrap;
	}
	.player-error {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.5rem;
		padding: 0.45rem 0.7rem;
		border-radius: 6px;
		background: color-mix(in srgb, var(--l-none) 12%, transparent);
		color: var(--l-none);
		font-size: 0.84rem;
	}
	.shortcuts {
		margin: 0;
		font-size: 0.78rem;
	}
	.tabular {
		font-variant-numeric: tabular-nums;
	}
	.qa-panel {
		display: grid;
		gap: 0.45rem;
		margin-top: 0.4rem;
		padding: 0.55rem 0.65rem;
		border-radius: 8px;
		background: color-mix(in srgb, var(--panel) 80%, #0d0d0c);
		border: 1px solid var(--line);
	}
	.lens-bar {
		display: flex;
		align-items: center;
		justify-content: space-between;
		flex-wrap: wrap;
		gap: 0.4rem;
	}
	.lens-pills {
		display: flex;
		flex-wrap: wrap;
		gap: 0.28rem;
	}
	.lens-btn {
		font-size: 0.74rem;
		font-weight: 600;
		padding: 0.16rem 0.52rem;
		border-radius: 999px;
		border: 1px solid var(--line);
		background: transparent;
		color: var(--muted);
		cursor: pointer;
	}
	.lens-btn:hover {
		color: var(--ink);
		border-color: color-mix(in srgb, var(--ink) 35%, transparent);
	}
	.lens-btn.active {
		background: var(--accent);
		border-color: var(--accent);
		color: #fff;
	}
	.lens-actions {
		display: flex;
		align-items: center;
		gap: 0.45rem;
		font-size: 0.76rem;
	}
	.match-count {
		color: #5fd19a;
		font-weight: 600;
	}
	.tune-grid {
		display: grid;
		gap: 0.3rem;
		padding: 0.45rem 0.55rem;
		border-radius: 6px;
		background: rgba(0, 0, 0, 0.22);
		border: 1px solid var(--line);
		font-size: 0.74rem;
	}
	.tune-row,
	.tune-extras {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.65rem;
	}
	.tune-lbl {
		width: 4.1rem;
		font-weight: 600;
	}
	.tune-row label,
	.tune-extras label {
		display: inline-flex;
		align-items: center;
		gap: 0.3rem;
		color: var(--muted);
	}
	.tune-row input[type='range'],
	.tune-extras input[type='range'] {
		width: 4.8rem;
		accent-color: var(--accent);
	}
	.inv-chk {
		cursor: pointer;
	}
	.lanes-wrap {
		position: relative;
		display: grid;
		gap: 3px;
	}
	.lanes-playhead {
		position: absolute;
		top: 0;
		bottom: 0;
		width: 1.5px;
		background: rgba(255, 255, 255, 0.85);
		pointer-events: none;
		z-index: 3;
	}
	.lane-row {
		display: grid;
		grid-template-columns: 4.4rem 1fr;
		align-items: center;
		gap: 0.35rem;
	}
	.lane-label {
		font-size: 0.68rem;
		font-weight: 600;
		color: var(--muted);
		text-transform: uppercase;
		letter-spacing: 0.03em;
	}
	.lane-track {
		position: relative;
		height: 18px;
		border-radius: 3px;
		overflow: hidden;
		background: rgba(255, 255, 255, 0.04);
	}
	.lane-track.lane-selects {
		height: 11px;
	}
	.lane-cell {
		position: absolute;
		top: 0;
		bottom: 0;
		box-sizing: border-box;
		border: none;
		border-right: 1px solid rgba(0, 0, 0, 0.25);
		padding: 0;
		margin: 0;
		background: rgba(255, 255, 255, 0.06);
		cursor: pointer;
	}
	.lane-cell.hit {
		background: #3b9a6d;
	}
	.lane-cell.impact-mark {
		box-shadow: inset 0 -3px 0 #ef5350;
	}
	.lane-cell.cut-mark {
		box-shadow: inset 2px 0 0 rgba(255, 255, 255, 0.85);
	}
	.bar-cell {
		position: absolute;
		top: 0;
		bottom: 0;
		box-sizing: border-box;
		border: none;
		border-right: 1px solid rgba(0, 0, 0, 0.2);
		padding: 0;
		margin: 0;
		background: transparent;
		display: flex;
		align-items: flex-end;
		cursor: pointer;
	}
	.bar-cell:hover {
		background: rgba(255, 255, 255, 0.09);
	}
	.bar-fill {
		display: block;
		width: 100%;
		border-radius: 1px 1px 0 0;
		opacity: 0.88;
	}
	.lane-focus-txt { color: #67c5e8; }
	.lane-focus-bg { background: #38a9d4; }
	.lane-exp-txt { color: #eab55a; }
	.lane-exp-bg { background: #d49a35; }
	.lane-clip-bg { background: #e05252; }
	.lane-motion-txt { color: #b58ef5; }
	.lane-motion-bg { background: #9364e8; }
	.lane-shake-txt { color: #f07b75; }
	.lane-shake-bg { background: #d95750; }
	.lane-art-txt { color: #e879c2; }
	.lane-art-bg { background: #d962b0; }
	.lane-dig-bg { background: #e89744; }
	.lane-zoom-txt { color: #5cd4c0; }
	.lane-zoom-bg { background: #3ab8a5; }
	.lane-scene-txt { color: #6ad3b3; }
	.lane-scene-ambient { background: #37a794; }
	.lane-scene-subject { background: #e6a23c; }
	.lane-scene-mixed { background: #6ec49c; }
	.bar-cell.low-conf {
		background: repeating-linear-gradient(
			-45deg,
			rgba(255, 255, 255, 0.03),
			rgba(255, 255, 255, 0.03) 3px,
			rgba(0, 0, 0, 0.18) 3px,
			rgba(0, 0, 0, 0.18) 6px
		);
	}
	.bar-cell.low-conf .bar-fill {
		opacity: 0.25;
	}
	.impact-spike { background: #ff3b30; opacity: 1; }
	.qa-readout {
		font-size: 0.76rem;
		line-height: 1.35;
	}
	.art-pill {
		display: inline-block;
		font-size: 0.68rem;
		font-weight: 700;
		padding: 0.02rem 0.35rem;
		border-radius: 4px;
		background: color-mix(in srgb, #e879c2 22%, transparent);
		color: #f3a4d9;
	}
	.impact-pill {
		display: inline-block;
		font-size: 0.68rem;
		font-weight: 700;
		padding: 0.02rem 0.35rem;
		border-radius: 4px;
		background: color-mix(in srgb, #e05252 24%, transparent);
		color: #ff827b;
		margin-left: 0.25rem;
	}
	.moment-chips {
		display: flex;
		flex-wrap: wrap;
		gap: 0.3rem;
	}
	.moment-chip {
		font-size: 0.74rem;
		padding: 0.14rem 0.48rem;
		border-radius: 5px;
		border: 1px solid color-mix(in srgb, #3b9a6d 45%, transparent);
		background: color-mix(in srgb, #3b9a6d 12%, transparent);
		color: #8ee0b5;
		cursor: pointer;
	}
	.moment-chip:hover {
		background: color-mix(in srgb, #3b9a6d 24%, transparent);
	}
	.moment-chip.impact {
		border-color: color-mix(in srgb, #e05252 55%, transparent);
		background: color-mix(in srgb, #e05252 15%, transparent);
		color: #ff9c96;
	}
	.small-note {
		font-size: 0.75rem;
	}
	.qa-empty {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.5rem;
		font-size: 0.78rem;
		margin-top: 0.15rem;
	}
</style>
