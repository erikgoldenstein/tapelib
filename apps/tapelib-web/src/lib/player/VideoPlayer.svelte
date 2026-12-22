<script lang="ts">
	import { onMount } from 'svelte';
	import type { AnalysisExecutor, ClipAnalysis, SegmentObservation } from '#lib/api.ts';
	import { fmtDuration } from '#lib/format.ts';
	import { PlayerController } from './controller.svelte.ts';
	import { SPEED_PRESETS, type PlayerConfig } from './types.ts';

	let {
		config,
		analysis = null,
		analysisMode = 'both',
		analyzing = false,
		onAnalyzeNow
	}: {
		config: PlayerConfig;
		analysis?: ClipAnalysis | null;
		analysisMode?: AnalysisExecutor;
		analyzing?: boolean;
		onAnalyzeNow?: () => void;
	} = $props();

	let hoveredSeg = $state<SegmentObservation | null>(null);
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
	let menuOpen = $state<'speed' | 'quality' | null>(null);

	const effectiveTime = $derived(dragging ? dragTime : ctrl.currentTime);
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
			<div class="track-thumb" style={`left:${playedPct}%`}></div>

			{#if hoverTime !== null && hoverRatio !== null}
				<div class="hover-tip tabular" style={`left:${hoverRatio * 100}%`}>
					{fmtDuration(hoverTime)}
				</div>
			{/if}
		</div>

		{#if analysis && analysis.segments.length > 0}
			<div class="qa-timeline" data-testid="analysis-timeline" aria-label="Clip quality segments">
				<div class="qa-bar">
					{#each analysis.segments as seg, i (i)}
						<button
							type="button"
							class={`qa-cell qa-${seg.rating}`}
							class:qa-cut={seg.scene_cut}
							title={`${fmtDuration(seg.start_s)}–${fmtDuration(seg.end_s)} · ${seg.rating} (${Math.round(seg.quality * 100)}%)${seg.flags?.length ? ' · ' + seg.flags.join(', ') : ''}`}
							onpointerenter={() => (hoveredSeg = seg)}
							onpointerleave={() => (hoveredSeg = null)}
							onclick={() => ctrl.seekTo(seg.start_s)}
						></button>
					{/each}
				</div>
				<div class="qa-meta">
					<span class={`qa-pill qa-${analysis.rating}`}>
						{Math.round(analysis.overall_score * 100)}% {analysis.rating}
					</span>
					{#if hoveredSeg}
						<span class="qa-detail tabular">
							{fmtDuration(hoveredSeg.start_s)}–{fmtDuration(hoveredSeg.end_s)} · {hoveredSeg.rating} ({Math.round(hoveredSeg.quality * 100)}%)
							{#if hoveredSeg.flags?.length} · {hoveredSeg.flags.join(', ')}{/if}
						</span>
					{:else}
						<span class="qa-detail">
							Focus {Math.round(analysis.mean_sharpness * 100)}% · Exposure {Math.round(analysis.mean_exposure * 100)}% · Steady {Math.round(analysis.mean_stability * 100)}%
						</span>
					{/if}
					{#if analysis.best_window}
						<button
							type="button"
							class="text-btn qa-jump"
							onclick={() => ctrl.seekTo(analysis!.best_window!.start_s)}
						>
							Jump to best ({fmtDuration(analysis.best_window.start_s)}–{fmtDuration(analysis.best_window.end_s)})
						</button>
					{/if}
				</div>
			</div>
		{:else if onAnalyzeNow && (analysisMode === 'host' || analysisMode === 'both')}
			<div class="qa-empty">
				<span class="muted">No clip quality analysis yet.</span>
				<button type="button" class="text-btn" disabled={analyzing} onclick={onAnalyzeNow}>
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
	.qa-timeline {
		display: grid;
		gap: 0.3rem;
		margin-top: 0.3rem;
	}
	.qa-bar {
		display: flex;
		gap: 1px;
		height: 10px;
		border-radius: 4px;
		overflow: hidden;
		background: var(--line);
	}
	.qa-cell {
		flex: 1;
		border: none;
		padding: 0;
		margin: 0;
		height: 100%;
		cursor: pointer;
		opacity: 0.88;
	}
	.qa-cell:hover {
		opacity: 1;
		filter: brightness(1.18);
	}
	.qa-cell.qa-good {
		background: #3b9a6d;
	}
	.qa-cell.qa-fair {
		background: #c98a2e;
	}
	.qa-cell.qa-poor {
		background: #c44b4b;
	}
	.qa-cell.qa-cut {
		box-shadow: inset 2px 0 0 rgba(255, 255, 255, 0.85);
	}
	.qa-meta,
	.qa-empty {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 0.5rem;
		font-size: 0.78rem;
		margin-top: 0.15rem;
	}
	.qa-pill {
		font-weight: 600;
		padding: 0.05rem 0.45rem;
		border-radius: 999px;
		text-transform: capitalize;
	}
	.qa-pill.qa-good {
		background: color-mix(in srgb, #3b9a6d 20%, transparent);
		color: #5fd19a;
	}
	.qa-pill.qa-fair {
		background: color-mix(in srgb, #c98a2e 22%, transparent);
		color: #f2c16b;
	}
	.qa-pill.qa-poor {
		background: color-mix(in srgb, #c44b4b 22%, transparent);
		color: #f28b8b;
	}
	.qa-detail {
		color: var(--muted);
	}
	.qa-jump {
		margin-left: auto;
	}
</style>
