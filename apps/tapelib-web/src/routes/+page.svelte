<script lang="ts">
	import {
		api,
		type AnalysisOverview,
		type Clip,
		type ClipSearchHit,
		type Shoot,
		type TagIndex
	} from '#lib/api.ts';
	import {
		LENS_PRESETS,
		evaluateSummary,
		lensPreset,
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
	let parsed = $state<ParsedQuery | null>(null);

	function more(node: HTMLElement, grow: () => void) {
		const io = new IntersectionObserver((es) => {
			if (es.some((e) => e.isIntersecting)) grow();
		});
		io.observe(node);
		return { destroy: () => io.disconnect() };
	}

	async function removeTag(content: string, tag: string) {
		try {
			tagIndex = await api.updateTags({ contents: [content], add: [], remove: [tag] });
			tagNotice = `Removed #${tag}.`;
			if (searchHits !== null) await runSearch();
		} catch (e) {
			error = (e as Error).message;
		}
	}

	let shoots = $state<Shoot[]>([]);
	let clips = $state<Map<string, Clip>>(new Map());
	let tagIndex = $state<TagIndex>({ tags: [], by_content: {} });
	let analysis = $state<AnalysisOverview>({ mode: 'both', clips: {} });
	let error = $state('');
	let loading = $state(true);
	let open = $state<string | null>(null);
	let selected = $state<string[]>([]);
	let renaming = $state<string | null>(null);
	let newName = $state('');

	// Search, hierarchical project filter, intent lens & selective clip multi-select
	let searchQuery = $state('');
	let activeProjectTag = $state<string | null>(null);
	let activeLens = $state<Exclude<SelectLensId, 'custom'>>('cinematic-smooth');
	let sortByLens = $state(false);
	let searchHits = $state<ClipSearchHit[] | null>(null);
	let selectedClipIds = $state<string[]>([]);
	let batchTag = $state('');
	let tagNotice = $state('');

	const activeLensFilter = $derived(lensPreset(activeLens).filter);

	function lensScore(cid: string): number {
		const qa = analysis.clips[cid];
		if (!qa) return -1;
		return evaluateSummary(qa, activeLensFilter).matchRatio;
	}

	const orderedSearchHits = $derived.by(() => {
		if (!searchHits) return null;
		if (!sortByLens) return searchHits;
		return [...searchHits].sort((a, b) => lensScore(b.clip.id) - lensScore(a.clip.id));
	});

	function orderedShootClips(ids: string[]): string[] {
		if (!sortByLens) return ids;
		return [...ids].sort((a, b) => lensScore(b) - lensScore(a));
	}

	async function load() {
		try {
			const [s, c, t, a] = await Promise.all([
				api.shoots(),
				api.clips(),
				api.tags(),
				api.analysis().catch(() => ({ mode: 'both' as const, clips: {} }))
			]);
			shoots = s.sort((a, b) => b.start.localeCompare(a.start));
			clips = new Map(c.map((x) => [x.id, x]));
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
			Search clips by date, camera, or project tag, hover any clip for 1s to scrub, or open a clip for full playback and analysis.
		</p>
	</div>
	<a class="upload-cta" href="/ingests">Upload Footage</a>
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
			placeholder="Search clips (e.g. all shots made on the 19.12.2026 by the dji osmo pocket, #animal-documentary, untagged)"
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
					{#each parsed.terms as t (t)}<span class="chip">"{t}"</span>{/each}
					{#each parsed.notes ?? [] as n (n)}<span class="error small-text">{n}</span>{/each}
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
			{#if tagNotice}<p class="muted small-text">{tagNotice}</p>{/if}

			<ul class="clips">
				{#each (orderedSearchHits ?? []).slice(0, shownHits) as h (h.clip.id)}
					{@const qa = analysis.clips[h.clip.id]}
					{@const lensRes = qa ? evaluateSummary(qa, activeLensFilter) : null}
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
								<a href={`/review/${h.clip.id}`}>{fileName(h.clip.primary)}</a>
								{#if qa && lensRes}
									<span
										class="qa-badge"
										class:qa-hit={lensRes.matchRatio >= 0.2}
										class:qa-miss={lensRes.matchRatio < 0.2}
										title={qa.summary}
									>
										{Math.round(lensRes.matchRatio * 100)}% {lensPreset(activeLens).shortLabel}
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
								</div>
								<div class="muted small-text tabular">
									F {Math.round(qa.mean_sharpness * 100)}% · E {Math.round(qa.mean_exposure * 100)}% · M {Math.round((qa.mean_motion ?? 0) * 100)}% · Shake {Math.round((qa.max_shake ?? (1 - qa.mean_stability)) * 100)}%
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

{#if Object.keys(analysis.clips).length > 0}
	<div class="lens-toolbar panel" data-testid="library-lens-bar">
		<span class="muted small-text">Selects lens:</span>
		<div class="lens-chips">
			{#each LENS_PRESETS as p (p.id)}
				<button
					type="button"
					class="tag-pill"
					class:active={activeLens === p.id}
					title={p.hint}
					onclick={() => (activeLens = p.id)}
				>
					{p.label}
				</button>
			{/each}
		</div>
		<label class="sort-toggle small-text">
			<input type="checkbox" bind:checked={sortByLens} /> Sort clips by lens match
		</label>
	</div>
{/if}

{#if loading}
	<p class="muted">Loading…</p>
{:else if shoots.length === 0}
	<p class="muted">No shoots yet. Insert a card: the agent ingests it and the shoots appear here.</p>
{/if}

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
							{@const lensRes = qa ? evaluateSummary(qa, activeLensFilter) : null}
							<li>
								<Scrub content={c.id} label={fileName(c.primary)} durationS={c.duration_s} />
								<div>
									<div class="clip-title-row">
										<a href={`/review/${c.id}`}>{fileName(c.primary)}</a>
										{#if qa && lensRes}
											<span
												class="qa-badge"
												class:qa-hit={lensRes.matchRatio >= 0.2}
												class:qa-miss={lensRes.matchRatio < 0.2}
												title={qa.summary}
											>
												{Math.round(lensRes.matchRatio * 100)}% {lensPreset(activeLens).shortLabel}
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
										</div>
										<div class="muted small-text tabular">
											F {Math.round(qa.mean_sharpness * 100)}% · E {Math.round(qa.mean_exposure * 100)}% · M {Math.round((qa.mean_motion ?? 0) * 100)}% · Shake {Math.round((qa.max_shake ?? (1 - qa.mean_stability)) * 100)}%
										</div>
									{/if}
									{#if ctags.length}
										<div class="clip-tags">
											{#each ctags as t (t)}<span class="mini-tag">#{t}<button type="button" class="untag" aria-label={`Remove #${t}`} title="Remove tag (admin)" onclick={() => removeTag(c.id, t)}>×</button></span>{/each}
										</div>
									{/if}
									<div class="clip-actions">
										<a class="small-link" href={`/review/${c.id}`}>Play &amp; all metadata →</a>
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

<style>
	.page-head { display: flex; align-items: flex-end; justify-content: space-between; gap: 1rem; margin-bottom: 1rem; flex-wrap: wrap; }
	.page-head h1 { margin: 0; }
	.subtitle { margin: 0.2rem 0 0; font-size: 0.86rem; }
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
	.lens-toolbar { display: flex; flex-wrap: wrap; align-items: center; gap: 0.55rem; margin-bottom: 1rem; padding: 0.6rem 0.85rem; }
	.lens-chips { display: flex; flex-wrap: wrap; gap: 0.35rem; }
	.sort-toggle { margin-left: auto; display: inline-flex; align-items: center; gap: 0.35rem; color: var(--muted); cursor: pointer; }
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
