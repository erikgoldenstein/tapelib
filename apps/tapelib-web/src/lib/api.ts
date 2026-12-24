// Client of the tapelib v1 API (same origin; the proxy adds the client certificate). Types and
// paths come from the server's OpenAPI document (`npm run gen` writes api.gen.ts).
import createClient from 'openapi-fetch';
import type { components, paths } from './api.gen.ts';

type S = components['schemas'];
export type Level = S['Level'];
export type Shoot = S['Shoot'];
export type Clip = S['Clip'];
export type Ingest = S['IngestStatus'];
export type ClockPeriod = S['ClockPeriod'];
export type Project = S['ProjectSent'];
export type Checkout = S['Checkout'];
export type ShootDecision = S['ShootDecision'];
export type ContentMetadata = S['ContentMetadata'];
export type CardSession = S['CardSession'];
export type CardIngestStep = S['CardIngestStep'];
export type CardReadStatus = S['CardReadStatus'];
export type CameraInference = S['CameraInference'];
export type UploadInferRequest = S['UploadInferRequest'];
export type UploadCardInference = S['UploadCardInference'];
export type StreamPreset = S['StreamPreset'];
export type TagSummary = S['TagSummary'];
export type TagIndex = S['TagIndex'];
export type TagChange = S['TagChange'];
export type ClipSearchHit = S['ClipSearchHit'];
export type ParsedQuery = S['ParsedQuery'];
export type AnalysisExecutor = S['AnalysisExecutor'];
export type AnalysisOverview = S['AnalysisOverview'];
export type AnalyzersOverview = S['AnalyzersOverview'];
export type AnalyzerInfo = S['AnalyzerInfo'];
export type ClipAnalysis = S['ClipAnalysis'];
export type ClipAnalysisSummary = S['ClipAnalysisSummary'];
export type ClipFields = S['ClipFields'];
export type ContentObservationsResponse = S['ContentObservationsResponse'];
export type Proposal = S['Proposal'];
export type ProposalStatus = S['ProposalStatus'];
export type SegmentObservation = S['SegmentObservation'];
export type SegmentDynamics = S['SegmentDynamics'];
export type ActivityKind = S['ActivityKind'];
export type UnobservableReason = S['UnobservableReason'];
export type CameraMode = S['CameraMode'];
export type MoveDirection = S['MoveDirection'];
export type QualityBand = S['QualityBand'];
export type Health = S['Health'];
export type WorkerNode = S['WorkerNode'];
export type WorkersStatus = S['WorkersStatus'];
export type PendingJobQueue = S['PendingJobQueue'];
export type WorkLogEntry = S['WorkLogEntry'];
export type WorkOverview = S['WorkOverview'];
export type Role = S['Role'];
export type CreateTokenReq = S['CreateTokenReq'];
export type CreateTokenResp = S['CreateTokenResp'];
export type ColorProfileInfo = S['ColorProfileInfo'];
export type LutEntry = S['LutEntry'];
export type LutRule = S['LutRule'];
export type LutCatalog = S['LutCatalog'];
export type ResolvedLut = S['ResolvedLut'];
export type RenderFailure = S['RenderFailure'];
export type TranscriptSegment = S['TranscriptSegment'];
export type VisualTagSummary = S['VisualTagSummary'];
export type ContentTranscriptResponse = S['ContentTranscriptResponse'];
export type VisualMomentMatch = S['VisualMomentMatch'];
export type VisualSearchRequest = S['VisualSearchRequest'];
export type SceneChapter = S['SceneChapter'];
export type SelectItem = S['SelectItem'];
export type SelectReel = S['SelectReel'];
export type ClipMarker = S['ClipMarker'];
export type CreateSelectReelReq = S['CreateSelectReelReq'];
export type UpdateSelectReelReq = S['UpdateSelectReelReq'];
export type CreateMarkerReq = S['CreateMarkerReq'];

export const LEVELS: Level[] = ['None', 'Ingested', 'TravelSafe', 'SafeToFormat', 'Archived'];

export class ApiError extends Error {
	constructor(
		public status: number,
		public code: string,
		message: string
	) {
		super(message);
	}
}

const client = createClient<paths>({ baseUrl: '' });

function notifyAuthExpired(status: number) {
	if (status === 401 && typeof window !== 'undefined') {
		window.dispatchEvent(new CustomEvent('tapelib:auth-expired'));
	}
}

/** The data of a typed call, or an ApiError with the server's code and message. */
async function ok<T>(p: Promise<{ data?: T; error?: unknown; response: Response }>): Promise<T> {
	const { data, error, response } = await p;
	if (response.ok) return data as T;
	notifyAuthExpired(response.status);
	const e = (error ?? {}) as Partial<S['ApiError']>;
	const msg =
		response.status === 401
			? e.message ?? 'Session expired — please sign in again.'
			: e.message ?? `${response.status} ${response.statusText}`;
	throw new ApiError(response.status, e.code ?? (response.status === 401 ? 'unauthorized' : 'error'), msg);
}

