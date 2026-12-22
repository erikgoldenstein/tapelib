// Modular HLS transport bridge supporting:
// 1. Native Apple AVFoundation HLS on iOS Safari / macOS Safari (zero overhead, AirPlay/PiP).
// 2. MSE HLS via dynamically-imported `hls.js` on Chromium / Firefox / Edge.

import type Hls from 'hls.js';
import type { LiveQualityTier } from './types.ts';

export type HlsCallbacks = {
	onReady: () => void;
	onLevelSwitched: (tier: LiveQualityTier) => void;
	onFatalError: (detail: string) => void;
};

/**
 * Returns true on Apple Safari / iOS WebKit where native `<video src="...m3u8">` HLS is preferred
 * over MSE (`MediaSource` is absent on iPhone Safari, and AVFoundation native HLS supports
 * scrubbing, AirPlay, hardware decode, and lock-screen controls natively).
 *
 * Note: Chromium sometimes returns `"maybe"` for `canPlayType('application/vnd.apple.mpegurl')`
 * even though desktop Chrome cannot play `.m3u8` natively, so we explicitly verify Apple WebKit.
 */
export function isAppleNativeHls(video: HTMLVideoElement): boolean {
	if (!video.canPlayType('application/vnd.apple.mpegurl')) return false;
	if (typeof navigator === 'undefined') return false;
	const ua = navigator.userAgent;
	const vendor = navigator.vendor ?? '';
	return (
		vendor.includes('Apple') ||
		/iPhone|iPad|iPod/.test(ua) ||
		(ua.includes('Safari') && !ua.includes('Chrome') && !ua.includes('Chromium'))
	);
}

function tierFromLevel(level: { url?: string | string[]; attrs?: Record<string, string>; height?: number }): LiveQualityTier {
	const name = level.attrs?.NAME;
	if (name === 'remux' || name === '1080p' || name === '720p' || name === '480p' || name === '360p') {
		return name;
	}
	const urlStr = Array.isArray(level.url) ? (level.url[0] ?? '') : (level.url ?? '');
	const m = /[?&]quality=(remux|1080p|720p|480p|360p)\b/.exec(urlStr);
	if (m) return m[1] as LiveQualityTier;
	const h = level.height ?? 720;
	if (h >= 1000) return '1080p';
	if (h >= 640) return '720p';
	if (h >= 420) return '480p';
	return '360p';
}

export class HlsBridge {
	private hls: Hls | null = null;
	private tierToLevel = new Map<LiveQualityTier, number>();
	private desiredQuality: 'auto' | LiveQualityTier = 'auto';
	private mediaRecoveries = 0;
	private networkRecoveries = 0;
	private destroyed = false;
	private attachGen = 0;

	async attach(
		video: HTMLVideoElement,
		masterUrl: string,
		initialQuality: 'auto' | LiveQualityTier,
		startPosition: number,
		cb: HlsCallbacks
	): Promise<boolean> {
		this.destroy();
		this.destroyed = false;
		const gen = ++this.attachGen;
		this.desiredQuality = initialQuality;
		this.mediaRecoveries = 0;
		this.networkRecoveries = 0;

		const mod = await import('hls.js');
		const HlsCtor = mod.default;
		if (this.destroyed || gen !== this.attachGen || !HlsCtor.isSupported()) {
			return false;
		}

		const hls = new HlsCtor({
			enableWorker: true,
			startPosition: startPosition > 0.1 ? startPosition : -1,
			maxBufferLength: 24,
			maxMaxBufferLength: 60,
			fragLoadingTimeOut: 30_000,
			manifestLoadingTimeOut: 20_000,
			levelLoadingTimeOut: 20_000,
			fragLoadingMaxRetry: 4,
			fragLoadingRetryDelay: 800
		});
		this.hls = hls;

		hls.on(HlsCtor.Events.MANIFEST_PARSED, (_ev, data) => {
			if (this.destroyed || gen !== this.attachGen) return;
			this.tierToLevel.clear();
			data.levels.forEach((lvl, idx) => {
				const tier = tierFromLevel(lvl as { url?: string | string[]; attrs?: Record<string, string>; height?: number });
				if (!this.tierToLevel.has(tier)) {
					this.tierToLevel.set(tier, idx);
				}
			});
			this.applyQuality();
			cb.onReady();
		});

		hls.on(HlsCtor.Events.LEVEL_SWITCHED, (_ev, data) => {
			if (this.destroyed || gen !== this.attachGen) return;
			const lvl = hls.levels[data.level];
			if (lvl) {
				cb.onLevelSwitched(
					tierFromLevel(lvl as { url?: string | string[]; attrs?: Record<string, string>; height?: number })
				);
			}
		});

		hls.on(HlsCtor.Events.ERROR, (_ev, data) => {
			if (this.destroyed || gen !== this.attachGen || !data.fatal) return;
			if (data.type === HlsCtor.ErrorTypes.MEDIA_ERROR && this.mediaRecoveries < 2) {
				this.mediaRecoveries++;
				hls.recoverMediaError();
				return;
			}
			if (data.type === HlsCtor.ErrorTypes.NETWORK_ERROR && this.networkRecoveries < 2) {
				this.networkRecoveries++;
				hls.startLoad();
				return;
			}
			cb.onFatalError(`${data.type}: ${data.details}`);
		});

		hls.attachMedia(video);
		hls.loadSource(masterUrl);
		return true;
	}

	setQuality(next: 'auto' | LiveQualityTier): void {
		this.desiredQuality = next;
		this.applyQuality();
	}

	private applyQuality(): void {
		if (!this.hls) return;
		if (this.desiredQuality === 'auto') {
			this.hls.currentLevel = -1;
			return;
		}
		const idx = this.tierToLevel.get(this.desiredQuality);
		if (idx !== undefined) {
			this.hls.currentLevel = idx;
		}
	}

	destroy(): void {
		this.destroyed = true;
		this.attachGen++;
		this.tierToLevel.clear();
		if (this.hls) {
			this.hls.destroy();
			this.hls = null;
		}
	}
}
