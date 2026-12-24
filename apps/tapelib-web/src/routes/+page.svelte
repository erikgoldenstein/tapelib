<script lang="ts">
	import {
		api,
		type AnalysisOverview,
		type CardSession,
		type Clip,
		type ClipSearchHit,
		type Ingest,
		type Shoot,
		type TagIndex
	} from '#lib/api.ts';
	import {
		LENS_PRESETS,
		cloneFilter,
		evaluateSummary,
		filterToQueryTokens,
		lensPreset,
		openFilter,
		type SelectFilter,
		type SelectLensId
	} from '#lib/analysis.ts';
	import { fmtDate, fmtDay, fileName } from '#lib/format.ts';
	import { live } from '#lib/live.svelte.ts';
	import Scrub from '#lib/components/Scrub.svelte';
	import Checkout from '#lib/components/Checkout.svelte';
	import type { ParsedQuery } from '#lib/api.ts';

	// Long libraries render in pages; more appear as the end comes into view.
	const PAGE = 50;
	let shownShoots = $state(PAGE);
	let shownHits = $state(PAGE);
	let shownClips = $state(120);
	let viewMode = $state<'clips' | 'shoots'>('clips');
	let parsed = $state<ParsedQuery | null>(null);

	function more(node: HTMLElement, grow: () => void) {
		const io = new IntersectionObserver((es) => {
			if (es.some((e) => e.isIntersecting)) grow();
		});
		io.observe(node);
		return { destroy: () => io.disconnect() };
	}

	let lastRemovedTag = $state<{ content: string; tag: string } | null>(null);

	async function removeTag(content: string, tag: string) {
		try {
			tagIndex = await api.updateTags({ contents: [content], add: [], remove: [tag] });
			lastRemovedTag = { content, tag };
			tagNotice = `Removed #${tag}.`;
			if (searchHits !== null) await runSearch();
		} catch (e) {
			error = (e as Error).message;
		}
	}

	async function undoRemoveTag() {
		if (!lastRemovedTag) return;
		const { content, tag } = lastRemovedTag;
		try {
			tagIndex = await api.updateTags({ contents: [content], add: [tag], remove: [] });
			lastRemovedTag = null;
			tagNotice = `Restored #${tag}.`;
			if (searchHits !== null) await runSearch();
		} catch (e) {
			error = (e as Error).message;
		}
	}

	let shoots = $state<Shoot[]>([]);
	let clips = $state<Map<string, Clip>>(new Map());
	let ingests = $state<Map<string, Ingest>>(new Map());
	let cardLabelByIngest = $state<Map<string, string>>(new Map());
	let tagIndex = $state<TagIndex>({ tags: [], by_content: {} });
	let analysis = $state<AnalysisOverview>({ mode: 'both', clips: {} });
	let error = $state('');
	let loading = $state(true);
	let open = $state<string | null>(null);
	let selected = $state<string[]>([]);
	let renaming = $state<string | null>(null);
	let newName = $state('');

	// Search, hierarchical project filter, intent lens, custom metric scales & selective clip multi-select
	let searchQuery = $state('');
	let activeProjectTag = $state<string | null>(null);
	let activeLens = $state<SelectLensId>('cinematic-smooth');
	let customFilter = $state<SelectFilter>(cloneFilter(LENS_PRESETS[0].filter));
	let showCustomScales = $state(false);
	let filterByScales = $state(false);
	let sortByLens = $state(false);
	let searchHits = $state<ClipSearchHit[] | null>(null);
	let selectedClipIds = $state<string[]>([]);
	let batchTag = $state('');
	let tagNotice = $state('');

	function pickLibraryLens(id: SelectLensId) {
		activeLens = id;
		if (id === 'custom') {
			showCustomScales = true;
			filterByScales = true;
		} else {
			customFilter = cloneFilter(lensPreset(id).filter);
		}
	}

	function touchCustomScale() {
		activeLens = 'custom';
		filterByScales = true;
	}

	function resetCustomScales() {
		activeLens = 'custom';
		customFilter = openFilter();
		filterByScales = false;
	}

	function applyScalesToSearch() {
		const scaleTokens = filterToQueryTokens(customFilter);
		// Strip any prior metric tokens from the query box, keeping date/camera/tag/speech clauses.
		const kept = searchQuery
			.replace(/\b(focus|exposure|exp|motion|shake|highlights|shadows|artifacts|artifact|analog|digital):[^\s]+/gi, '')
			.trim();
		searchQuery = [kept, scaleTokens].filter(Boolean).join(' ');
		runSearch();
	}

	const activeLensLabel = $derived(
		activeLens === 'custom' ? 'Custom' : lensPreset(activeLens).shortLabel
	);

	function lensScore(cid: string): number {
		const qa = analysis.clips[cid];
		if (!qa) return -1;
		return evaluateSummary(qa, customFilter).matchRatio;
	}

	const orderedSearchHits = $derived.by(() => {
		if (!searchHits) return null;
		let list = searchHits;
		if (filterByScales) {
			list = list.filter((h) => lensScore(h.clip.id) > 0);
		}
		if (!sortByLens) return list;
		return [...list].sort((a, b) => lensScore(b.clip.id) - lensScore(a.clip.id));
	});

	function orderedShootClips(ids: string[]): string[] {
		let list = ids;
		if (filterByScales) {
			list = list.filter((id) => lensScore(id) > 0);
		}
		if (!sortByLens) return list;
		return [...list].sort((a, b) => lensScore(b) - lensScore(a));
	}

	function clipHref(cid: string): string {
		if (activeProjectTag) {
			return `/review/${cid}?project=${encodeURIComponent(activeProjectTag)}`;
		}
		return `/review/${cid}`;
	}

	interface IngestDividerInfo {
		ingestId: string;
		dateLabel: string;
		title: string;
		subtitle: string;
		count: number;
		tooltip: string;
	}

	type CollectionItem =
		| { kind: 'divider'; key: string; info: IngestDividerInfo }
		| { kind: 'clip'; key: string; clip: Clip };

	const clipCollection = $derived.by(() => {
		let all = Array.from(clips.values());
		if (filterByScales) {
			all = all.filter((c) => lensScore(c.id) > 0);
		}
		if (sortByLens) {
			all.sort((a, b) => lensScore(b.id) - lensScore(a.id));
			return {
				totalClips: all.length,
				items: all.slice(0, shownClips).map((clip): CollectionItem => ({ kind: 'clip', key: clip.id, clip }))
			};
		}

		// Group clips by ingest, ordered newest ingest first, clips chronologically inside each ingest.
		const shootByClip = new Map<string, Shoot>();
		for (const s of shoots) {
			for (const cid of s.clips) shootByClip.set(cid, s);
		}

		const byIngest = new Map<string, Clip[]>();
		for (const c of all) {
			const arr = byIngest.get(c.ingest) ?? [];
			arr.push(c);
			byIngest.set(c.ingest, arr);
		}

		const groups = Array.from(byIngest.entries()).map(([ingestId, list]) => {
			list.sort((a, b) => (a.time ?? '').localeCompare(b.time ?? '') || a.primary.localeCompare(b.primary));
			const ing = ingests.get(ingestId);
			const cardLabel = cardLabelByIngest.get(ingestId) ?? null;
			const dirDateMatch = ing?.dir?.match(/^(\d{4})(\d{2})(\d{2})-(\d{2})(\d{2})(\d{2})/);
			const dirIso = dirDateMatch
				? `${dirDateMatch[1]}-${dirDateMatch[2]}-${dirDateMatch[3]}T${dirDateMatch[4]}:${dirDateMatch[5]}:${dirDateMatch[6]}Z`
				: null;
			const dateStr = list[0]?.time ?? dirIso;
			const sortTime = dirIso ?? list[list.length - 1]?.time ?? list[0]?.time ?? ingestId;
			const devices = Array.from(new Set(list.map((c) => c.device).filter((d): d is string => Boolean(d))));
			const shootName = list.map((c) => {
				const s = shootByClip.get(c.id);
				return s?.name ?? s?.suggested_name ?? null;
			}).find(Boolean);
			const dateLabel = dateStr
				? new Date(dateStr).toLocaleDateString(undefined, { day: '2-digit', month: 'short', year: 'numeric' })
				: 'Unknown date';
			const titleLabel = cardLabel || shootName || devices[0] || ing?.source_kind || `Ingest ${ingestId.slice(0, 8)}`;
			const subtitleParts = [
				devices.length ? devices.slice(0, 2).join(', ') : null,
				ing?.source_kind && ing.source_kind !== titleLabel ? ing.source_kind : null,
				`${list.length} clip${list.length === 1 ? '' : 's'}`
			].filter(Boolean);
			return {
				ingestId,
				sortTime,
				list,
				info: {
					ingestId,
					dateLabel,
					title: titleLabel,
					subtitle: subtitleParts.join(' · '),
					count: list.length,
					tooltip: `Ingest ${ingestId} · ${fmtDate(dateStr)} · ${ing?.source_kind ?? 'archive'} · ${list.length} clip(s)`
				}
			};
		});
		groups.sort((a, b) => b.sortTime.localeCompare(a.sortTime));

		const items: CollectionItem[] = [];
		let emitted = 0;
		for (const g of groups) {
			if (emitted >= shownClips) break;
			items.push({ kind: 'divider', key: `div:${g.ingestId}`, info: g.info });
			for (const clip of g.list) {
				if (emitted >= shownClips) break;
				items.push({ kind: 'clip', key: clip.id, clip });
				emitted++;
			}
		}
		return { totalClips: all.length, items };
	});

	async function load() {
		try {
			const [s, c, t, a, ings, cards] = await Promise.all([
				api.shoots(),
				api.clips(),
				api.tags(),
				api.analysis().catch(() => ({ mode: 'both' as const, clips: {} })),
				api.ingests().catch(() => [] as Ingest[]),
				api.cards().catch(() => [] as CardSession[])
			]);
			shoots = s.sort((a, b) => b.start.localeCompare(a.start));
			clips = new Map(c.map((x) => [x.id, x]));
			ingests = new Map(ings.map((x) => [x.id, x]));
			const cMap = new Map<string, string>();
			for (const card of cards) {
				for (const step of card.ingests) {
					cMap.set(step.ingest_id, card.label);
				}
			}
			cardLabelByIngest = cMap;
			tagIndex = t;
			analysis = a;
			error = '';
			if (searchQuery.trim() || activeProjectTag) {
				searchHits = await api.searchClips(searchQuery.trim(), activeProjectTag ?? undefined);
			}
		} catch (e) {
			error = (e as Error).message;
		} finally {
			loading = false;
		}
	}

	$effect(() => {
		void live.library;
		void live.analysis;
		load();
	});

	async function runSearch() {
		const q = searchQuery.trim();
		if (!q && !activeProjectTag) {
			searchHits = null;
			return;
		}
		try {
			shownHits = PAGE;
			[searchHits, parsed] = await Promise.all([
				api.searchClips(q, activeProjectTag ?? undefined),
				q ? api.parseSearch(q) : Promise.resolve(null)
			]);
			error = '';
		} catch (e) {
			error = (e as Error).message;
		}
	}

	function selectProject(tag: string | null) {
		activeProjectTag = activeProjectTag === tag ? null : tag;
		void runSearch();
	}

	function clearSearch() {
		searchQuery = '';
		activeProjectTag = null;
		searchHits = null;
		parsed = null;
		selectedClipIds = [];
	}

	function toggleClip(id: string) {
		selectedClipIds = selectedClipIds.includes(id)
			? selectedClipIds.filter((x) => x !== id)
			: [...selectedClipIds, id];
	}

	function selectAllHits() {
		if (!searchHits) return;
		const next = new Set(selectedClipIds);
		for (const h of searchHits) next.add(h.clip.id);
		selectedClipIds = Array.from(next);
	}

	async function addSelectedToProject(tagOverride?: string) {
		const raw = (tagOverride ?? batchTag).trim();
		if (!raw || !selectedClipIds.length) return;
		const tags = raw
			.split(/[,;\n]+/)
			.map((s) => s.trim())
			.filter(Boolean);
		if (!tags.length) return;
		try {
			tagIndex = await api.updateTags({ contents: selectedClipIds, add: tags, remove: [] });
			tagNotice = `Added ${selectedClipIds.length} clip(s) to ${tags.join(', ')}.`;
			if (!tagOverride) batchTag = '';
			if (searchHits !== null) {
				await runSearch();
			}
		} catch (e) {
			error = (e as Error).message;
		}
	}

	const title = (s: Shoot) => s.name ?? s.suggested_name ?? fmtDay(s.start);

	async function act(f: () => Promise<unknown>) {
		try {
			await f();
			error = '';
			await load();
		} catch (e) {
			error = (e as Error).message;
		}
	}

	const rename = (s: Shoot) =>
		act(async () => {
			await api.decide({ decision: 'rename', shoot: s.id, name: newName.trim() });
			renaming = null;
		});
	const merge = () =>
		act(async () => {
			await api.decide({ decision: 'merge', shoots: selected });
			selected = [];
		});
	const split = (s: Shoot, c: Clip) => act(() => api.decide({ decision: 'split', shoot: s.id, at: c.time! }));
	const toggle = (id: string) =>
		(selected = selected.includes(id) ? selected.filter((x) => x !== id) : [...selected, id]);
