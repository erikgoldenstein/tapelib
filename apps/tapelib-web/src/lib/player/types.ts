// Core types for the modular tapelib web player.

import type { StreamPreset } from '#lib/api.ts';

export type LiveQualityTier = 'remux' | '1080p' | '720p' | '480p' | '360p';

export type QualityChoice =
	| { kind: 'proxy'; recipe: string }
	| { kind: 'auto' }
	| { kind: 'live'; tier: LiveQualityTier };

export interface QualityOption {
	key: string;
	label: string;
	description: string;
	choice: QualityChoice;
}

export interface BufferedRange {
	start: number;
	end: number;
}

export interface PlayerConfig {
	contentId: string;
	fileName: string;
	posterUrl: string;
	originalUrl: string;
	durationS: number | null;
	fps: number;
	proxyRecipe: string | null;
	streamable: boolean;
	streamPresets: StreamPreset[];
}

export const SPEED_PRESETS = [0.25, 0.5, 0.75, 1, 1.25, 1.5, 2, 3, 4] as const;

export const QUALITY_LADDER: readonly LiveQualityTier[] = [
	'remux',
	'1080p',
	'720p',
	'480p',
	'360p'
];

export const QUALITY_LABELS: Record<LiveQualityTier, string> = {
	remux: 'Remux (Original)',
	'1080p': '1080p',
	'720p': '720p',
	'480p': '480p',
	'360p': '360p'
};
