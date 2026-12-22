// Reactive Svelte 5 player state & control module.
// Cleanly decouples playback, VOD HLS (native Apple Safari + hls.js MSE), fMP4 fallback,
// ABR, seeking, buffered ranges, speed/shuttle, volume, fullscreen, PiP, and keyboard shortcuts
// from UI presentation.

import { hlsMasterUrl, hlsMediaUrl, proxyUrl, streamUrl } from '#lib/api.ts';
import { AbrController } from './abr.ts';
import { HlsBridge, isAppleNativeHls } from './hls.ts';
import {
	QUALITY_LABELS,
	SPEED_PRESETS,
	type BufferedRange,
	type LiveQualityTier,
	type PlayerConfig,
	type QualityChoice,
	type QualityOption
} from './types.ts';

const STORAGE_VOL = 'tapelib.player.volume';
const STORAGE_MUTED = 'tapelib.player.muted';

type TransportMode = 'proxy' | 'hls-native' | 'hls-js' | 'fmp4';

export class PlayerController {
	config: PlayerConfig;
	video = $state<HTMLVideoElement | undefined>(undefined);
	container = $state<HTMLElement | undefined>(undefined);

	// Source & dynamic quality
	choice = $state<QualityChoice>({ kind: 'auto' });
	activeLiveTier = $state<LiveQualityTier>('720p');
	transportMode = $state<TransportMode>('hls-js');
	liveStart = $state(0);
	private abr = new AbrController();
	private hlsBridge = new HlsBridge();
	private attachedVideo: HTMLVideoElement | null = null;
	private attachedKey = '';
	private hlsContentId = '';
	private hlsDisabledForContent = false;
	private pendingSeekTo: number | null = null;
	private reloadNonce = 0;

	// Playback state
	playing = $state(false);
	buffering = $state(false);
	currentTime = $state(0);
	duration = $state(0);
	buffered = $state<BufferedRange[]>([]);
	bufferAheadS = $state(0);
	playbackRate = $state(1);
	volume = $state(1);
	muted = $state(false);
	fullscreen = $state(false);
	pip = $state(false);
	error = $state('');

	// Transient OSD feedback (e.g. "2×", "Auto → 480p", "Muted")
	osd = $state('');
	private osdTimer: ReturnType<typeof setTimeout> | null = null;
	private tickTimer: ReturnType<typeof setInterval> | null = null;
	private wantAutoPlay = false;

	constructor(cfg: PlayerConfig) {
		this.config = cfg;
		this.duration = cfg.durationS ?? 0;
		this.loadPersistedAudio();
		this.initSource(cfg);
	}

	private loadPersistedAudio(): void {
		if (typeof localStorage === 'undefined') return;
		const v = Number(localStorage.getItem(STORAGE_VOL));
		if (Number.isFinite(v) && v >= 0 && v <= 1) this.volume = v;
		this.muted = localStorage.getItem(STORAGE_MUTED) === '1';
	}

	private persistAudio(): void {
		if (typeof localStorage === 'undefined') return;
		localStorage.setItem(STORAGE_VOL, String(this.volume));
		localStorage.setItem(STORAGE_MUTED, this.muted ? '1' : '0');
	}

	updateConfig(cfg: PlayerConfig): void {
		const changedContent = cfg.contentId !== this.config.contentId;
		const prevDur = this.duration;
		this.config = cfg;
		if (changedContent) {
			this.duration = cfg.durationS && cfg.durationS > 0 ? cfg.durationS : 0;
			this.hlsBridge.destroy();
			this.hlsContentId = '';
			this.hlsDisabledForContent = false;
			this.attachedKey = '';
			this.liveStart = 0;
			this.currentTime = 0;
			this.buffered = [];
			this.bufferAheadS = 0;
			this.error = '';
			this.playing = false;
			this.wantAutoPlay = false;
			this.pendingSeekTo = null;
			this.initSource(cfg);
			this.syncMedia();
			return;
		}
		if (cfg.durationS && cfg.durationS > 0) {
			this.duration = cfg.durationS;
			// If deep inspection resolved duration for an idle clip still on fMP4, promote cleanly to HLS once.
			if (
				prevDur <= 0 &&
				!this.playing &&
				this.currentTime < 0.25 &&
				this.transportMode === 'fmp4' &&
				this.canUseHls()
			) {
				this.syncMedia();
			}
		}
	}

