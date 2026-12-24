// Cutdown-inspired granular clip filtering, intent lenses, and OTIO Selects export.
// Operates instantaneously on the objective per-segment measurements returned by v2 analysis
// (Focus, Exposure, Clipping, Motion Speed, Camera Shake/Jerk, Impacts, Scene Cuts) with zero
// re-analysis required.

import type {
	CameraMode,
	ClipAnalysis,
	ClipAnalysisSummary,
	MoveDirection,
	SegmentDynamics,
	SegmentObservation,
	UnobservableReason
} from './api.ts';

export type SelectLensId =
	| 'cinematic-smooth'
	| 'static-clean'
	| 'dynamic-action'
	| 'crash-and-shake'
	| 'technical-clean'
	| 'artifact-hunt'
	| 'custom';

export interface MetricRange {
	min: number; // 0..1
	max: number; // 0..1
	invert: boolean;
}

export interface SelectFilter {
	focus: MetricRange;
	exposure: MetricRange;
	motion: MetricRange;
	shake: MetricRange;
	highlights: MetricRange;
	shadows: MetricRange;
	artifacts: MetricRange;
	analogArtifacts: MetricRange;
	digitalArtifacts: MetricRange;
	maxClip: number; // 0..1
	minDurationS: number;
	handleS: number;
	impactsOnly: boolean;
}

export interface LensPreset {
	id: Exclude<SelectLensId, 'custom'>;
	label: string;
	shortLabel: string;
	hint: string;
	filter: SelectFilter;
}

