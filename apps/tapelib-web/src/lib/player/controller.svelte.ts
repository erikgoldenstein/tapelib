// Reactive Svelte 5 player state & control module.
// Cleanly decouples playback, ABR, live seeking, buffered ranges, speed/shuttle, volume,
// fullscreen, PiP, and keyboard shortcuts from UI presentation.

import { proxyUrl, streamUrl } from '#lib/api.ts';
import { AbrController } from './abr.ts';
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

export class PlayerController {
	config: PlayerConfig;
	video = $state<HTMLVideoElement | undefined>(undefined);
	container = $state<HTMLElement | undefined>(undefined);

	// Source & dynamic quality
	choice = $state<QualityChoice>({ kind: 'auto' });
	activeLiveTier = $state<LiveQualityTier>('720p');
	liveStart = $state(0);
	private reloadNonce = $state(0);
	private abr = new AbrController();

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
		this.config = cfg;
		if (cfg.durationS && cfg.durationS > 0) {
			this.duration = cfg.durationS;
		}
		if (changedContent) {
			this.liveStart = 0;
			this.currentTime = 0;
			this.buffered = [];
			this.bufferAheadS = 0;
			this.error = '';
			this.playing = false;
			this.initSource(cfg);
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
			if (typeof document !== 'undefined') {
				document.removeEventListener('fullscreenchange', onFs);
			}
		};
	}

	get isLive(): boolean {
		return this.choice.kind !== 'proxy';
	}

	get isAutoAbr(): boolean {
		return this.choice.kind === 'auto';
	}

	get src(): string {
		if (!this.config.contentId) return '';
		if (this.choice.kind === 'proxy') {
			return proxyUrl(this.config.contentId, this.choice.recipe);
		}
		if (!this.config.streamable) return '';
		const tier: LiveQualityTier =
			this.choice.kind === 'auto' ? this.activeLiveTier : this.choice.tier;
		const base = streamUrl(this.config.contentId, tier, this.liveStart);
		return this.reloadNonce > 0 ? `${base}&_r=${this.reloadNonce}` : base;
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
				description: 'Automatically adjusts quality if buffering occurs',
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

	selectQuality(next: QualityChoice): void {
		const resumeAt = this.currentTime;
		const wasPlaying = this.playing;
		this.error = '';
		this.choice = next;
		this.abr.resetTelemetry();

		if (next.kind === 'proxy') {
			this.liveStart = 0;
			this.buffering = false;
			this.wantAutoPlay = wasPlaying;
			this.showOsd('Proxy');
			queueMicrotask(() => {
				if (this.video) {
					this.video.currentTime = resumeAt;
					this.video.playbackRate = this.playbackRate;
					if (wasPlaying) this.video.play().catch(() => {});
				}
			});
		} else {
			this.liveStart = Math.max(0, resumeAt);
			this.currentTime = this.liveStart;
			this.buffered = [];
			this.bufferAheadS = 0;
			this.buffering = true;
			this.wantAutoPlay = true;
			this.reloadNonce++;
			this.showOsd(
				next.kind === 'auto'
					? `Auto · ${QUALITY_LABELS[this.activeLiveTier]}`
					: QUALITY_LABELS[next.tier]
			);
		}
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

		if (!this.isLive && this.video) {
			this.video.currentTime = target;
			this.currentTime = target;
			return;
		}

		// If the requested time is already inside our live buffered window, seek locally without
		// restarting the server transcode!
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

		// Otherwise restart the live stream cleanly at `start=<target>`.
		this.liveStart = target;
		this.currentTime = target;
		this.buffered = [];
		this.bufferAheadS = 0;
		this.buffering = true;
		this.wantAutoPlay = true;
		this.abr.resetTelemetry();
		this.reloadNonce++;
	}

	skip(deltaS: number): void {
		this.seekTo(this.currentTime + deltaS);
		this.showOsd(deltaS > 0 ? `+${deltaS}s` : `${deltaS}s`);
	}

	stepFrame(dir: 1 | -1): void {
		if (this.isLive) {
			this.skip(dir * 2);
			return;
		}
		const v = this.video;
		if (!v) return;
		v.pause();
		const step = 1 / Math.max(1, this.config.fps);
		v.currentTime = Math.max(0, v.currentTime + dir * step);
		this.currentTime = v.currentTime;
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
		if (!this.isLive && Number.isFinite(v.duration) && v.duration > 0) {
			this.duration = v.duration;
		} else if (!this.duration && Number.isFinite(v.duration) && v.duration > 0) {
			this.duration = this.liveStart + v.duration;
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
		if (this.isAutoAbr) {
			const sw = this.abr.onWaiting();
			if (sw) this.applyAbrSwitch(sw.tier, sw.reason);
		}
	}

	onTimeUpdate(): void {
		const v = this.video;
		if (!v) return;
		this.currentTime = this.isLive ? this.liveStart + v.currentTime : v.currentTime;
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
		if (this.isAutoAbr) {
			const sw = this.abr.onError();
			if (sw) {
				this.applyAbrSwitch(sw.tier, sw.reason);
				return;
			}
		}
		this.error = 'Playback failed for this stream preset. Try a lower quality preset (e.g. 720p or 480p).';
	}

	private syncBuffered(): void {
		const v = this.video;
		if (!v) return;
		const ranges: BufferedRange[] = [];
		const offset = this.isLive ? this.liveStart : 0;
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
		if (!this.isAutoAbr) return;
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