	bindVideo(v: HTMLVideoElement | undefined): void {
		if (v === this.attachedVideo) return;
		this.hlsBridge.destroy();
		this.hlsContentId = '';
		this.attachedKey = '';
		this.attachedVideo = v ?? null;
		if (v) {
			v.volume = this.volume;
			v.muted = this.muted;
			v.playbackRate = this.playbackRate;
			this.syncMedia();
		}
	}

	private initSource(cfg: PlayerConfig): void {
		const presetIds = cfg.streamPresets.map((p) => p.id);
		const autoLabel = cfg.streamPresets.find((p) => p.id === 'auto')?.label ?? '';
		const preferRemux = autoLabel.toLowerCase().includes('remux');
		this.activeLiveTier = this.abr.configure(presetIds, preferRemux);

		if (cfg.proxyRecipe) {
			this.choice = { kind: 'proxy', recipe: cfg.proxyRecipe };
		} else if (cfg.streamable) {
			this.choice = { kind: 'auto' };
		}
	}

	startLifecycle(): () => void {
		this.tickTimer = setInterval(() => this.onAbrTick(), 1000);
		const onFs = () => {
			this.fullscreen = Boolean(typeof document !== 'undefined' && document.fullscreenElement);
		};
		if (typeof document !== 'undefined') {
			document.addEventListener('fullscreenchange', onFs);
		}
		return () => {
			if (this.tickTimer) clearInterval(this.tickTimer);
			if (this.osdTimer) clearTimeout(this.osdTimer);
			this.hlsBridge.destroy();
			this.hlsContentId = '';
			if (typeof document !== 'undefined') {
				document.removeEventListener('fullscreenchange', onFs);
			}
		};
	}

	get hasSource(): boolean {
		return Boolean(this.config.contentId && (this.config.proxyRecipe || this.config.streamable));
	}

	get isLive(): boolean {
		return this.choice.kind !== 'proxy';
	}

	get isAutoAbr(): boolean {
		return this.choice.kind === 'auto';
	}

	get usesFmp4Offset(): boolean {
		return this.transportMode === 'fmp4';
	}

	get activeQualityLabel(): string {
		if (this.choice.kind === 'proxy') return 'Proxy';
		if (this.choice.kind === 'auto') {
			return `Auto · ${QUALITY_LABELS[this.activeLiveTier]}`;
		}
		return QUALITY_LABELS[this.choice.tier];
	}

	get qualityOptions(): QualityOption[] {
		const opts: QualityOption[] = [];
		if (this.config.proxyRecipe) {
			opts.push({
				key: `proxy:${this.config.proxyRecipe}`,
				label: 'Prebuilt Proxy',
				description: `${this.config.proxyRecipe} · instant frame-accurate seeking`,
				choice: { kind: 'proxy', recipe: this.config.proxyRecipe }
			});
		}
		if (this.config.streamable) {
			opts.push({
				key: 'auto',
				label: `Auto (Dynamic · ${QUALITY_LABELS[this.activeLiveTier]})`,
				description: 'Automatically adjusts quality for your connection',
				choice: { kind: 'auto' }
			});
			for (const p of this.config.streamPresets) {
				if (p.id === 'auto') continue;
				const tier = p.id as LiveQualityTier;
				opts.push({
					key: `live:${tier}`,
					label: p.label,
					description: p.description,
					choice: { kind: 'live', tier }
				});
			}
		}
		return opts;
	}

	get activeOptionKey(): string {
		if (this.choice.kind === 'proxy') return `proxy:${this.choice.recipe}`;
		if (this.choice.kind === 'auto') return 'auto';
		return `live:${this.choice.tier}`;
	}