export const LENS_PRESETS: LensPreset[] = [
	{
		id: 'cinematic-smooth',
		label: 'Cinematic Smooth',
		shortLabel: 'Cinematic',
		hint: 'Smooth FPV glides & gimbal pans — sharp, low shake, active motion, low artifacts',
		filter: {
			focus: { min: 0.45, max: 1.0, invert: false },
			exposure: { min: 0.42, max: 1.0, invert: false },
			motion: { min: 0.12, max: 0.85, invert: false },
			shake: { min: 0.0, max: 0.28, invert: false },
			highlights: { min: 0.0, max: 0.35, invert: false },
			shadows: { min: 0.0, max: 0.4, invert: false },
			artifacts: { min: 0.0, max: 0.45, invert: false },
			analogArtifacts: { min: 0.0, max: 1.0, invert: false },
			digitalArtifacts: { min: 0.0, max: 1.0, invert: false },
			maxClip: 0.35,
			minDurationS: 1.0,
			handleS: 0.5,
			impactsOnly: false
		}
	},
	{
		id: 'static-clean',
		label: 'Static / Locked',
		shortLabel: 'Static',
		hint: 'Tripod, talking heads & locked-off B-roll — sharp, balanced, minimal motion, shake & artifacts',
		filter: {
			focus: { min: 0.5, max: 1.0, invert: false },
			exposure: { min: 0.45, max: 1.0, invert: false },
			motion: { min: 0.0, max: 0.16, invert: false },
			shake: { min: 0.0, max: 0.16, invert: false },
			highlights: { min: 0.0, max: 0.35, invert: false },
			shadows: { min: 0.0, max: 0.4, invert: false },
			artifacts: { min: 0.0, max: 0.35, invert: false },
			analogArtifacts: { min: 0.0, max: 1.0, invert: false },
			digitalArtifacts: { min: 0.0, max: 1.0, invert: false },
			maxClip: 0.35,
			minDurationS: 1.0,
			handleS: 0.5,
			impactsOnly: false
		}
	},
	{
		id: 'dynamic-action',
		label: 'Fast Action',
		shortLabel: 'Action',
		hint: 'High-speed flight, sports & whip-pans — high movement, tolerates handheld energy & mild RF noise',
		filter: {
			focus: { min: 0.32, max: 1.0, invert: false },
			exposure: { min: 0.35, max: 1.0, invert: false },
			motion: { min: 0.35, max: 1.0, invert: false },
			shake: { min: 0.0, max: 0.55, invert: false },
			highlights: { min: 0.0, max: 0.45, invert: false },
			shadows: { min: 0.0, max: 0.5, invert: false },
			artifacts: { min: 0.0, max: 0.65, invert: false },
			analogArtifacts: { min: 0.0, max: 1.0, invert: false },
			digitalArtifacts: { min: 0.0, max: 1.0, invert: false },
			maxClip: 0.45,
			minDurationS: 0.8,
			handleS: 0.5,
			impactsOnly: false
		}
	},
	{
		id: 'crash-and-shake',
		label: 'Crash / Shaky',
		shortLabel: 'Crash/Shaky',
		hint: 'Inverted shake & impact hunter — isolates crashes, bumps, tumbles, and chaotic bursts',
		filter: {
			focus: { min: 0.0, max: 1.0, invert: false },
			exposure: { min: 0.0, max: 1.0, invert: false },
			motion: { min: 0.0, max: 1.0, invert: false },
			shake: { min: 0.42, max: 1.0, invert: false },
			highlights: { min: 0.0, max: 1.0, invert: false },
			shadows: { min: 0.0, max: 1.0, invert: false },
			artifacts: { min: 0.0, max: 1.0, invert: false },
			analogArtifacts: { min: 0.0, max: 1.0, invert: false },
			digitalArtifacts: { min: 0.0, max: 1.0, invert: false },
			maxClip: 1.0,
			minDurationS: 0.3,
			handleS: 1.0,
			impactsOnly: false
		}
	},
	{
		id: 'technical-clean',
		label: 'Clean Keepers',
		shortLabel: 'Clean',
		hint: 'Cutdown classic — sharp focus, balanced exposure, low shake, low artifacts regardless of motion speed',
		filter: {
			focus: { min: 0.5, max: 1.0, invert: false },
			exposure: { min: 0.45, max: 1.0, invert: false },
			motion: { min: 0.0, max: 1.0, invert: false },
			shake: { min: 0.0, max: 0.32, invert: false },
			highlights: { min: 0.0, max: 0.35, invert: false },
			shadows: { min: 0.0, max: 0.4, invert: false },
			artifacts: { min: 0.0, max: 0.3, invert: false },
			analogArtifacts: { min: 0.0, max: 1.0, invert: false },
			digitalArtifacts: { min: 0.0, max: 1.0, invert: false },
			maxClip: 0.35,
			minDurationS: 1.0,
			handleS: 0.5,
			impactsOnly: false
		}
	},
	{
		id: 'artifact-hunt',
		label: 'Artifacts / Glitch',
		shortLabel: 'Artifacts',
		hint: 'Isolate analog RF noise, static bands, line tearing, dropouts, or digital blockiness & breakup',
		filter: {
			focus: { min: 0.0, max: 1.0, invert: false },
			exposure: { min: 0.0, max: 1.0, invert: false },
			motion: { min: 0.0, max: 1.0, invert: false },
			shake: { min: 0.0, max: 1.0, invert: false },
			highlights: { min: 0.0, max: 1.0, invert: false },
			shadows: { min: 0.0, max: 1.0, invert: false },
			artifacts: { min: 0.35, max: 1.0, invert: false },
			analogArtifacts: { min: 0.0, max: 1.0, invert: false },
			digitalArtifacts: { min: 0.0, max: 1.0, invert: false },
			maxClip: 1.0,
			minDurationS: 0.3,
			handleS: 0.5,
			impactsOnly: false
		}
	}
];

export function cloneFilter(f: SelectFilter): SelectFilter {
	return {
		focus: { ...f.focus },
		exposure: { ...f.exposure },
		motion: { ...f.motion },
		shake: { ...f.shake },
		highlights: { ...f.highlights },
		shadows: { ...f.shadows },
		artifacts: { ...f.artifacts },
		analogArtifacts: { ...f.analogArtifacts },
		digitalArtifacts: { ...f.digitalArtifacts },
		maxClip: f.maxClip,
		minDurationS: f.minDurationS,
		handleS: f.handleS,
		impactsOnly: f.impactsOnly
	};
}

