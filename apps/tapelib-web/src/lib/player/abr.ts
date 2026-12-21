// Dynamic quality (ABR) controller for live fragmented MP4 playback.
// Monitors startup latency, rebuffering stalls, and buffer ahead health to step quality down
// smoothly when the link or CPU struggles and step back up when playback stays smooth.

import { QUALITY_LADDER, type LiveQualityTier } from './types.ts';

export interface AbrSwitch {
	tier: LiveQualityTier;
	reason: string;
}

export class AbrController {
	private ladder: LiveQualityTier[] = ['720p', '480p', '360p'];
	private maxAutoIndex = 0;
	private currentIndex = 0;

	private stallTimestamps: number[] = [];
	private waitStartedAt: number | null = null;
	private smoothSince: number | null = null;
	private lastSwitchAt = 0;

	private static readonly STALL_WINDOW_MS = 12_000;
	private static readonly MAX_WAIT_BEFORE_STEPDOWN_MS = 3_800;
	private static readonly SWITCH_COOLDOWN_MS = 8_000;
	private static readonly SMOOTH_BEFORE_STEPUP_MS = 22_000;
	private static readonly HEALTHY_BUFFER_S = 5.0;

	configure(availablePresets: string[], preferRemux: boolean): LiveQualityTier {
		const set = new Set(availablePresets);
		const ladder = QUALITY_LADDER.filter((t) => set.has(t));
		this.ladder = ladder.length ? ladder : ['720p', '480p', '360p'];

		// Start at remux when preferred & available, otherwise 720p (or highest available).
		const preferred: LiveQualityTier =
			preferRemux && this.ladder.includes('remux')
				? 'remux'
				: this.ladder.includes('720p')
					? '720p'
					: this.ladder[0];
		const idx = Math.max(0, this.ladder.indexOf(preferred));
		this.maxAutoIndex = idx;
		this.currentIndex = idx;
		this.resetTelemetry();
		return this.currentTier;
	}

	get currentTier(): LiveQualityTier {
		return this.ladder[this.currentIndex] ?? '720p';
	}

	resetTelemetry(): void {
		this.stallTimestamps = [];
		this.waitStartedAt = null;
		this.smoothSince = null;
	}

	onWaiting(now = Date.now()): AbrSwitch | null {
		if (this.waitStartedAt === null) {
			this.waitStartedAt = now;
		}
		this.smoothSince = null;
		this.stallTimestamps = this.stallTimestamps.filter(
			(t) => now - t < AbrController.STALL_WINDOW_MS
		);
		this.stallTimestamps.push(now);

		if (this.stallTimestamps.length >= 2) {
			return this.stepDown(now, 'repeated rebuffering');
		}
		return null;
	}

	/** Periodic tick (e.g. every 1s) to detect prolonged buffering stalls or healthy step-up. */
	onTick(bufferAheadS: number, playing: boolean, now = Date.now()): AbrSwitch | null {
		if (this.waitStartedAt !== null) {
			if (now - this.waitStartedAt >= AbrController.MAX_WAIT_BEFORE_STEPDOWN_MS) {
				return this.stepDown(now, 'slow buffering');
			}
			return null;
		}
		if (!playing) return null;

		if (bufferAheadS >= AbrController.HEALTHY_BUFFER_S) {
			if (this.smoothSince === null) {
				this.smoothSince = now;
			} else if (now - this.smoothSince >= AbrController.SMOOTH_BEFORE_STEPUP_MS) {
				return this.stepUp(now, 'steady buffer');
			}
		} else {
			this.smoothSince = null;
		}
		return null;
	}

	onPlaying(now = Date.now()): void {
		this.waitStartedAt = null;
		if (this.smoothSince === null) {
			this.smoothSince = now;
		}
	}

	onError(now = Date.now()): AbrSwitch | null {
		return this.stepDown(now, 'stream error fallback', true);
	}

	private stepDown(now: number, reason: string, bypassCooldown = false): AbrSwitch | null {
		if (!bypassCooldown && now - this.lastSwitchAt < AbrController.SWITCH_COOLDOWN_MS) {
			return null;
		}
		if (this.currentIndex >= this.ladder.length - 1) return null;
		// From remux, jump straight to 720p if 1080p transcode would be heavier on CPU.
		const nextIdx =
			this.ladder[this.currentIndex] === 'remux' && this.ladder.includes('720p')
				? this.ladder.indexOf('720p')
				: this.currentIndex + 1;
		this.currentIndex = nextIdx;
		this.lastSwitchAt = now;
		this.resetTelemetry();
		return { tier: this.currentTier, reason };
	}

	private stepUp(now: number, reason: string): AbrSwitch | null {
		if (now - this.lastSwitchAt < AbrController.SWITCH_COOLDOWN_MS) return null;
		if (this.currentIndex <= this.maxAutoIndex) return null;
		this.currentIndex -= 1;
		this.lastSwitchAt = now;
		this.resetTelemetry();
		return { tier: this.currentTier, reason };
	}
}