	showOsd(text: string): void {
		this.osd = text;
		if (this.osdTimer) clearTimeout(this.osdTimer);
		this.osdTimer = setTimeout(() => {
			if (this.osd === text) this.osd = '';
		}, 1400);
	}

	private canUseHls(): boolean {
		return (
			this.config.streamable &&
			!this.hlsDisabledForContent &&
			Boolean(this.config.durationS && this.config.durationS > 0)
		);
	}

	/** Synchronizes `<video>` transport (proxy, native Safari HLS, hls.js MSE, or fMP4 fallback). */
	private syncMedia(): void {
		const v = this.attachedVideo;
		const cid = this.config.contentId;
		if (!v || !cid) return;

		if (this.choice.kind === 'proxy') {
			const url = proxyUrl(cid, this.choice.recipe);
			const key = `proxy:${url}`;
			if (this.attachedKey === key) return;
			this.hlsBridge.destroy();
			this.hlsContentId = '';
			this.transportMode = 'proxy';
			this.liveStart = 0;
			this.attachedKey = key;
			v.src = url;
			v.load();
			return;
		}

		if (!this.config.streamable) return;

		// Prefer VOD HLS whenever clip duration is known: works natively on iOS/macOS Safari
		// (where chunked fMP4 fails) and via hls.js MSE on Chromium/Firefox.
		if (this.canUseHls()) {
			if (isAppleNativeHls(v)) {
				const url =
					this.choice.kind === 'auto'
						? hlsMasterUrl(cid)
						: hlsMediaUrl(cid, this.choice.tier);
				const key = `hls-native:${url}:${this.reloadNonce}`;
				if (this.attachedKey === key) return;
				this.hlsBridge.destroy();
				this.hlsContentId = '';
				this.transportMode = 'hls-native';
				this.liveStart = 0;
				this.attachedKey = key;
				v.src = url;
				v.load();
				return;
			}

			// MSE browser path via hls.js: reuse existing Hls instance across quality switches!
			const desired: 'auto' | LiveQualityTier =
				this.choice.kind === 'auto' ? 'auto' : this.choice.tier;
			if (this.transportMode === 'hls-js' && this.hlsContentId === cid) {
				this.hlsBridge.setQuality(desired);
				return;
			}

			this.transportMode = 'hls-js';
			this.liveStart = 0;
			this.hlsContentId = cid;
			const startAt = this.pendingSeekTo ?? this.currentTime;
			this.pendingSeekTo = null;
			const master = hlsMasterUrl(cid);
			this.attachedKey = `hls-js:${master}:${this.reloadNonce}`;
			void this.hlsBridge
				.attach(v, master, desired, startAt, {
					onReady: () => {
						if (this.wantAutoPlay && this.attachedVideo?.paused) {
							this.wantAutoPlay = false;
							this.attachedVideo.play().catch(() => {});
						}
					},
					onLevelSwitched: (tier) => {
						this.activeLiveTier = tier;
					},
					onFatalError: (detail) => {
						this.fallbackToFmp4(detail);
					}
				})
				.then((supported) => {
					if (!supported && this.config.contentId === cid) {
						this.fallbackToFmp4('MSE unavailable');
					}
				});
			return;
		}

		// Direct fragmented MP4 fallback (unknown duration or non-MSE non-Safari browser).
		this.attachFmp4(v, cid);
	}

	private attachFmp4(v: HTMLVideoElement, cid: string): void {
		this.hlsBridge.destroy();
		this.hlsContentId = '';
		this.transportMode = 'fmp4';
		const tier: LiveQualityTier =
			this.choice.kind === 'live' ? this.choice.tier : this.activeLiveTier;
		const base = streamUrl(cid, tier, this.liveStart);
		const url = this.reloadNonce > 0 ? `${base}&_r=${this.reloadNonce}` : base;
		const key = `fmp4:${url}`;
		if (this.attachedKey === key) return;
		this.attachedKey = key;
		v.src = url;
		v.load();
	}