export function openFilter(): SelectFilter {
	return {
		focus: { min: 0, max: 1, invert: false },
		exposure: { min: 0, max: 1, invert: false },
		motion: { min: 0, max: 1, invert: false },
		shake: { min: 0, max: 1, invert: false },
		highlights: { min: 0, max: 1, invert: false },
		shadows: { min: 0, max: 1, invert: false },
		artifacts: { min: 0, max: 1, invert: false },
		analogArtifacts: { min: 0, max: 1, invert: false },
		digitalArtifacts: { min: 0, max: 1, invert: false },
		maxClip: 1,
		minDurationS: 0.5,
		handleS: 0.5,
		impactsOnly: false
	};
}

/** Serializes any non-default custom metric scale bounds into composable search query tokens. */
export function filterToQueryTokens(f: SelectFilter): string {
	const parts: string[] = [];
	const push = (name: string, r: MetricRange) => {
		const lo = Math.round(r.min * 100);
		const hi = Math.round(r.max * 100);
		if (!r.invert && lo === 0 && hi === 100) return;
		const inv = r.invert ? '!' : '';
		if (lo > 0 && hi < 100) parts.push(`${name}:${inv}${lo}..${hi}`);
		else if (lo > 0) parts.push(`${name}:${inv}>=${lo}`);
		else if (hi < 100) parts.push(`${name}:${inv}<=${hi}`);
		else if (r.invert) parts.push(`${name}:!0..100`);
	};
	push('focus', f.focus);
	push('exposure', f.exposure);
	push('motion', f.motion);
	push('shake', f.shake);
	push('highlights', f.highlights);
	push('shadows', f.shadows);
	push('artifacts', f.artifacts);
	push('analog', f.analogArtifacts);
	push('digital', f.digitalArtifacts);
	if (f.impactsOnly) parts.push('impact');
	return parts.join(' ');
}

export function lensPreset(id: SelectLensId): LensPreset {
	return LENS_PRESETS.find((p) => p.id === id) ?? LENS_PRESETS[0];
}

export function rangeIsConstrained(r: MetricRange): boolean {
	return r.invert || r.min > 1e-4 || r.max < 1 - 1e-4;
}

export function rangeMatches(r: MetricRange, v: number): boolean {
	const inside = v >= r.min - 1e-4 && v <= r.max + 1e-4;
	return r.invert ? !inside : inside;
}

export function segShake(seg: SegmentObservation): number {
	const s = seg.shake ?? 0;
	const m = seg.motion ?? 0;
	if (s > 0 || m > 0 || seg.confidence != null) return s;
	return Math.max(0, Math.min(1, 1 - seg.stability));
}

export function segMotion(seg: SegmentObservation): number {
	return seg.motion ?? 0;
}

export function segArtifacts(seg: SegmentObservation): number | null {
	return seg.artifacts ?? null;
}

export function deriveCameraMode(d: SegmentDynamics, impact = false): CameraMode {
	if (impact) return 'chaotic';
	if (d.cam_unobservable === 'too-fast') return 'chaotic';
	if (d.cam_conf < 0.25 || d.cam_unobservable != null) return 'unknown';
	if (d.instability >= 2.8) return 'chaotic';
	const moving = d.move_speed >= 0.045;
	const shaky = d.instability >= 0.95;
	if (!moving && !shaky) return d.instability < 0.25 ? 'locked' : 'hold';
	if (!moving && shaky) return 'chaotic';
	if (moving && !shaky) return 'move';
	return 'shaky-move';
}

