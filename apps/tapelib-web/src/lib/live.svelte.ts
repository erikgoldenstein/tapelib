// What changed on the server, as counters pages watch. Journal events arrive in bursts (an
// ingest, a fixity run, a worker finishing proxies), so each counter is bumped at most once
// per burst (trailing debounce, never later than MAX_WAIT_MS), and only for the kinds that can
// change what a page shows.
export const live = $state({ library: 0, custody: 0, connected: false });

/// Kinds that change shoots, clips, tags, devices, projects or renders.
export const LIBRARY_KINDS = new Set([
	'seal',
	'ingest.reclaimed',
	'asset.probed',
	'asset.health',
	'asset.tags',
	'clock.period',
	'derivative.created',
	'shoot.decision',
	'project.sent',
	'render.created'
]);

/// Kinds that change ingests, copies and protection levels.
export const CUSTODY_KINDS = new Set([
	'location.declared',
	'ingest.detected',
	'ingest.scanned',
	'ingest.staged',
	'ingest.verified',
	'ingest.failed',
	'ingest.reclaimed',
	'seal',
	'verification',
	'fixity.sweep',
	'override.format',
	'store.capabilities'
]);

const QUIET_MS = 750;
const MAX_WAIT_MS = 3000;

type Counter = 'library' | 'custody';
const timers: Record<Counter, { t?: ReturnType<typeof setTimeout>; first?: number }> = {
	library: {},
	custody: {}
};

function bump(c: Counter) {
	const s = timers[c];
	const now = Date.now();
	s.first ??= now;
	if (s.t) clearTimeout(s.t);
	const wait = Math.max(0, Math.min(QUIET_MS, s.first + MAX_WAIT_MS - now));
	s.t = setTimeout(() => {
		s.t = undefined;
		s.first = undefined;
		live[c]++;
	}, wait);
}

/// Feeds one journal event (`lagged` when events were missed: everything may have changed).
export function noteEvent(kind: string) {
	const all = kind === 'lagged';
	if (all || LIBRARY_KINDS.has(kind)) bump('library');
	if (all || CUSTODY_KINDS.has(kind)) bump('custody');
}