export const api = {
	shoots: () => ok(client.GET('/v1/shoots')),
	health: () => ok(client.GET('/v1/health')) as Promise<Health>,
	workers: () => ok(client.GET('/v1/workers')) as Promise<WorkersStatus>,
	jobsOverview: (limit = 150) =>
		ok(client.GET('/v1/jobs/overview', { params: { query: { limit } } })) as Promise<WorkOverview>,
	createEnrollToken: (req: CreateTokenReq) =>
		ok(client.POST('/v1/enroll/tokens', { body: req })) as Promise<CreateTokenResp>,
	// openapi-fetch widens the sidecar tuples to arrays; the schema says [path, content].
	clips: () => ok(client.GET('/v1/clips')) as Promise<Clip[]>,
	tags: () => ok(client.GET('/v1/tags')),
	analysis: () => ok(client.GET('/v1/analysis')) as Promise<AnalysisOverview>,
	analyzers: () => ok(client.GET('/v1/analysis/analyzers')) as Promise<AnalyzersOverview>,
	enqueueAnalysis: (content: string, analyzer: string, force = false) =>
		ok(client.POST('/v1/analyses', { body: { content, analyzer, force, priority: 20 } })),
	clipAnalysis: (cid: string) =>
		ok(
			client.GET('/v1/contents/{cid}/analysis', {
				params: { path: { cid } }
			})
		) as Promise<ClipAnalysis>,
	clipFields: (cid: string) =>
		ok(
			client.GET('/v1/contents/{cid}/fields', {
				params: { path: { cid } }
			})
		) as Promise<ClipFields>,
	clipObservations: (cid: string, analyzer?: string) =>
		ok(
			client.GET('/v1/contents/{cid}/observations', {
				params: { path: { cid }, ...(analyzer ? { query: { analyzer } } : {}) }
			})
		) as Promise<ContentObservationsResponse>,
	clipTranscript: (cid: string) =>
		ok(
			client.GET('/v1/contents/{cid}/transcript', {
				params: { path: { cid } }
			})
		) as Promise<ContentTranscriptResponse>,
	clipSimilar: (cid: string, at_s?: number, limit = 8) =>
		ok(
			client.GET('/v1/contents/{cid}/similar', {
				params: { path: { cid }, query: { ...(at_s != null ? { at_s } : {}), limit } }
			})
		) as Promise<VisualMomentMatch[]>,
	searchVisual: (body: VisualSearchRequest) =>
		ok(client.POST('/v1/clips/search/visual', { body })) as Promise<VisualMomentMatch[]>,
	clipChapters: (cid: string) =>
		ok(
			client.GET('/v1/contents/{cid}/chapters', {
				params: { path: { cid } }
			})
		) as Promise<SceneChapter[]>,
	clipMarkers: (cid: string) =>
		ok(
			client.GET('/v1/contents/{cid}/markers', {
				params: { path: { cid } }
			})
		) as Promise<ClipMarker[]>,
	createMarker: (cid: string, body: CreateMarkerReq) =>
		ok(
			client.POST('/v1/contents/{cid}/markers', {
				params: { path: { cid } },
				body
			})
		) as Promise<ClipMarker>,
	deleteMarker: (cid: string, marker_id: string) =>
		ok(
			client.DELETE('/v1/contents/{cid}/markers/{marker_id}', {
				params: { path: { cid, marker_id } }
			})
		),
	selects: () => ok(client.GET('/v1/selects')) as Promise<SelectReel[]>,
	createSelect: (body: CreateSelectReelReq) =>
		ok(client.POST('/v1/selects', { body })) as Promise<SelectReel>,
	updateSelect: (id: string, body: UpdateSelectReelReq) =>
		ok(
			client.PUT('/v1/selects/{id}', {
				params: { path: { id } },
				body
			})
		) as Promise<SelectReel>,
	deleteSelect: (id: string) =>
		ok(client.DELETE('/v1/selects/{id}', { params: { path: { id } } })),
	renderSelect: (id: string, opts?: { apply_lut?: boolean; project?: string }) =>
		ok(
			client.POST('/v1/selects/{id}/render', {
				params: {
					path: { id },
					query: {
						...(opts?.apply_lut ? { apply_lut: true } : {}),
						...(opts?.project ? { project: opts.project } : {})
					}
				}
			})
		) as Promise<Project>,
	proposals: (content?: string, status?: ProposalStatus) =>
		ok(
			client.GET('/v1/proposals', {
				params: {
					query: {
						...(content ? { content } : {}),
						...(status ? { status } : {})
					}
				}
			})
		) as Promise<Proposal[]>,
	acceptProposal: (id: string) =>
		ok(client.POST('/v1/proposals/{id}/accept', { params: { path: { id } } })) as Promise<Proposal>,
	rejectProposal: (id: string, reason?: string) =>
		ok(
			client.POST('/v1/proposals/{id}/reject', {
				params: { path: { id } },
				body: { reason: reason ?? null }
			})
		) as Promise<Proposal>,
	analyzeClip: (cid: string, force = false) =>
		ok(
			client.POST('/v1/contents/{cid}/analyze', {
				params: { path: { cid }, ...(force ? { query: { force: true } } : {}) }
			})
		) as Promise<ClipAnalysis>,
	updateTags: (change: TagChange) => ok(client.POST('/v1/tags', { body: change })),
	searchClips: (q: string, tag?: string) =>
		ok(
			client.GET('/v1/clips/search', {
				params: { query: { q, ...(tag ? { tag } : {}) } }
			})
		) as Promise<ClipSearchHit[]>,
	parseSearch: (q: string) =>
		ok(client.GET('/v1/clips/search/parse', { params: { query: { q } } })) as Promise<ParsedQuery>,
	ingests: () => ok(client.GET('/v1/ingests')),
	have: (ids: string[]) => ok(client.POST('/v1/have', { body: ids })) as Promise<string[]>,
	whereis: (cid: string) =>
		ok(client.GET('/v1/contents/{cid}/whereis', { params: { path: { cid } } })) as Promise<{
			level?: Level;
			current_copies?: string[];
		}>,
	cards: () => ok(client.GET('/v1/cards')),
	inferCard: (req: UploadInferRequest) => ok(client.POST('/v1/cards/infer', { body: req })),
	metadata: (cid: string, inspect = true, project?: string) =>
		ok(
			client.GET('/v1/contents/{cid}/metadata', {
				params: {
					path: { cid },
					query: { inspect, ...(project ? { project } : {}) }
				}
			})
		) as Promise<ContentMetadata>,
	luts: () => ok(client.GET('/v1/luts')) as Promise<LutCatalog>,
	uploadLut: (file: File, name?: string) =>
		ok(
			client.POST('/v1/luts', {
				params: {
					query: {
						file_name: file.name,
						...(name?.trim() ? { name: name.trim() } : {})
					}
				},
				body: file as unknown as number[],
				bodySerializer: (b) => b as unknown as BodyInit,
				headers: { 'content-type': 'application/octet-stream' }
			})
		) as Promise<LutEntry>,
	deleteLut: (id: string) =>
		ok(client.DELETE('/v1/luts/{id}', { params: { path: { id } } })),
	upsertLutRule: (req: {
		project?: string | null;
		camera: string;
		profile: string;
		lut_id: string;
	}) =>
		ok(
			client.POST('/v1/lut-rules', {
				body: {
					project: req.project ?? null,
					camera: req.camera,
					profile: req.profile,
					lut_id: req.lut_id
				}
			})
		) as Promise<LutRule>,
	deleteLutRule: (id: string) =>
		ok(client.DELETE('/v1/lut-rules/{id}', { params: { path: { id } } })),
	clockPeriods: () => ok(client.GET('/v1/clock-periods')),
	addClockPeriod: (p: ClockPeriod) => ok(client.POST('/v1/clock-periods', { body: p })),
	projects: () => ok(client.GET('/v1/projects')),
	renderJobs: () => ok(client.GET('/v1/jobs/renders')),
	renderFailures: () => ok(client.GET('/v1/renders/failures')) as Promise<RenderFailure[]>,
	decide: (d: ShootDecision) => ok(client.POST('/v1/shoot-decisions', { body: d })),
	checkout: (contents: string[], target?: string) =>
		ok(
			client.POST('/v1/checkout', {
				body: {
					contents,
					...(target ? { target } : {})
				}
			})
		),
	send: (file: File, format: string) =>
		ok(
			client.POST('/v1/projects', {
				params: { query: { format, name: file.name.replace(/\.[^.]+$/, '') } },
				// Raw project bytes, not JSON.
				body: file as unknown as number[],
				bodySerializer: (b) => b as unknown as BodyInit,
				headers: { 'content-type': 'application/octet-stream' }
			})
		),
	metrics: async () => {
		const { data, response } = await client.GET('/v1/metrics', { parseAs: 'text' });
		if (!response.ok) {
			notifyAuthExpired(response.status);
			throw new ApiError(
				response.status,
				response.status === 401 ? 'unauthorized' : 'error',
				response.status === 401
					? 'Session expired — please sign in again.'
					: `${response.status} ${response.statusText}`
			);
		}
		return parseMetrics(data ?? '');
	}
};