export function dominantMoveDirection(d: SegmentDynamics): MoveDirection | null {
	const total = d.move_mix.reduce((a, b) => a + b, 0);
	if (total === 0 || d.move_speed < 0.03) return null;
	const dirs: MoveDirection[] = ['pan', 'tilt', 'roll', 'zoom', 'travel'];
	let bestIdx = 0;
	let bestVal = -1;
	for (let i = 0; i < 5; i++) {
		const v = d.move_mix[i] ?? 0;
		if (v > bestVal) {
			bestVal = v;
			bestIdx = i;
		}
	}
	return bestVal >= 40 ? dirs[bestIdx] : null;
}

export function dominantInstabilityBand(d: SegmentDynamics): 'tremor' | 'sway' | 'bumps' | null {
	if (d.instability < 0.35) return null;
	const bands: ('tremor' | 'sway' | 'bumps')[] = ['tremor', 'sway', 'bumps'];
	let bestIdx = 0;
	let bestVal = -1;
	for (let i = 0; i < 3; i++) {
		const v = d.instability_bands[i] ?? 0;
		if (v > bestVal) {
			bestVal = v;
			bestIdx = i;
		}
	}
	return bestVal >= 40 ? bands[bestIdx] : null;
}

export function unobservableReasonLabel(reason: UnobservableReason): string {
	switch (reason) {
		case 'nonrigid':
			return 'non-rigid texture (e.g. water/foliage)';
		case 'featureless':
			return 'featureless frame';
		case 'too-fast':
			return 'too fast / motion blur';
		case 'signal-loss':
			return 'signal loss';
		case 'overlay':
			return 'screen-locked overlay';
	}
}

export function cameraModeLabel(mode: CameraMode, dir?: MoveDirection | null): string {
	switch (mode) {
		case 'locked':
			return 'Locked';
		case 'hold':
			return 'Hold';
		case 'move':
			if (dir === 'pan') return 'Pan';
			if (dir === 'tilt') return 'Tilt';
			if (dir === 'roll') return 'Roll';
			if (dir === 'zoom') return 'Zoom';
			if (dir === 'travel') return 'Travel';
			return 'Move';
		case 'shaky-move':
			return dir ? `Shaky ${dir}` : 'Shaky move';
		case 'chaotic':
			return 'Shaky';
		case 'unknown':
			return 'Uncertain';
	}
}

/** Top active analog/digital breakdown tags for hover readout. */
export function segArtifactTags(seg: SegmentObservation): string[] {
	const d = seg.artifact_detail;
	if (!d) return [];
	const pairs: [string, number][] = [
		['signal loss', d.signal_loss ?? 0],
		['RF snow', d.snow ?? 0],
		['sparks', d.impulse ?? 0],
		['line tear', d.line_tear ?? 0],
		['combing', d.combing ?? 0],
		['static bands', d.static_band ?? 0],
		['chroma noise', d.chroma_noise ?? 0],
		['color drop', d.color_dropout ?? 0],
		['blocky', d.blockiness ?? 0],
		['macroblock', d.macroblock_collapse ?? 0],
		['ringing', d.ringing ?? 0],
		['banding', d.banding ?? 0]
	];
	return pairs
		.filter(([, v]) => v >= 0.25)
		.sort((a, b) => b[1] - a[1])
		.slice(0, 3)
		.map(([k, v]) => `${k} ${Math.round(v * 100)}%`);
}