	private fallbackToFmp4(reason: string): void {
		const v = this.attachedVideo;
		const cid = this.config.contentId;
		if (!v || !cid) return;
		this.hlsDisabledForContent = true;
		this.hlsBridge.destroy();
		this.hlsContentId = '';
		this.liveStart = Math.max(0, this.currentTime);
		this.reloadNonce++;
		this.showOsd(`Direct stream (${reason})`);
		this.attachFmp4(v, cid);
	}

	selectQuality(next: QualityChoice): void {
		const resumeAt = this.currentTime;
		const wasPlaying = this.playing;
		this.error = '';
		this.choice = next;
		this.abr.resetTelemetry();

		if (next.kind === 'proxy') {
			this.pendingSeekTo = resumeAt;
			this.buffering = false;
			this.wantAutoPlay = wasPlaying;
			this.showOsd('Proxy');
			this.syncMedia();
			return;
		}

		// Seamless in-place switch when hls.js is already attached to this clip.
		if (this.transportMode === 'hls-js' && this.hlsContentId === this.config.contentId) {
			this.hlsBridge.setQuality(next.kind === 'auto' ? 'auto' : next.tier);
			this.showOsd(
				next.kind === 'auto'
					? `Auto · ${QUALITY_LABELS[this.activeLiveTier]}`
					: QUALITY_LABELS[next.tier]
			);
			return;
		}

		// Native Safari HLS or fMP4 reload at current position.
		this.pendingSeekTo = resumeAt;
		this.liveStart = this.usesFmp4Offset ? Math.max(0, resumeAt) : 0;
		this.currentTime = resumeAt;
		this.buffered = [];
		this.bufferAheadS = 0;
		this.buffering = true;
		this.wantAutoPlay = wasPlaying;
		this.reloadNonce++;
		this.showOsd(
			next.kind === 'auto'
				? `Auto · ${QUALITY_LABELS[this.activeLiveTier]}`
				: QUALITY_LABELS[next.tier]
		);
		this.syncMedia();
	}

	togglePlay(): void {
		const v = this.video;
		if (!v) return;
		if (v.paused) {
			v.playbackRate = this.playbackRate;
			v.play().catch(() => {});
		} else {
			v.pause();
		}
	}

	seekTo(seconds: number): void {
		const max = this.duration > 0 ? Math.max(0, this.duration - 0.25) : seconds;
		const target = Math.max(0, Math.min(max, seconds));
		this.error = '';

		// Proxy, native Safari HLS, and hls.js all support native seeking to clip timestamps!
		if (!this.usesFmp4Offset && this.video) {
			this.video.currentTime = target;
			this.currentTime = target;
			return;
		}

		// Direct fMP4 fallback: seek locally if inside buffered window, otherwise restart at `start`.
		const localTarget = target - this.liveStart;
		if (this.video && localTarget >= 0) {
			const b = this.video.buffered;
			for (let i = 0; i < b.length; i++) {
				if (localTarget >= b.start(i) && localTarget <= b.end(i)) {
					this.video.currentTime = localTarget;
					this.currentTime = target;
					return;
				}
			}
		}

		this.liveStart = target;
		this.currentTime = target;
		this.buffered = [];
		this.bufferAheadS = 0;
		this.buffering = true;
		this.wantAutoPlay = true;
		this.abr.resetTelemetry();
		this.reloadNonce++;
		this.syncMedia();
	}

	skip(deltaS: number): void {
		this.seekTo(this.currentTime + deltaS);
		this.showOsd(deltaS > 0 ? `+${deltaS}s` : `${deltaS}s`);
	}

	stepFrame(dir: 1 | -1): void {
		if (this.usesFmp4Offset) {
			this.skip(dir * 2);
			return;
		}
		const v = this.video;
		if (!v) return;
		v.pause();
		const step = 1 / Math.max(1, this.config.fps);
		const next = Math.max(0, v.currentTime + dir * step);
		v.currentTime = next;
		this.currentTime = next;
	}

	setSpeed(rate: number): void {
		const clamped = Math.max(0.25, Math.min(8, rate));
		this.playbackRate = clamped;
		if (this.video) this.video.playbackRate = clamped;
		this.showOsd(`${clamped}×`);
	}