/** A proxy's URL (playback in the browser). */
export const proxyUrl = (content: string, recipe = 'h264-gop12-half') =>
	`/v1/derived/${content}/${recipe}`;

/** On-demand live remux/transcode URL (fragmented MP4 fallback). */
export const streamUrl = (content: string, quality = 'auto', start = 0) => {
	const q = new URLSearchParams({ quality });
	if (start > 0.05) q.set('start', start.toFixed(3));
	return `/v1/contents/${content}/stream?${q.toString()}`;
};

/** On-demand VOD HLS multi-variant master playlist (native Safari + hls.js). */
export const hlsMasterUrl = (content: string) => `/v1/contents/${content}/hls/master.m3u8`;

/** On-demand VOD HLS single-quality media playlist. */
export const hlsMediaUrl = (content: string, quality = 'auto') => {
	const q = new URLSearchParams({ quality });
	return `/v1/contents/${content}/hls/index.m3u8?${q.toString()}`;
};

/** Direct download URL of an original file. */
export const originalUrl = (content: string) => `/v1/contents/${content}`;

/** On-demand cached JPEG poster/preview frame URL. */
export const posterUrl = (content: string, at?: number, width = 480) => {
	const q = new URLSearchParams({ width: String(width) });
	if (at !== undefined && Number.isFinite(at) && at >= 0) q.set('at', at.toFixed(1));
	return `/v1/contents/${content}/poster?${q.toString()}`;
};