export function matchesSegment(seg: SegmentObservation, f: SelectFilter): boolean {
	if (f.impactsOnly && !seg.impact) return false;
	const conf = seg.confidence;
	if (rangeIsConstrained(f.focus) && (conf?.sharpness ?? 1) < 0.2) return false;
	if (rangeIsConstrained(f.exposure) && (conf?.exposure ?? 1) < 0.2) return false;
	if (rangeIsConstrained(f.motion) && (conf?.motion ?? 1) < 0.2) return false;
	if (rangeIsConstrained(f.shake) && (conf?.shake ?? 1) < 0.2 && !seg.impact) return false;

	if (rangeIsConstrained(f.artifacts)) {
		if (seg.artifacts != null) {
			if (!rangeMatches(f.artifacts, seg.artifacts)) return false;
		} else if (f.artifacts.min > 1e-4 || f.artifacts.invert) {
			return false;
		}
	}
	if (rangeIsConstrained(f.analogArtifacts)) {
		if (seg.analog_artifacts == null || !rangeMatches(f.analogArtifacts, seg.analog_artifacts)) {
			return false;
		}
	}
	if (rangeIsConstrained(f.digitalArtifacts)) {
		if (seg.digital_artifacts == null || !rangeMatches(f.digitalArtifacts, seg.digital_artifacts)) {
			return false;
		}
	}

	const shake = segShake(seg);
	const motion = segMotion(seg);
	const shadowClip = seg.shadow_clip ?? 0;
	const highlightClip = seg.highlight_clip ?? 0;
	if (
		shadowClip > f.maxClip + 1e-4 ||
		highlightClip > f.maxClip + 1e-4 ||
		!rangeMatches(f.highlights, highlightClip) ||
		!rangeMatches(f.shadows, shadowClip)
	) {
		return false;
	}
	const shakeOk = rangeMatches(f.shake, shake) || (f.shake.min >= 0.4 && Boolean(seg.impact));
	return (
		rangeMatches(f.focus, seg.sharpness) &&
		rangeMatches(f.exposure, seg.exposure) &&
		rangeMatches(f.motion, motion) &&
		shakeOk
	);
}

export interface SelectMoment {
	startS: number;
	endS: number;
	paddedStartS: number;
	paddedEndS: number;
	meanFocus: number;
	meanExposure: number;
	meanMotion: number;
	maxShake: number;
	hasImpact: boolean;
}

export function extractMoments(analysis: ClipAnalysis, f: SelectFilter): SelectMoment[] {
	const GAP_TOLERANCE_S = 0.25;
	const segs = analysis.segments;
	const out: SelectMoment[] = [];
	let i = 0;
	while (i < segs.length) {
		if (!matchesSegment(segs[i], f)) {
			i++;
			continue;
		}
		const start = i;
		i++;
		while (
			i < segs.length &&
			matchesSegment(segs[i], f) &&
			(segs[i].coverage_span ?? 0) === (segs[i - 1].coverage_span ?? 0) &&
			segs[i].start_s <= segs[i - 1].end_s + GAP_TOLERANCE_S
		) {
			i++;
		}
		const slice = segs.slice(start, i);
		const startS = slice[0].start_s;
		const endS = slice[slice.length - 1].end_s;
		if (endS - startS + 1e-6 < f.minDurationS) continue;
		const n = slice.length;
		const meanFocus = slice.reduce((a, s) => a + s.sharpness, 0) / n;
		const meanExposure = slice.reduce((a, s) => a + s.exposure, 0) / n;
		const meanMotion = slice.reduce((a, s) => a + segMotion(s), 0) / n;
		const maxShake = slice.reduce((a, s) => Math.max(a, segShake(s)), 0);
		const hasImpact = slice.some((s) => Boolean(s.impact));
		out.push({
			startS,
			endS,
			paddedStartS: Math.max(0, startS - f.handleS),
			paddedEndS: Math.min(analysis.duration_s, endS + f.handleS),
			meanFocus,
			meanExposure,
			meanMotion,
			maxShake,
			hasImpact
		});
	}
	return out;
}

export interface SummaryLensResult {
	matchedBuckets: boolean[];
	matchRatio: number; // 0..1
	matchedSeconds: number;
	hasMetrics: boolean;
}

