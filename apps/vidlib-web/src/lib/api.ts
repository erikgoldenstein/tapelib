// Thin client of the vidlib v1 API (same origin; the proxy adds the client certificate).

export type Level = 'None' | 'Ingested' | 'TravelSafe' | 'SafeToFormat' | 'Archived';
export const LEVELS: Level[] = ['None', 'Ingested', 'TravelSafe', 'SafeToFormat', 'Archived'];

export interface Shoot {
	id: string;
	start: string;
	end: string;
	clips: string[];
	devices: string[];
	rules: number;
	suggested_name?: string | null;
	name?: string | null;
}

export interface Clip {
	id: string;
	ingest: string;
	primary: string;
	sidecars: [string, string][];
	device?: string | null;
	time?: string | null;
	confidence: 'UpperBound' | 'Inferred' | 'Metadata' | 'Measured';
	duration_s?: number | null;
}

export interface Ingest {
	id: string;
	state: string;
	source_kind?: string | null;
	dir?: string | null;
	reason?: string | null;
	level?: Level | null;
	reduced_guarantee?: string | null;
}

export interface ClockPeriod {
	device: string;
	from: string;
	to?: string | null;
	offset: string;
	tz: string;
	source: string;
}

export interface Project {
	project: string;
	format: string;
	name: string;
	path: string;
	assets: string[];
	by: string;
}

export interface Checkout {
	v: number;
	items: { content: string; original: string; recipe: string; file_name: string }[];
	missing: string[];
}

export type ShootDecision =
	| { decision: 'rename'; shoot: string; name: string }
	| { decision: 'merge'; shoots: string[] }
	| { decision: 'split'; shoot: string; at: string };

export class ApiError extends Error {
	constructor(
		public status: number,
		public code: string,
		message: string
	) {
		super(message);
	}
}

async function check(r: Response): Promise<Response> {
	if (r.ok) return r;
	let code = 'error';
	let message = `${r.status} ${r.statusText}`;
	try {
		const e = await r.json();
		code = e.code ?? code;
		message = e.message ?? message;
	} catch {
		/* not JSON */
	}
	throw new ApiError(r.status, code, message);
}

export async function get<T>(path: string): Promise<T> {
	return (await check(await fetch(path))).json();
}

export async function post<T>(path: string, body: unknown): Promise<T> {
	const r = await fetch(path, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify(body)
	});
	return (await check(r)).json();
}

export async function postBytes<T>(path: string, body: Blob): Promise<T> {
	const r = await fetch(path, {
		method: 'POST',
		headers: { 'content-type': 'application/octet-stream' },
		body
	});
	return (await check(r)).json();
}

export const api = {
	shoots: () => get<Shoot[]>('/v1/shoots'),
	clips: () => get<Clip[]>('/v1/clips'),
	ingests: () => get<Ingest[]>('/v1/ingests'),
	clockPeriods: () => get<ClockPeriod[]>('/v1/clock-periods'),
	addClockPeriod: (p: ClockPeriod) => post<unknown>('/v1/clock-periods', p),
	projects: () => get<Project[]>('/v1/projects'),
	renderJobs: () => get<string[]>('/v1/jobs/renders'),
	decide: (d: ShootDecision) => post<unknown>('/v1/shoot-decisions', d),
	checkout: (contents: string[]) => get<Checkout>(`/v1/checkout?contents=${contents.join(',')}`),
	send: (file: File, format: string) =>
		postBytes<Project>(
			`/v1/projects?format=${encodeURIComponent(format)}&name=${encodeURIComponent(file.name.replace(/\.[^.]+$/, ''))}`,
			file
		),
	metrics: async () => parseMetrics(await (await check(await fetch('/v1/metrics'))).text())
};

/** A proxy's URL (playback in the browser). */
export const proxyUrl = (content: string, recipe = 'h264-gop12-half') =>
	`/v1/derived/${content}/${recipe}`;

export interface Metrics {
	contents: number;
	byLevel: Record<string, number>;
	locations: { id: string; current: number; failed: number; oldestS?: number }[];
	poolFill?: number;
	readOnly: boolean;
	openIngests: number;
	renderJobs: number;
}

/** The Prometheus text the server exposes, as the numbers the UI shows. */
export function parseMetrics(text: string): Metrics {
	const m: Metrics = { contents: 0, byLevel: {}, locations: [], readOnly: false, openIngests: 0, renderJobs: 0 };
	const loc = (id: string) => {
		let l = m.locations.find((x) => x.id === id);
		if (!l) m.locations.push((l = { id, current: 0, failed: 0 }));
		return l;
	};
	for (const line of text.split('\n')) {
		if (!line || line.startsWith('#')) continue;
		const r = /^(\w+)(?:\{(\w+)="((?:[^"\\]|\\.)*)"\})? (.+)$/.exec(line);
		if (!r) continue;
		const [, name, , label, raw] = r;
		const v = Number(raw);
		switch (name) {
			case 'vidlib_contents':
				m.contents = v;
				break;
			case 'vidlib_contents_by_level':
				m.byLevel[label] = v;
				break;
			case 'vidlib_location_current_contents':
				loc(label).current = v;
				break;
			case 'vidlib_location_failed_contents':
				loc(label).failed = v;
				break;
			case 'vidlib_location_oldest_verification_seconds':
				loc(label).oldestS = v;
				break;
			case 'vidlib_pool_fill_ratio':
				m.poolFill = v;
				break;
			case 'vidlib_read_only':
				m.readOnly = v === 1;
				break;
			case 'vidlib_open_ingests':
				m.openIngests = v;
				break;
			case 'vidlib_render_jobs':
				m.renderJobs = v;
				break;
		}
	}
	return m;
}

/** Journal events (SSE); returns a function that stops listening. */
export function onJournal(f: (e: { seq: number; kind: string; payload: unknown }) => void): () => void {
	if (typeof EventSource === 'undefined') return () => {};
	const es = new EventSource('/v1/events');
	es.addEventListener('journal', (ev) => f(JSON.parse((ev as MessageEvent).data)));
	es.addEventListener('lagged', () => f({ seq: -1, kind: 'lagged', payload: null }));
	return () => es.close();
}