	cycleSpeed(dir: 1 | -1): void {
		const idx = SPEED_PRESETS.findIndex((s) => Math.abs(s - this.playbackRate) < 0.01);
		const base = idx === -1 ? SPEED_PRESETS.indexOf(1) : idx;
		const next = SPEED_PRESETS[Math.max(0, Math.min(SPEED_PRESETS.length - 1, base + dir))];
		this.setSpeed(next);
	}

	setVolume(vol: number): void {
		this.volume = Math.max(0, Math.min(1, vol));
		if (this.volume > 0 && this.muted) this.muted = false;
		if (this.video) {
			this.video.volume = this.volume;
			this.video.muted = this.muted;
		}
		this.persistAudio();
	}

	toggleMute(): void {
		this.muted = !this.muted;
		if (this.video) this.video.muted = this.muted;
		this.persistAudio();
		this.showOsd(this.muted ? 'Muted' : `Volume ${Math.round(this.volume * 100)}%`);
	}

	async toggleFullscreen(): Promise<void> {
		if (typeof document === 'undefined') return;
		try {
			if (document.fullscreenElement) {
				await document.exitFullscreen();
			} else if (this.container) {
				await this.container.requestFullscreen();
			}
		} catch {
			// Fullscreen rejected by browser policy.
		}
	}

	async togglePip(): Promise<void> {
		const v = this.video;
		if (!v || typeof document === 'undefined' || !('pictureInPictureEnabled' in document)) {
			return;
		}
		try {
			if (document.pictureInPictureElement) {
				await document.exitPictureInPicture();
				this.pip = false;
			} else {
				await v.requestPictureInPicture();
				this.pip = true;
			}
		} catch {
			// PiP unavailable.
		}
	}

	// ---- Video element event hooks ----

	onLoadStart(): void {
		if (this.isLive) this.buffering = true;
	}

	onLoadedMetadata(): void {
		const v = this.video;
		if (!v) return;
		v.volume = this.volume;
		v.muted = this.muted;
		v.playbackRate = this.playbackRate;
		if (!this.usesFmp4Offset && Number.isFinite(v.duration) && v.duration > 0) {
			this.duration = v.duration;
		} else if (!this.duration && Number.isFinite(v.duration) && v.duration > 0) {
			this.duration = this.liveStart + v.duration;
		}
		if (this.pendingSeekTo !== null && !this.usesFmp4Offset) {
			const target = this.pendingSeekTo;
			this.pendingSeekTo = null;
			if (target > 0.1) {
				v.currentTime = target;
				this.currentTime = target;
			}
		}
		this.syncBuffered();
		if (this.wantAutoPlay) {
			this.wantAutoPlay = false;
			v.play().catch(() => {});
		}
	}

	onCanPlay(): void {
		this.buffering = false;
		if (this.wantAutoPlay && this.video?.paused) {
			this.wantAutoPlay = false;
			this.video.play().catch(() => {});
		}
	}

	onPlay(): void {
		this.playing = true;
		if (this.video) this.video.playbackRate = this.playbackRate;
	}

	onPlaying(): void {
		this.playing = true;
		this.buffering = false;
		this.error = '';
		this.abr.onPlaying();
	}

	onPause(): void {
		this.playing = false;
	}

	onWaiting(): void {
		this.buffering = true;
		if (this.usesFmp4Offset && this.isAutoAbr) {
			const sw = this.abr.onWaiting();
			if (sw) this.applyAbrSwitch(sw.tier, sw.reason);
		}
	}

	onTimeUpdate(): void {
		const v = this.video;
		if (!v) return;
		this.currentTime = this.usesFmp4Offset ? this.liveStart + v.currentTime : v.currentTime;
		this.syncBuffered();
	}

	onProgress(): void {
		this.syncBuffered();
	}

	onEnded(): void {
		this.playing = false;
		this.buffering = false;
	}