export function evaluateSummary(sum: ClipAnalysisSummary, f: SelectFilter): SummaryLensResult {
	if (f.impactsOnly && (sum.impact_count ?? 0) === 0) {
		const len = Math.max(1, sum.focus_strip?.length ?? sum.strip?.length ?? 1);
		return {
			matchedBuckets: Array.from({ length: len }, () => false),
			matchRatio: 0,
			matchedSeconds: 0,
			hasMetrics: Boolean(sum.focus_strip?.length)
		};
	}
	const fs = sum.focus_strip ?? [];
	const es = sum.exposure_strip ?? [];
	const ms = sum.motion_strip ?? [];
	const ss = sum.shake_strip ?? [];
	const hs = sum.highlight_strip ?? [];
	const shs = sum.shadow_strip ?? [];
	const as_ = sum.artifact_strip ?? [];
	const ans = sum.analog_strip ?? [];
	const digs = sum.digital_strip ?? [];
	const valid = sum.valid_mask ?? [];
	const sceneConstrained =
		rangeIsConstrained(f.focus) ||
		rangeIsConstrained(f.exposure) ||
		rangeIsConstrained(f.motion) ||
		rangeIsConstrained(f.shake);
	const n = Math.min(fs.length, es.length, ms.length, ss.length);
	if (n === 0) {
		const shake = Math.max(0, Math.min(1, 1 - sum.mean_stability));
		const artOk =
			!rangeIsConstrained(f.artifacts) ||
			(sum.mean_artifacts != null
				? rangeMatches(f.artifacts, sum.mean_artifacts)
				: !f.artifacts.invert && f.artifacts.min <= 1e-4);
		const anOk =
			!rangeIsConstrained(f.analogArtifacts) ||
			(sum.mean_analog_artifacts != null &&
				rangeMatches(f.analogArtifacts, sum.mean_analog_artifacts));
		const digOk =
			!rangeIsConstrained(f.digitalArtifacts) ||
			(sum.mean_digital_artifacts != null &&
				rangeMatches(f.digitalArtifacts, sum.mean_digital_artifacts));
		const ok =
			rangeMatches(f.focus, sum.mean_sharpness) &&
			rangeMatches(f.exposure, sum.mean_exposure) &&
			rangeMatches(f.shake, shake) &&
			(sum.mean_highlight_clip ?? 0) <= f.maxClip + 1e-4 &&
			(sum.mean_shadow_clip ?? 0) <= f.maxClip + 1e-4 &&
			rangeMatches(f.highlights, sum.mean_highlight_clip ?? 0) &&
			rangeMatches(f.shadows, sum.mean_shadow_clip ?? 0) &&
			artOk &&
			anOk &&
			digOk;
		const len = Math.max(1, sum.strip?.length ?? 1);
		return {
			matchedBuckets: Array.from({ length: len }, () => ok),
			matchRatio: ok ? 1 : 0,
			matchedSeconds: ok ? sum.duration_s : 0,
			hasMetrics: false
		};
	}
	const mask = sum.coverage_mask ?? [];
	const matchedBuckets: boolean[] = [];
	let hits = 0;
	let covered = 0;
	for (let i = 0; i < n; i++) {
		if (mask[i] === false) {
			matchedBuckets.push(false);
			continue;
		}
		covered++;
		if (sceneConstrained && valid[i] === false) {
			matchedBuckets.push(false);
			continue;
		}
		const hi = hs[i] !== undefined ? hs[i] / 100 : (sum.mean_highlight_clip ?? 0);
		const sh = shs[i] !== undefined ? shs[i] / 100 : (sum.mean_shadow_clip ?? 0);
		const artOk = !rangeIsConstrained(f.artifacts)
			? true
			: as_[i] !== undefined
				? rangeMatches(f.artifacts, as_[i] / 100)
				: !f.artifacts.invert && f.artifacts.min <= 1e-4;
		const anOk =
			!rangeIsConstrained(f.analogArtifacts) ||
			(ans[i] !== undefined && rangeMatches(f.analogArtifacts, ans[i] / 100));
		const digOk =
			!rangeIsConstrained(f.digitalArtifacts) ||
			(digs[i] !== undefined && rangeMatches(f.digitalArtifacts, digs[i] / 100));
		const ok =
			hi <= f.maxClip + 1e-4 &&
			sh <= f.maxClip + 1e-4 &&
			rangeMatches(f.focus, fs[i] / 100) &&
			rangeMatches(f.exposure, es[i] / 100) &&
			rangeMatches(f.motion, ms[i] / 100) &&
			rangeMatches(f.shake, ss[i] / 100) &&
			rangeMatches(f.highlights, hi) &&
			rangeMatches(f.shadows, sh) &&
			artOk &&
			anOk &&
			digOk;
		if (ok) hits++;
		matchedBuckets.push(ok);
	}
	const matchRatio = covered > 0 ? hits / covered : 0;
	return {
		matchedBuckets,
		matchRatio,
		matchedSeconds: (hits / n) * sum.duration_s,
		hasMetrics: true
	};
}