</script>

<header class="page-head">
	<div>
		<h1>Library</h1>
		<p class="muted subtitle">
			Browse all clips with ingest dividers, switch to shoots/ingests view, hover any clip for 1s to scrub, or open for full playback and analysis.
		</p>
	</div>
	<div class="head-actions">
		<div class="view-switch" role="group" aria-label="Library layout">
			<button
				type="button"
				class="view-btn"
				class:active={viewMode === 'clips'}
				data-testid="view-clips"
				onclick={() => (viewMode = 'clips')}
			>
				Clips ({clips.size})
			</button>
			<button
				type="button"
				class="view-btn"
				class:active={viewMode === 'shoots'}
				data-testid="view-shoots"
				onclick={() => (viewMode = 'shoots')}
			>
				Shoots / Ingests ({shoots.length})
			</button>
		</div>
		<a class="upload-cta" href="/ingests">Upload Footage</a>
	</div>
</header>

{#if error}<p class="error" role="alert">{error}</p>{/if}

<section class="panel search-panel" aria-label="Search and project tags" data-testid="search-panel">
	<form
		class="search-row"
		onsubmit={(e) => {
			e.preventDefault();
			runSearch();
		}}
	>
		<input
			type="search"
			bind:value={searchQuery}
			aria-label="Search clips"
			placeholder='Search (e.g. said:"i was there" · visual:sunset · similar:<id> · overexposed shaking · shake:>=45 · #project)'
		/>
		<button type="submit" class="primary">Search</button>
		{#if searchQuery || activeProjectTag || searchHits !== null}
			<button type="button" onclick={clearSearch}>Clear</button>
		{/if}
	</form>

	{#if tagIndex.tags.length}
		<div class="projects-strip" data-testid="project-tags">
			<span class="muted label">Projects:</span>
			{#each tagIndex.tags as t (t.tag)}
				<button
					type="button"
					class="tag-pill"
					class:active={activeProjectTag === t.tag}
					onclick={() => selectProject(t.tag)}
					title={t.parent ? `Inherits into ${t.parent}` : 'Project tag'}
				>
					{#if t.depth > 0}↳ {/if}{t.tag} <span class="count">{t.total_count}</span>
				</button>
			{/each}
		</div>
	{/if}

	{#if searchHits !== null}
		<div class="results-bar" data-testid="search-results">
			{#if parsed}
				<div class="parsed" data-testid="parsed-query" aria-label="How the search was read">
					<span class="muted small-text">Read as:</span>
					{#each parsed.dates as d (d)}<span class="chip">date {d}</span>{/each}
					{#each parsed.tags as t (t)}<span class="chip">#{t}</span>{/each}
					{#each parsed.devices as d (d)}<span class="chip">camera {d}</span>{/each}
					{#each parsed.extensions as e (e)}<span class="chip">.{e}</span>{/each}
					{#if parsed.untagged_only}<span class="chip">untagged</span>{/if}
					{#if parsed.lens}<span class="chip chip-metric">lens {parsed.lens}</span>{/if}
					{#if parsed.impacts_only}<span class="chip chip-impact">impacts only</span>{/if}
					{#each parsed.metrics ?? [] as m, mi (mi)}<span class="chip chip-metric">{m.label}</span>{/each}
					{#each parsed.speech_phrases ?? [] as sp (sp)}<span class="chip chip-speech">speech "{sp}" (audio later)</span>{/each}
					{#each parsed.terms as t (t)}<span class="chip">"{t}"</span>{/each}
					{#each parsed.notes ?? [] as n (n)}<span class="note-chip small-text">{n}</span>{/each}
				</div>
			{/if}
			<div class="results-head">
				<strong>{searchHits.length} matching clip(s)</strong>
				{#if activeProjectTag}<span class="muted">in #{activeProjectTag}</span>{/if}
				<button type="button" class="small" disabled={!searchHits.length} onclick={selectAllHits}>
					Select all results ({searchHits.length})
				</button>
				{#if selectedClipIds.length}
					<button type="button" class="small" onclick={() => (selectedClipIds = [])}>
						Clear selection ({selectedClipIds.length})
					</button>
				{/if}
			</div>

			{#if selectedClipIds.length}
				<div class="batch-bar">
					<form
						onsubmit={(e) => {
							e.preventDefault();
							addSelectedToProject();
						}}
					>
						<input
							type="text"
							bind:value={batchTag}
							aria-label="Project tag for selected clips"
							placeholder="e.g. animal-documentary-part-10"
						/>
						<button type="submit" class="primary small" disabled={!batchTag.trim()}>
							Add {selectedClipIds.length} selected to project
						</button>
					</form>
					<Checkout contents={selectedClipIds} />
				</div>
			{/if}
			{#if tagNotice}
				<p class="muted small-text">
					{tagNotice}
					{#if lastRemovedTag}
						<button type="button" class="small" onclick={undoRemoveTag}>Undo</button>
					{/if}
				</p>
			{/if}

			<ul class="clips">
				{#each (orderedSearchHits ?? []).slice(0, shownHits) as h (h.clip.id)}
					{@const qa = analysis.clips[h.clip.id]}
					{@const lensRes = qa ? evaluateSummary(qa, customFilter) : null}
					<li>
						<input
							type="checkbox"
							aria-label={`Select clip ${fileName(h.clip.primary)}`}
							checked={selectedClipIds.includes(h.clip.id)}
							onchange={() => toggleClip(h.clip.id)}
						/>
						<Scrub content={h.clip.id} label={fileName(h.clip.primary)} durationS={h.clip.duration_s} />
						<div>
							<div class="clip-title-row">
								<a href={clipHref(h.clip.id)}>{fileName(h.clip.primary)}</a>
								{#if qa && lensRes}
									<span
										class="qa-badge"
										class:qa-hit={lensRes.matchRatio >= 0.2}
										class:qa-miss={lensRes.matchRatio < 0.2}
										title={qa.summary}
									>
										{Math.round(lensRes.matchRatio * 100)}% {activeLensLabel}
										{#if lensRes.matchedSeconds >= 0.5}· {lensRes.matchedSeconds.toFixed(1)}s{/if}
									</span>
									{#if (qa.impact_count ?? 0) > 0}
										<span class="qa-badge qa-impact">{qa.impact_count} impact</span>
									{/if}
								{/if}
							</div>
							<div class="muted">
								{fmtDate(h.clip.time)} · {h.clip.device ?? 'unknown device'}
								{#if h.clip.duration_s} · {h.clip.duration_s.toFixed(1)} s{/if}
							</div>
							{#if qa && lensRes}
								<div class="qa-dual" title={qa.summary} aria-label="Clip metric profile">
									<div class="qa-strip">
										{#each lensRes.matchedBuckets as hit, bi (bi)}
											<span class="qa-seg" class:qa-seg-hit={hit}></span>
										{/each}
									</div>
									{#if qa.shake_strip?.length}
										<div class="qa-strip qa-strip-motion">
											{#each qa.shake_strip as sh, bi (bi)}
												{@const mo = qa.motion_strip?.[bi] ?? 0}
												<span
													class="qa-seg"
													style={`background:${sh >= 42 ? '#e05252' : mo >= 14 ? '#9364e8' : 'rgba(255,255,255,0.12)'};opacity:${Math.max(0.25, Math.max(sh, mo) / 100)}`}
												></span>
											{/each}
										</div>
									{/if}
									{#if qa.artifact_strip?.length}
										<div class="qa-strip qa-strip-motion">
											{#each qa.artifact_strip as art, bi (bi)}
												{@const dig = qa.digital_strip?.[bi] ?? 0}
												{@const an = qa.analog_strip?.[bi] ?? 0}
												<span
													class="qa-seg"
													style={`background:${art < 15 ? 'rgba(255,255,255,0.08)' : dig > an ? '#e89744' : '#d962b0'};opacity:${art < 15 ? 0.5 : Math.max(0.35, art / 100)}`}
												></span>
											{/each}
										</div>
									{/if}
								</div>
								<div class="muted small-text tabular">
									F {Math.round(qa.mean_sharpness * 100)}% · E {Math.round(qa.mean_exposure * 100)}% · M {Math.round((qa.mean_motion ?? 0) * 100)}% · Shake {Math.round((qa.max_shake ?? (1 - qa.mean_stability)) * 100)}%{#if qa.mean_artifacts != null} · Art {Math.round(qa.mean_artifacts * 100)}%{/if}
								</div>
							{/if}
							{#if h.speech_hits?.length}
								<div class="semantic-hits">
									{#each h.speech_hits.slice(0, 2) as sh, si (si)}
										<a class="mini-tag speech-hit" href={`${clipHref(h.clip.id)}${clipHref(h.clip.id).includes('?') ? '&' : '?'}t=${sh.start_s.toFixed(1)}`}>
											💬 {Math.floor(sh.start_s / 60)}:{String(Math.floor(sh.start_s % 60)).padStart(2, '0')} “{sh.text.slice(0, 68)}{sh.text.length > 68 ? '…' : ''}”
										</a>
									{/each}
								</div>
							{/if}
							{#if h.visual_hit}
								<div class="semantic-hits">
									<a class="mini-tag visual-hit" href={`${clipHref(h.clip.id)}${clipHref(h.clip.id).includes('?') ? '&' : '?'}t=${h.visual_hit.time_s.toFixed(1)}`}>
										👁 {Math.round(h.visual_hit.score * 100)}% @ {Math.floor(h.visual_hit.time_s / 60)}:{String(Math.floor(h.visual_hit.time_s % 60)).padStart(2, '0')}
										{#if h.visual_hit.tags?.length} · {h.visual_hit.tags.slice(0, 3).join(', ')}{/if}
									</a>
								</div>
							{/if}
							{#if h.tags.length}
								<div class="clip-tags">
									{#each h.tags as t (t)}
										<span class="mini-tag">#{t}</span>
									{/each}
								</div>
							{/if}
						</div>
					</li>
				{:else}
					<li class="muted">No clips match this search.</li>
				{/each}
			</ul>
			{#if searchHits.length > shownHits}
				<button type="button" class="small" use:more={() => (shownHits += PAGE)} onclick={() => (shownHits += PAGE)}>
					Show more ({searchHits.length - shownHits} left)
				</button>
			{/if}
		</div>
	{/if}
</section>

{#if selected.length > 1}
	<p class="bar">
		{selected.length} shoots selected
		<button class="primary" onclick={merge}>Merge into one shoot</button>
		<button onclick={() => (selected = [])}>Clear</button>
	</p>
{/if}

<div class="lens-panel panel" data-testid="library-lens-bar">
	<div class="lens-toolbar">
		<span class="muted small-text">Selects lens:</span>
		<div class="lens-chips">
			{#each LENS_PRESETS as p (p.id)}
				<button
					type="button"
					class="tag-pill"
					class:active={activeLens === p.id}
					title={p.hint}
					onclick={() => pickLibraryLens(p.id)}
				>
					{p.label}
				</button>
			{/each}
			<button
				type="button"
				class="tag-pill"
				class:active={activeLens === 'custom' || showCustomScales}
				title="Set custom min/max & invert thresholds for every visual scale"
				onclick={() => (showCustomScales = !showCustomScales)}
			>
				{showCustomScales ? 'Custom Scales ▴' : 'Custom Scales ▾'}
			</button>
		</div>
		<div class="lens-toggles">
			<label class="sort-toggle small-text">
				<input type="checkbox" bind:checked={filterByScales} /> Only matching clips
			</label>
			<label class="sort-toggle small-text">
				<input type="checkbox" bind:checked={sortByLens} /> Sort by match
			</label>
		</div>
	</div>

	{#if showCustomScales}
		<div class="custom-scales" data-testid="library-custom-scales">
			<div class="scale-row">
				<span class="scale-lbl s-focus">Focus</span>
				<label>min <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.focus.min} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.focus.min * 100)}%</span></label>
				<label>max <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.focus.max} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.focus.max * 100)}%</span></label>
				<label class="inv"><input type="checkbox" bind:checked={customFilter.focus.invert} onchange={touchCustomScale} /> Invert</label>
			</div>
			<div class="scale-row">
				<span class="scale-lbl s-exp">Exposure</span>
				<label>min <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.exposure.min} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.exposure.min * 100)}%</span></label>
				<label>max <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.exposure.max} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.exposure.max * 100)}%</span></label>
				<label class="inv"><input type="checkbox" bind:checked={customFilter.exposure.invert} onchange={touchCustomScale} /> Invert</label>
			</div>
			<div class="scale-row">
				<span class="scale-lbl s-motion">Motion</span>
				<label>min <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.motion.min} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.motion.min * 100)}%</span></label>
				<label>max <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.motion.max} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.motion.max * 100)}%</span></label>
				<label class="inv"><input type="checkbox" bind:checked={customFilter.motion.invert} onchange={touchCustomScale} /> Invert</label>
			</div>
			<div class="scale-row">
				<span class="scale-lbl s-shake">Shake</span>
				<label>min <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.shake.min} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.shake.min * 100)}%</span></label>
				<label>max <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.shake.max} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.shake.max * 100)}%</span></label>
				<label class="inv"><input type="checkbox" bind:checked={customFilter.shake.invert} onchange={touchCustomScale} /> Invert</label>
			</div>
			<div class="scale-row">
				<span class="scale-lbl s-exp">Overexp.</span>
				<label>min <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.highlights.min} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.highlights.min * 100)}%</span></label>
				<label>max <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.highlights.max} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.highlights.max * 100)}%</span></label>
				<label class="inv"><input type="checkbox" bind:checked={customFilter.highlights.invert} onchange={touchCustomScale} /> Invert</label>
			</div>
			<div class="scale-row">
				<span class="scale-lbl muted">Shadows</span>
				<label>min <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.shadows.min} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.shadows.min * 100)}%</span></label>
				<label>max <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.shadows.max} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.shadows.max * 100)}%</span></label>
				<label class="inv"><input type="checkbox" bind:checked={customFilter.shadows.invert} onchange={touchCustomScale} /> Invert</label>
			</div>
			<div class="scale-row">
				<span class="scale-lbl s-art">Artifacts</span>
				<label>min <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.artifacts.min} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.artifacts.min * 100)}%</span></label>
				<label>max <input type="range" min="0" max="1" step="0.05" bind:value={customFilter.artifacts.max} oninput={touchCustomScale} /> <span class="tabular">{Math.round(customFilter.artifacts.max * 100)}%</span></label>
				<label class="inv"><input type="checkbox" bind:checked={customFilter.artifacts.invert} onchange={touchCustomScale} /> Invert</label>
			</div>
			<div class="scale-footer">
				<label class="inv small-text"><input type="checkbox" bind:checked={customFilter.impactsOnly} onchange={touchCustomScale} /> Impacts / crashes only</label>
				<span class="muted small-text">Audio/speech (<code>said:"…"</code>): planned later</span>
				<div class="scale-btns">
					<button type="button" class="small" onclick={applyScalesToSearch}>Combine with Search</button>
					<button type="button" class="small" onclick={resetCustomScales}>Reset</button>
				</div>
			</div>
		</div>
	{/if}
</div>

{#if loading}
	<p class="muted">Loading…</p>
{:else if clips.size === 0 && shoots.length === 0}
	<p class="muted">No clips yet. Insert a card or upload footage to populate the library.</p>
{:else if viewMode === 'clips'}
	{#if selectedClipIds.length && searchHits === null}
		<div class="panel batch-bar" style="margin-bottom: 0.75rem;">
			<form
				onsubmit={(e) => {
					e.preventDefault();
					addSelectedToProject();
				}}
			>
				<input
					type="text"
					bind:value={batchTag}
					aria-label="Project tag for selected clips"
					placeholder="e.g. animal-documentary-part-10"
				/>
				<button type="submit" class="primary small" disabled={!batchTag.trim()}>
					Add {selectedClipIds.length} selected to project
				</button>
			</form>
			<Checkout contents={selectedClipIds} />
			<button type="button" class="small" onclick={() => (selectedClipIds = [])}>
				Clear ({selectedClipIds.length})
			</button>
		</div>
	{/if}

	<div class="clips-flow" data-testid="clips-collection">
		{#each clipCollection.items as item (item.key)}
			{#if item.kind === 'divider'}
				<div class="ingest-divider" data-testid="ingest-divider" title={item.info.tooltip}>
					<div class="divider-line" aria-hidden="true"></div>
					<div class="divider-meta">
						<span class="divider-date tabular">{item.info.dateLabel}</span>
						<strong class="divider-title">{item.info.title}</strong>
						<span class="divider-sub muted">{item.info.subtitle}</span>
					</div>
				</div>
			{:else}
				{@const c = item.clip}
				{@const ctags = tagIndex.by_content[c.id] ?? []}
				{@const qa = analysis.clips[c.id]}
				{@const lensRes = qa ? evaluateSummary(qa, customFilter) : null}
				{@const isSelected = selectedClipIds.includes(c.id)}
				{@const artPct = qa?.mean_artifacts != null ? Math.round(qa.mean_artifacts * 100) : 0}
				{@const maxZoom = qa?.max_zoom ?? 1}
				<!--
				  Constraint brief (Refactoring UI Workflow B/C):
				  Primary: full-bleed 16:9 frame (~82% of card surface).
				  Secondary: corner lens/duration scrims + flush 5px metric ribbon + filename.
				  Tertiary: camera + compact numeric editorial readout (F/E/M/S, Z/A only when salient).
				  Separation: surface color lift + subtle 1px border on card only (no double borders).
				-->
				<article
					class="clip-card"
					class:selected={isSelected}
					data-testid="clip-card"
					title={`${fileName(c.primary)} · ${fmtDate(c.time)} · ${c.device ?? 'Unknown camera'}${qa ? ` · ${qa.summary}` : ''}`}
				>
					<div class="card-media">
						<Scrub
							content={c.id}
							label={fileName(c.primary)}
							durationS={c.duration_s}
							href={clipHref(c.id)}
							fullBleed={true}
						/>
						<label class="card-chk" class:visible={isSelected}>
							<input
								type="checkbox"
								aria-label={`Select clip ${fileName(c.primary)}`}
								checked={isSelected}
								onchange={() => toggleClip(c.id)}
							/>
						</label>
						{#if qa && lensRes}
							<div class="card-badges">
								<span
									class="overlay-pill tabular"
									class:overlay-hit={lensRes.matchRatio >= 0.2}
									title={`${Math.round(lensRes.matchRatio * 100)}% ${activeLensLabel}${lensRes.matchedSeconds >= 0.5 ? ` · ${lensRes.matchedSeconds.toFixed(1)}s` : ''} · ${qa.summary}`}
								>
									{Math.round(lensRes.matchRatio * 100)}%
								</span>
								{#if maxZoom >= 1.18}
									<span class="overlay-pill overlay-zoom tabular" title={`Peak zoom ${maxZoom.toFixed(1)}×`}>
										{maxZoom.toFixed(1)}×
									</span>
								{/if}
								{#if (qa.impact_count ?? 0) > 0}
									<span class="overlay-pill overlay-impact tabular" title={`${qa.impact_count} impact(s)`}>
										{qa.impact_count}⚡
									</span>
								{/if}
							</div>
						{/if}
					</div>
					{#if qa && lensRes}
						<div class="card-ribbon" title={qa.summary} aria-label="Clip metric profile">
							<div class="ribbon-row ribbon-match">
								{#each lensRes.matchedBuckets as hit, bi (bi)}
									<span class="ribbon-seg" class:ribbon-hit={hit}></span>
								{/each}
							</div>
							{#if qa.shake_strip?.length}
								<div class="ribbon-row">
									{#each qa.shake_strip as sh, bi (bi)}
										{@const mo = qa.motion_strip?.[bi] ?? 0}
										{@const art = qa.artifact_strip?.[bi] ?? 0}
										{@const dig = qa.digital_strip?.[bi] ?? 0}
										{@const an = qa.analog_strip?.[bi] ?? 0}
										{@const act = qa.activity_strip?.[bi] ?? 0}
										<span
											class="ribbon-seg"
											style={`background:${sh >= 42 ? '#e05252' : art >= 35 ? (dig > an ? '#e89744' : '#d962b0') : mo >= 14 ? '#9364e8' : act >= 22 ? '#37a794' : 'rgba(255,255,255,0.06)'};opacity:${Math.max(0.28, Math.max(sh, mo, art, act) / 100)}`}
										></span>
									{/each}
								</div>
							{/if}
						</div>
					{/if}
					<div class="card-foot">
						<div class="card-row1">
							<a class="card-name" href={clipHref(c.id)} title={c.primary}>{fileName(c.primary)}</a>
							<span class="card-cam" title={c.device ?? 'Unknown camera'}>{c.device ?? ''}</span>
						</div>
						{#if qa || ctags.length}
							<div class="card-row2">
								{#if qa}
									{@const actPct = qa.mean_activity != null ? Math.round(qa.mean_activity * 100) : 0}
									<span class="card-metrics tabular" title={qa.summary}>
										F{Math.round(qa.mean_sharpness * 100)} · E{Math.round(qa.mean_exposure * 100)} · M{Math.round((qa.mean_motion ?? 0) * 100)} · S{Math.round((qa.max_shake ?? (1 - qa.mean_stability)) * 100)}{#if actPct >= 22} · <span class="m-zoom">Sc{actPct}</span>{/if}{#if maxZoom >= 1.18} · <span class="m-zoom">Z{maxZoom.toFixed(1)}×</span>{/if}{#if artPct >= 15} · <span class="m-art">A{artPct}</span>{/if}
									</span>
								{/if}
								{#if ctags.length}
									<div class="card-tags">
										{#each ctags.slice(0, 2) as t (t)}
											<span class="micro-tag">#{t}<button type="button" class="untag" aria-label={`Remove #${t}`} title="Remove tag (admin)" onclick={() => removeTag(c.id, t)}>×</button></span>
										{/each}
										{#if ctags.length > 2}
											<span class="micro-tag muted">+{ctags.length - 2}</span>
										{/if}
									</div>
								{/if}
							</div>
						{/if}
					</div>
				</article>
			{/if}
		{:else}
			<p class="muted">No clips match the current lens/scale filter.</p>
		{/each}
	</div>
	{#if clipCollection.totalClips > shownClips}
		<button type="button" class="small" style="margin-top:0.75rem;" use:more={() => (shownClips += 120)} onclick={() => (shownClips += 120)}>
			Show more clips ({clipCollection.totalClips - shownClips} left)
		</button>
	{/if}
{:else}
	<ul class="shoots">
		{#each shoots.slice(0, shownShoots) as s (s.id)}
			<li class="panel" data-testid="shoot">
				<div class="head">
					<input type="checkbox" aria-label={`Select ${title(s)}`} checked={selected.includes(s.id)} onchange={() => toggle(s.id)} />
					{#if renaming === s.id}
						<form onsubmit={(e) => { e.preventDefault(); rename(s); }}>
							<input aria-label="Shoot name" bind:value={newName} />
							<button class="primary" disabled={!newName.trim()}>Save</button>
							<button type="button" onclick={() => (renaming = null)}>Cancel</button>
						</form>
					{:else}
						<button class="title" onclick={() => (open = open === s.id ? null : s.id)} aria-expanded={open === s.id}>
							<strong>{title(s)}</strong>
						</button>
						<button class="small" onclick={() => { renaming = s.id; newName = s.name ?? s.suggested_name ?? ''; }}>Rename</button>
					{/if}
				</div>
				<p class="muted meta">
					{fmtDate(s.start)} – {fmtDate(s.end)} · {s.clips.length} clips · {s.devices.join(', ')}
					{#if !s.name && s.suggested_name}· suggested name{/if}
				</p>
				{#if open === s.id}
					<Checkout contents={s.clips} />
					<ul class="clips">
						{#each orderedShootClips(s.clips) as id, i (id)}
							{@const c = clips.get(id)}
							{#if c}
								{@const ctags = tagIndex.by_content[c.id] ?? []}
								{@const qa = analysis.clips[c.id]}
								{@const lensRes = qa ? evaluateSummary(qa, customFilter) : null}
								<li>
									<Scrub content={c.id} label={fileName(c.primary)} durationS={c.duration_s} />
									<div>
										<div class="clip-title-row">
											<a href={clipHref(c.id)}>{fileName(c.primary)}</a>
											{#if qa && lensRes}
												<span
													class="qa-badge"
													class:qa-hit={lensRes.matchRatio >= 0.2}
													class:qa-miss={lensRes.matchRatio < 0.2}
													title={qa.summary}
												>
													{Math.round(lensRes.matchRatio * 100)}% {activeLensLabel}
													{#if lensRes.matchedSeconds >= 0.5}· {lensRes.matchedSeconds.toFixed(1)}s{/if}
												</span>
												{#if (qa.impact_count ?? 0) > 0}
													<span class="qa-badge qa-impact">{qa.impact_count} impact</span>
												{/if}
											{/if}
										</div>
										<div class="muted">{fmtDate(c.time)} · {c.device ?? 'unknown device'}</div>
										<div class="muted">
											time: {c.confidence}{c.duration_s ? ` · ${c.duration_s.toFixed(1)} s` : ''}
											{#if c.sidecars.length} · {c.sidecars.length} sidecar(s){/if}
										</div>
										{#if qa && lensRes}
											<div class="qa-dual" title={qa.summary} aria-label="Clip metric profile">
												<div class="qa-strip">
													{#each lensRes.matchedBuckets as hit, bi (bi)}
														<span class="qa-seg" class:qa-seg-hit={hit}></span>
													{/each}
												</div>
												{#if qa.shake_strip?.length}
													<div class="qa-strip qa-strip-motion">
														{#each qa.shake_strip as sh, bi (bi)}
															{@const mo = qa.motion_strip?.[bi] ?? 0}
															<span
																class="qa-seg"
																style={`background:${sh >= 42 ? '#e05252' : mo >= 14 ? '#9364e8' : 'rgba(255,255,255,0.12)'};opacity:${Math.max(0.25, Math.max(sh, mo) / 100)}`}
															></span>
														{/each}
													</div>
												{/if}
												{#if qa.artifact_strip?.length}
													<div class="qa-strip qa-strip-motion">
														{#each qa.artifact_strip as art, bi (bi)}
															{@const dig = qa.digital_strip?.[bi] ?? 0}
															{@const an = qa.analog_strip?.[bi] ?? 0}
															<span
																class="qa-seg"
																style={`background:${art < 15 ? 'rgba(255,255,255,0.08)' : dig > an ? '#e89744' : '#d962b0'};opacity:${art < 15 ? 0.5 : Math.max(0.35, art / 100)}`}
															></span>
														{/each}
													</div>
												{/if}
											</div>
											<div class="muted small-text tabular">
												F {Math.round(qa.mean_sharpness * 100)}% · E {Math.round(qa.mean_exposure * 100)}% · M {Math.round((qa.mean_motion ?? 0) * 100)}% · Shake {Math.round((qa.max_shake ?? (1 - qa.mean_stability)) * 100)}%{#if qa.mean_artifacts != null} · Art {Math.round(qa.mean_artifacts * 100)}%{/if}
											</div>
										{/if}
										{#if ctags.length}
											<div class="clip-tags">
												{#each ctags as t (t)}<span class="mini-tag">#{t}<button type="button" class="untag" aria-label={`Remove #${t}`} title="Remove tag (admin)" onclick={() => removeTag(c.id, t)}>×</button></span>{/each}
											</div>
										{/if}
										<div class="clip-actions">
											<a class="small-link" href={clipHref(c.id)}>Play &amp; all metadata →</a>
											{#if i > 0 && c.time}
												<button class="small" onclick={() => split(s, c)}>Split here</button>
											{/if}
										</div>
									</div>
								</li>
							{/if}
						{/each}
					</ul>
				{/if}
			</li>
		{/each}
	</ul>
	{#if shoots.length > shownShoots}
		<button type="button" class="small" use:more={() => (shownShoots += PAGE)} onclick={() => (shownShoots += PAGE)}>
			Show more shoots ({shoots.length - shownShoots} left)
		</button>
	{/if}
{/if}

<style>
	.page-head { display: flex; align-items: flex-end; justify-content: space-between; gap: 1rem; margin-bottom: 1rem; flex-wrap: wrap; }
	.page-head h1 { margin: 0; }
	.subtitle { margin: 0.2rem 0 0; font-size: 0.86rem; }
	.head-actions { display: flex; align-items: center; gap: 0.65rem; flex-wrap: wrap; }
	.view-switch {
		display: inline-flex;
		border: 1px solid var(--line);
		border-radius: 7px;
		overflow: hidden;
		background: var(--panel);
	}
	.view-btn {
		border: none;
		border-radius: 0;
		background: transparent;
		padding: 0.34rem 0.7rem;
		font-size: 0.82rem;
		font-weight: 600;
		color: var(--muted);
		cursor: pointer;
	}
	.view-btn + .view-btn { border-left: 1px solid var(--line); }
	.view-btn.active { background: var(--accent); color: #fff; }
	.clips-flow {
		display: flex;
		flex-wrap: wrap;
		align-items: stretch;
		gap: 0.5rem;
	}
	.ingest-divider {
		display: flex;
		align-items: stretch;
		gap: 0.4rem;
		padding: 0.25rem 0.25rem 0.25rem 0.1rem;
		flex: 0 0 auto;
		min-height: 11.2rem;
	}
	.divider-line {
		width: 2.5px;
		border-radius: 999px;
		background: linear-gradient(180deg, var(--accent) 0%, color-mix(in srgb, var(--accent) 24%, transparent) 100%);
	}
	.divider-meta {
		writing-mode: vertical-rl;
		transform: rotate(180deg);
		display: flex;
		align-items: center;
		gap: 0.4rem;
		font-size: 0.72rem;
		line-height: 1.2;
		max-height: 12.2rem;
		overflow: hidden;
		white-space: nowrap;
	}
	.divider-date { color: var(--accent); font-weight: 700; letter-spacing: 0.02em; }
	.divider-title { color: var(--ink); font-weight: 600; }
	.divider-sub { font-size: 0.68rem; }
	.clip-card {
		width: 268px;
		flex: 1 1 248px;
		max-width: 316px;
		padding: 0;
		background: var(--panel);
		border: 1px solid var(--line);
		border-radius: 8px;
		overflow: hidden;
		display: flex;
		flex-direction: column;
		transition: border-color 120ms ease, background 120ms ease;
	}
	.clip-card:hover {
		border-color: var(--border);
		background: var(--elevated);
	}
	.clip-card.selected {
		border-color: var(--border-accent);
	}
	.card-media {
		position: relative;
		width: 100%;
		background: #0e0e0d;
	}
	.card-chk {
		position: absolute;
		top: 0.35rem;
		left: 0.35rem;
		z-index: 2;
		display: inline-flex;
		align-items: center;
		justify-content: center;
		width: 1.45rem;
		height: 1.45rem;
		border-radius: 5px;
		background: rgba(12, 12, 11, 0.72);
		cursor: pointer;
		opacity: 0;
		transition: opacity 120ms ease;
	}
	.clip-card:hover .card-chk,
	.clip-card:focus-within .card-chk,
	.card-chk.visible {
		opacity: 1;
	}
	.card-chk input {
		margin: 0;
		padding: 0;
		width: 0.85rem;
		height: 0.85rem;
		accent-color: var(--accent);
		cursor: pointer;
	}
	.card-badges {
		position: absolute;
		top: 0.35rem;
		right: 0.35rem;
		z-index: 2;
		display: flex;
		align-items: center;
		gap: 0.2rem;
		pointer-events: none;
	}
	.overlay-pill {
		font-size: 0.66rem;
		font-weight: 600;
		line-height: 1.3;
		padding: 0.05rem 0.36rem;
		border-radius: 4px;
		background: rgba(14, 14, 13, 0.78);
		color: var(--muted);
	}
	.overlay-pill.overlay-hit {
		background: rgba(20, 52, 37, 0.86);
		color: #6ee0a8;
	}
	.overlay-pill.overlay-zoom {
		background: rgba(16, 48, 45, 0.86);
		color: #64dcc8;
	}
	.overlay-pill.overlay-impact {
		background: rgba(68, 22, 22, 0.88);
		color: #ff948e;
	}
	.card-ribbon {
		display: flex;
		flex-direction: column;
		gap: 1px;
		background: #10100f;
	}
	.ribbon-row {
		display: flex;
		gap: 1px;
		height: 2px;
		width: 100%;
	}
	.ribbon-row.ribbon-match {
		height: 3px;
	}
	.ribbon-seg {
		flex: 1;
		height: 100%;
		background: rgba(255, 255, 255, 0.06);
	}
	.ribbon-seg.ribbon-hit {
		background: #3b9a6d;
	}
	.card-foot {
		padding: 0.32rem 0.48rem 0.38rem;
		display: flex;
		flex-direction: column;
		gap: 0.14rem;
		min-width: 0;
	}
	.card-row1 {
		display: flex;
		align-items: baseline;
		justify-content: space-between;
		gap: 0.4rem;
		min-width: 0;
	}
	.card-name {
		font-size: 0.78rem;
		font-weight: 500;
		color: var(--ink);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
		text-decoration: none;
		min-width: 0;
	}
	.card-name:hover { color: var(--accent); text-decoration: underline; }
	.card-cam {
		font-size: 0.68rem;
		color: var(--tertiary);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
		max-width: 45%;
		flex-shrink: 0;
	}
	.card-row2 {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 0.35rem;
		min-width: 0;
	}
	.card-metrics {
		font-size: 0.65rem;
		color: var(--tertiary);
		white-space: nowrap;
		overflow: hidden;
		text-overflow: ellipsis;
		min-width: 0;
	}
	.m-zoom { color: #5cd4c0; }
	.m-art { color: #e879c2; }
	.card-tags {
		display: flex;
		align-items: center;
		gap: 0.2rem;
		flex-shrink: 0;
	}
	.micro-tag {
		font-size: 0.64rem;
		padding: 0 0.3rem;
		border-radius: 4px;
		background: color-mix(in srgb, var(--accent) 12%, transparent);
		color: var(--accent);
		white-space: nowrap;
		line-height: 1.4;
	}
	.upload-cta {
		text-decoration: none;
		background: var(--accent-fill);
		color: #fff;
		font-weight: 600;
		font-size: 0.85rem;
		padding: 0.42rem 0.85rem;
		border-radius: 7px;
	}
	.upload-cta:hover { background: var(--accent-fill-hover); text-decoration: none; }
	.search-panel { display: grid; gap: 0.75rem; margin-bottom: 1.25rem; }
	.search-row { display: flex; gap: 0.5rem; align-items: center; }
	.search-row input { flex: 1; min-width: 0; }
	.projects-strip { display: flex; flex-wrap: wrap; align-items: center; gap: 0.4rem; }
	.projects-strip .label { font-size: 0.85rem; }
	.tag-pill { font-size: 0.82rem; padding: 0.15rem 0.55rem; border-radius: 999px; }
	.tag-pill.active { background: var(--accent); border-color: var(--accent); color: #fff; }
	.tag-pill .count { opacity: 0.75; margin-left: 0.2rem; }
	.results-bar { display: grid; gap: 0.65rem; border-top: 1px solid var(--line); padding-top: 0.75rem; }
	.results-head, .batch-bar { display: flex; flex-wrap: wrap; align-items: center; gap: 0.5rem; }
	.small-text { font-size: 0.82rem; margin: 0; }
	.clip-tags { display: flex; flex-wrap: wrap; gap: 0.3rem; margin-top: 0.2rem; }
	.semantic-hits { display: flex; gap: 0.35rem; flex-wrap: wrap; margin-top: 0.25rem; }
	.speech-hit { color: #b8dcff; border-color: rgba(138, 180, 224, 0.45); text-decoration: none; }
	.visual-hit { color: #c7f0c2; border-color: rgba(126, 204, 120, 0.45); text-decoration: none; }
	.mini-tag { font-size: 0.75rem; padding: 0.05rem 0.4rem; border-radius: 999px; background: color-mix(in srgb, var(--accent) 14%, transparent); color: var(--accent); }
	.untag { border: none; background: none; padding: 0 0 0 0.25rem; color: inherit; font-size: 0.8rem; cursor: pointer; }
	.parsed { display: flex; flex-wrap: wrap; gap: 0.35rem; align-items: center; }
	.chip { font-size: 0.78rem; padding: 0.05rem 0.45rem; border-radius: 999px; border: 1px solid var(--line); }

	.shoots, .clips { list-style: none; padding: 0; margin: 0; display: grid; gap: 0.75rem; }
	.head { display: flex; align-items: center; gap: 0.6rem; flex-wrap: wrap; }
	.title { border: none; background: none; padding: 0; font-size: 1.05rem; text-align: left; }
	.small { font-size: 0.8rem; padding: 0.15rem 0.5rem; }
	.meta { margin: 0.3rem 0 0; }
	.clips { margin-top: 0.5rem; }
	.clips li { display: flex; gap: 0.8rem; align-items: flex-start; }
	.clip-title-row { display: flex; align-items: center; flex-wrap: wrap; gap: 0.45rem; }
	.lens-panel { display: grid; gap: 0.65rem; margin-bottom: 1rem; padding: 0.65rem 0.85rem; }
	.lens-toolbar { display: flex; flex-wrap: wrap; align-items: center; gap: 0.55rem; }
	.lens-chips { display: flex; flex-wrap: wrap; gap: 0.35rem; }
	.lens-toggles { margin-left: auto; display: flex; flex-wrap: wrap; align-items: center; gap: 0.75rem; }
	.sort-toggle { display: inline-flex; align-items: center; gap: 0.35rem; color: var(--muted); cursor: pointer; }
	.custom-scales { display: grid; gap: 0.35rem; padding-top: 0.55rem; border-top: 1px solid var(--line); font-size: 0.78rem; }
	.scale-row { display: flex; align-items: center; flex-wrap: wrap; gap: 0.7rem; }
	.scale-lbl { width: 4.5rem; font-weight: 600; }
	.s-focus { color: #67c5e8; }
	.s-exp { color: #eab55a; }
	.s-motion { color: #b58ef5; }
	.s-shake { color: #f07b75; }
	.s-art { color: #e879c2; }
	.scale-row label { display: inline-flex; align-items: center; gap: 0.3rem; color: var(--muted); }
	.scale-row input[type='range'] { width: 5.5rem; accent-color: var(--accent); }
	.inv { cursor: pointer; display: inline-flex; align-items: center; gap: 0.3rem; }
	.scale-footer { display: flex; align-items: center; flex-wrap: wrap; gap: 0.75rem; padding-top: 0.35rem; border-top: 1px solid var(--line); }
	.scale-btns { margin-left: auto; display: flex; gap: 0.4rem; }
	.chip-metric { border-color: color-mix(in srgb, #9364e8 50%, transparent); color: #c7a9ff; }
	.chip-impact { border-color: color-mix(in srgb, #e05252 55%, transparent); color: #ff8e88; }
	.chip-speech { border-color: color-mix(in srgb, #38a9d4 50%, transparent); color: #8ad8f5; }
	.note-chip { color: #f2c16b; }
	.qa-badge { font-size: 0.72rem; font-weight: 600; padding: 0.06rem 0.45rem; border-radius: 999px; }
	.qa-badge.qa-hit { background: color-mix(in srgb, #3b9a6d 20%, transparent); color: #5fd19a; }
	.qa-badge.qa-miss { background: rgba(255, 255, 255, 0.07); color: var(--muted); }
	.qa-badge.qa-impact { background: color-mix(in srgb, #e05252 22%, transparent); color: #ff8e88; }
	.qa-dual { display: grid; gap: 2px; width: min(17rem, 100%); margin: 0.25rem 0 0.15rem; }
	.qa-strip { display: flex; gap: 1px; height: 5px; width: 100%; border-radius: 3px; overflow: hidden; background: rgba(255, 255, 255, 0.07); }
	.qa-strip-motion { height: 4px; }
	.qa-seg { flex: 1; height: 100%; background: rgba(255, 255, 255, 0.08); }
	.qa-seg.qa-seg-hit { background: #3b9a6d; }
	.tabular { font-variant-numeric: tabular-nums; }
	.clip-actions { display: flex; gap: 0.6rem; align-items: center; margin-top: 0.25rem; }
	.small-link { font-size: 0.82rem; }
	.bar { display: flex; gap: 0.6rem; align-items: center; }
	form { display: flex; gap: 0.4rem; align-items: center; }
</style>