/** Hover-scrub JPEG contact sheet URL (prebuilt worker sprite or cached on-demand strip). */
export const spriteUrl = (content: string, width = 240, frames = 20) =>
	`/v1/contents/${content}/sprite?width=${width}&frames=${frames}&v=4`;

/** Progressive NDJSON stream of 5%-spaced (default 20) individual hover-scrub JPEG frames. */
export const scrubStreamUrl = (content: string, width = 240, frames = 20) =>
	`/v1/contents/${content}/scrub-stream?width=${width}&frames=${frames}&v=4`;

/** Raw .cube 3D LUT download URL. */
export const lutUrl = (id: string) => `/v1/luts/${id}`;

/** Export URL for a Select reel as OpenTimelineIO (.otio) or FCP7 XML (.xml). */
export const selectExportUrl = (id: string, format: 'otio' | 'fcp7' = 'otio') =>
	`/v1/selects/${encodeURIComponent(id)}/export?format=${format}`;

export interface Metrics {
	contents: number;
	byLevel: Record<string, number>;
	locations: { id: string; current: number; failed: number; oldestS?: number }[];
	poolFill?: number;
	readOnly: boolean;
	journalDamaged: boolean;
	sealChanged: number;
	openIngests: number;
	renderJobs: number;
}

/** The Prometheus text the server exposes, as the numbers the UI shows. */
export function parseMetrics(text: string): Metrics {
	const m: Metrics = {
		contents: 0,
		byLevel: {},
		locations: [],
		readOnly: false,
		journalDamaged: false,
		sealChanged: 0,
		openIngests: 0,
		renderJobs: 0
	};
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
			case 'tapelib_contents':
				m.contents = v;
				break;
			case 'tapelib_contents_by_level':
				m.byLevel[label] = v;
				break;
			case 'tapelib_location_current_contents':
				loc(label).current = v;
				break;
			case 'tapelib_location_failed_contents':
				loc(label).failed = v;
				break;
			case 'tapelib_location_oldest_verification_seconds':
				loc(label).oldestS = v;
				break;
			case 'tapelib_pool_fill_ratio':
				m.poolFill = v;
				break;
			case 'tapelib_read_only':
				m.readOnly = v === 1;
				break;
			case 'tapelib_journal_damaged':
				m.journalDamaged = v === 1;
				break;
			case 'tapelib_seal_changed':
				m.sealChanged = v;
				break;
			case 'tapelib_open_ingests':
				m.openIngests = v;
				break;
			case 'tapelib_render_jobs':
				m.renderJobs = v;
				break;
		}
	}
	return m;
}

/** Journal events (SSE); returns a function that stops listening. Payloads over 16 KiB arrive
 * summarized with `truncated: true` (fetch the resource for the full record). */
export function onJournal(
	f: (e: { seq: number; kind: string; payload: unknown; truncated?: boolean }) => void,
	onState?: (connected: boolean) => void
): () => void {
	if (typeof EventSource === 'undefined') return () => {};
	const es = new EventSource('/v1/events');
	es.onopen = () => onState?.(true);
	es.onerror = () => onState?.(false);
	es.addEventListener('journal', (ev) => f(JSON.parse((ev as MessageEvent).data)));
	es.addEventListener('analysis.updated', (ev) => {
		const data = JSON.parse((ev as MessageEvent).data);
		f({ seq: 0, kind: 'analysis.updated', payload: data });
	});
	es.addEventListener('lagged', () => f({ seq: -1, kind: 'lagged', payload: null }));
	return () => {
		onState?.(false);
		es.close();
	};
}