/** Builds a Cutdown-style OpenTimelineIO (.otio) selects timeline for a single clip's matched moments. */
export function buildSelectsOtio(
	fileName: string,
	contentId: string,
	fps: number,
	durationS: number,
	moments: SelectMoment[],
	lensLabel: string
): string {
	const rate = fps > 1 ? Math.round(fps * 1000) / 1000 : 25;
	const stem = fileName.replace(/\.[^.]+$/, '');
	const hex = contentId.replace(/^b3-/, '').slice(0, 16).toLowerCase();
	const proxyName = `${stem}__vl-${hex}.mov`;
	const rt = (frames: number) => ({
		OTIO_SCHEMA: 'RationalTime.1',
		rate,
		value: Math.round(frames)
	});
	const totalFrames = Math.max(1, Math.round(durationS * rate));
	const children = moments.map((m, idx) => {
		const startFrame = Math.round(m.paddedStartS * rate);
		const durFrames = Math.max(1, Math.round((m.paddedEndS - m.paddedStartS) * rate));
		const markerOffset = Math.max(0, Math.round((m.startS - m.paddedStartS) * rate));
		const markerDur = Math.max(1, Math.round((m.endS - m.startS) * rate));
		const note = `Focus ${Math.round(m.meanFocus * 100)}% · Exp ${Math.round(m.meanExposure * 100)}% · Motion ${Math.round(m.meanMotion * 100)}% · Peak shake ${Math.round(m.maxShake * 100)}%${m.hasImpact ? ' · IMPACT' : ''}`;
		return {
			OTIO_SCHEMA: 'Clip.2',
			name: `${stem} [select ${idx + 1}]`,
			source_range: {
				OTIO_SCHEMA: 'TimeRange.1',
				start_time: rt(startFrame),
				duration: rt(durFrames)
			},
			media_references: {
				DEFAULT_MEDIA: {
					OTIO_SCHEMA: 'ExternalReference.1',
					target_url: proxyName,
					available_range: {
						OTIO_SCHEMA: 'TimeRange.1',
						start_time: rt(0),
						duration: rt(totalFrames)
					}
				}
			},
			active_media_reference_key: 'DEFAULT_MEDIA',
			effects: [],
			markers: [
				{
					OTIO_SCHEMA: 'Marker.2',
					name: `${lensLabel} #${idx + 1}`,
					color: m.hasImpact ? 'RED' : 'GREEN',
					marked_range: {
						OTIO_SCHEMA: 'TimeRange.1',
						start_time: rt(startFrame + markerOffset),
						duration: rt(markerDur)
					},
					metadata: { tapelib_note: note }
				}
			],
			metadata: {
				tapelib: {
					content: contentId,
					lens: lensLabel,
					focus: m.meanFocus,
					exposure: m.meanExposure,
					motion: m.meanMotion,
					max_shake: m.maxShake,
					has_impact: m.hasImpact
				}
			}
		};
	});

	const doc = {
		OTIO_SCHEMA: 'Timeline.1',
		name: `${stem} — ${lensLabel} selects`,
		tracks: {
			OTIO_SCHEMA: 'Stack.1',
			children: [
				{
					OTIO_SCHEMA: 'Track.1',
					name: 'Selects V1',
					kind: 'Video',
					children
				}
			]
		}
	};
	return JSON.stringify(doc, null, 2);
}