	onError(): void {
		this.buffering = false;
		if (this.choice.kind === 'proxy' && this.config.streamable) {
			this.selectQuality({ kind: 'auto' });
			return;
		}
		if (this.usesFmp4Offset && this.isAutoAbr) {
			const sw = this.abr.onError();
			if (sw) {
				this.applyAbrSwitch(sw.tier, sw.reason);
				return;
			}
		}
		const err = this.video?.error;
		const detail = err ? ` (code ${err.code}${err.message ? `: ${err.message}` : ''})` : '';
		this.error = `Playback failed for this stream preset${detail}. Try a lower quality preset (e.g. 720p or 480p).`;
	}

	private syncBuffered(): void {
		const v = this.video;
		if (!v) return;
		const ranges: BufferedRange[] = [];
		const offset = this.usesFmp4Offset ? this.liveStart : 0;
		const curLocal = v.currentTime;
		let ahead = 0;
		for (let i = 0; i < v.buffered.length; i++) {
			const s = v.buffered.start(i);
			const e = v.buffered.end(i);
			ranges.push({ start: offset + s, end: offset + e });
			if (curLocal >= s - 0.25 && curLocal <= e) {
				ahead = Math.max(ahead, e - curLocal);
			}
		}
		this.buffered = ranges;
		this.bufferAheadS = ahead;
	}

	private onAbrTick(): void {
		if (!this.usesFmp4Offset || !this.isAutoAbr) return;
		const sw = this.abr.onTick(this.bufferAheadS, this.playing);
		if (sw) this.applyAbrSwitch(sw.tier, sw.reason);
	}

	private applyAbrSwitch(tier: LiveQualityTier, reason: string): void {
		this.activeLiveTier = tier;
		this.liveStart = Math.max(0, this.currentTime);
		this.buffered = [];
		this.bufferAheadS = 0;
		this.buffering = true;
		this.wantAutoPlay = true;
		this.reloadNonce++;
		this.showOsd(`Auto → ${QUALITY_LABELS[tier]} (${reason})`);
		this.syncMedia();
	}

	handleKeyDown(e: KeyboardEvent): void {
		const tag = (e.target as HTMLElement | null)?.tagName;
		if (tag && ['INPUT', 'SELECT', 'TEXTAREA', 'BUTTON'].includes(tag)) return;
		if (e.metaKey || e.ctrlKey || e.altKey) return;

		switch (e.key) {
			case ' ':
			case 'k':
				e.preventDefault();
				this.togglePlay();
				break;
			case 'j':
				e.preventDefault();
				this.skip(-5);
				break;
			case 'l':
				e.preventDefault();
				if (!this.playing) {
					this.setSpeed(1);
					this.togglePlay();
				} else {
					const next = this.playbackRate < 1 ? 1 : Math.min(this.playbackRate * 2, 4);
					this.setSpeed(next);
				}
				break;
			case 'ArrowLeft':
				e.preventDefault();
				this.stepFrame(-1);
				break;
			case 'ArrowRight':
				e.preventDefault();
				this.stepFrame(1);
				break;
			case 'ArrowUp':
				e.preventDefault();
				this.setVolume(this.volume + 0.1);
				this.showOsd(`Volume ${Math.round(this.volume * 100)}%`);
				break;
			case 'ArrowDown':
				e.preventDefault();
				this.setVolume(this.volume - 0.1);
				this.showOsd(`Volume ${Math.round(this.volume * 100)}%`);
				break;
			case 'm':
			case 'M':
				e.preventDefault();
				this.toggleMute();
				break;
			case 'f':
			case 'F':
				e.preventDefault();
				void this.toggleFullscreen();
				break;
			case '>':
				e.preventDefault();
				this.cycleSpeed(1);
				break;
			case '<':
				e.preventDefault();
				this.cycleSpeed(-1);
				break;
			default:
				if (e.key >= '0' && e.key <= '9' && this.duration > 0) {
					e.preventDefault();
					const pct = Number(e.key) / 10;
					this.seekTo(this.duration * pct);
					this.showOsd(`${Math.round(pct * 100)}%`);
				}
				break;
		}
	}
}
