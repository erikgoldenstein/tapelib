// Browser verified ingest client: runs the exact tapelib v1 ingest protocol
// (begin -> scanned -> offer -> chunked resumable upload -> staged -> second-read verify -> seal)
// with progress, pause/resume, retry and cancel.

import { ApiError, type UploadCardInference } from './api.ts';
import type { components } from './api.gen.ts';
import { hashFile, type FileDigests } from './hash.ts';

type S = components['schemas'];
export type Sealed = S['Sealed'];

const UPLOAD_CHUNK_BYTES = 8 * 1024 * 1024;
const enc = new TextEncoder();

/** Serialize JSON preserving exact 64-bit / 128-bit BigInt integers (xxh64, mtime_ns). */
export function jsonWithU64(value: unknown): string {
	return JSON.stringify(value, (_k, v) =>
		typeof v === 'bigint' ? `__TAPELIB_INT__${v.toString()}__` : v
	).replace(/"__TAPELIB_INT__(-?\d+)__"/g, '$1');
}

export interface SelectedFile {
	path: string;
	pathBytes: number[];
	file: File;
}

export type FilePhase =
	| 'queued'
	| 'hashing'
	| 'hashed'
	| 'already-archived'
	| 'uploading'
	| 'uploaded'
	| 'verifying'
	| 'verified'
	| 'error';

export interface FileProgress {
	path: string;
	size: number;
	phase: FilePhase;
	uploaded: number;
	cid?: string;
	error?: string;
}

export type IngestPhase =
	| 'idle'
	| 'hashing'
	| 'opening'
	| 'uploading'
	| 'verifying'
	| 'sealing'
	| 'paused'
	| 'done'
	| 'failed'
	| 'cancelled';

export interface IngestProgress {
	phase: IngestPhase;
	ingestId: string | null;
	totalFiles: number;
	totalBytes: number;
	hashedBytes: number;
	uploadTotalBytes: number;
	uploadedBytes: number;
	verifiedBytes: number;
	alreadyArchivedFiles: number;
	toUploadFiles: number;
	currentFile: string;
	files: FileProgress[];
	error: string;
	sealed: Sealed | null;
	cardInference: UploadCardInference | null;
}

export function normalizePath(raw: string): string | null {
	const parts = raw
		.replaceAll('\\', '/')
		.split('/')
		.filter((c) => c.length > 0 && c !== '.' && c !== '..');
	return parts.length ? parts.join('/') : null;
}

export function collectFromFiles(fileList: FileList | File[]): SelectedFile[] {
	const seen = new Set<string>();
	const out: SelectedFile[] = [];
	for (const file of Array.from(fileList)) {
		const raw = (file as File & { webkitRelativePath?: string }).webkitRelativePath || file.name;
		const path = normalizePath(raw);
		if (!path || seen.has(path)) continue;
		seen.add(path);
		out.push({ path, pathBytes: Array.from(enc.encode(path)), file });
	}
	return sortSelected(out);
}

async function readEntry(
	entry: FileSystemEntry,
	prefix: string,
	out: SelectedFile[],
	seen: Set<string>
): Promise<void> {
	const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
	if (entry.isFile) {
		const file = await new Promise<File>((resolve, reject) =>
			(entry as FileSystemFileEntry).file(resolve, reject)
		);
		const path = normalizePath(rel);
		if (path && !seen.has(path)) {
			seen.add(path);
			out.push({ path, pathBytes: Array.from(enc.encode(path)), file });
		}
		return;
	}
	if (entry.isDirectory) {
		const reader = (entry as FileSystemDirectoryEntry).createReader();
		for (;;) {
			const batch = await new Promise<FileSystemEntry[]>((resolve, reject) =>
				reader.readEntries(resolve, reject)
			);
			if (!batch.length) break;
			for (const child of batch) {
				await readEntry(child, rel, out, seen);
			}
		}
	}
}

export async function collectFromDataTransfer(dt: DataTransfer): Promise<SelectedFile[]> {
	const items = Array.from(dt.items ?? []);
	const entries = items
		.map((i) => i.webkitGetAsEntry?.() ?? null)
		.filter((e): e is FileSystemEntry => e !== null);
	if (entries.length) {
		const out: SelectedFile[] = [];
		const seen = new Set<string>();
		for (const e of entries) await readEntry(e, '', out, seen);
		return sortSelected(out);
	}
	return collectFromFiles(dt.files);
}

function cmpBytes(a: number[], b: number[]): number {
	const n = Math.min(a.length, b.length);
	for (let i = 0; i < n; i++) {
		if (a[i] !== b[i]) return a[i] - b[i];
	}
	return a.length - b.length;
}

function sortSelected(items: SelectedFile[]): SelectedFile[] {
	return items.sort((a, b) => cmpBytes(a.pathBytes, b.pathBytes));
}

export function mergeSelected(existing: SelectedFile[], added: SelectedFile[]): SelectedFile[] {
	const map = new Map<string, SelectedFile>();
	for (const x of existing) map.set(x.path, x);
	for (const x of added) if (!map.has(x.path)) map.set(x.path, x);
	return sortSelected(Array.from(map.values()));
}

export function inferLabel(items: SelectedFile[]): string {
	if (!items.length) return '';
	const roots = new Set(items.map((x) => (x.path.includes('/') ? x.path.split('/')[0] : '')));
	if (roots.size === 1) {
		const [only] = roots;
		if (only) return only;
	}
	return '';
}

function countDirs(items: SelectedFile[]): number {
	const dirs = new Set<string>();
	for (const { path } of items) {
		const parts = path.split('/');
		for (let i = 1; i < parts.length; i++) {
			dirs.add(parts.slice(0, i).join('/'));
		}
	}
	return dirs.size;
}

function findCollisions(items: SelectedFile[]): number[][][] {
	const by = new Map<string, number[][]>();
	for (const { path, pathBytes } of items) {
		const key = path.toLowerCase();
		const list = by.get(key) ?? [];
		list.push(pathBytes);
		by.set(key, list);
	}
	return Array.from(by.values()).filter((v) => v.length > 1);
}

class PauseSignal extends Error {
	constructor() {
		super('paused');
	}
}
class CancelSignal extends Error {
	constructor() {
		super('cancelled');
	}
}

interface RawOffered {
	path: number[];
	size: number;
	mtime_ns: bigint | null;
	digests: { id: string; xxh64: bigint } | null;
	error: string | null;
}

interface ExtendedApiError extends ApiError {
	have?: number;
}

async function apiJson<T>(
	url: string,
	init: { method?: string; body?: string | Blob; contentType?: string; signal?: AbortSignal } = {}
): Promise<T> {
	const headers: Record<string, string> = {};
	if (init.contentType) headers['content-type'] = init.contentType;
	const res = await fetch(url, {
		method: init.method ?? 'GET',
		headers,
		body: init.body,
		signal: init.signal
	});
	if (res.ok) {
		return (await res.json()) as T;
	}
	let errBody: Partial<S['ApiError']> = {};
	try {
		errBody = (await res.json()) as Partial<S['ApiError']>;
	} catch {
		// Non-JSON error (e.g. proxy 502)
	}
	const err: ExtendedApiError = new ApiError(
		res.status,
		errBody.code ?? 'error',
		errBody.message ?? `${res.status} ${res.statusText}`
	);
	if (typeof errBody.have === 'number') err.have = errBody.have;
	throw err;
}

export class BrowserIngest {
	private items: SelectedFile[];
	private label: string;
	private onUpdate: (p: IngestProgress) => void;

	private paused = false;
	private cancelled = false;
	private abort: AbortController | null = null;

	// Persistent progress across pause/resume and retry.
	private digests = new Map<string, FileDigests>();
	private readErrors = new Map<string, string>();
	private offered: RawOffered[] | null = null;
	private ingestId: string | null = null;
	private scanned = false;
	private missingCids: string[] | null = null;
	private uploadedCids = new Set<string>();
	private staged = false;
	private reread = new Map<string, string>();
	private verified = false;
	private sealed: Sealed | null = null;

	private state: IngestProgress;

	constructor(items: SelectedFile[], label: string, onUpdate: (p: IngestProgress) => void) {
		this.items = sortSelected([...items]);
		this.label = label.trim();
		this.onUpdate = onUpdate;
		this.state = {
			phase: 'idle',
			ingestId: null,
			totalFiles: this.items.length,
			totalBytes: this.items.reduce((n, x) => n + x.file.size, 0),
			hashedBytes: 0,
			uploadTotalBytes: 0,
			uploadedBytes: 0,
			verifiedBytes: 0,
			alreadyArchivedFiles: 0,
			toUploadFiles: 0,
			currentFile: '',
			files: this.items.map((x) => ({
				path: x.path,
				size: x.file.size,
				phase: 'queued',
				uploaded: 0
			})),
			error: '',
			sealed: null,
			cardInference: null
		};
	}

	private emit(): void {
		this.onUpdate({
			...this.state,
			files: this.state.files.map((f) => ({ ...f }))
		});
	}

	private setPhase(phase: IngestPhase): void {
		this.state.phase = phase;
		this.emit();
	}

	private checkControl = async (): Promise<void> => {
		if (this.cancelled) throw new CancelSignal();
		if (this.paused) throw new PauseSignal();
	};

	pause(): void {
		if (this.cancelled || this.state.phase === 'done' || this.state.phase === 'failed') return;
		this.paused = true;
		this.abort?.abort();
		this.state.phase = 'paused';
		this.emit();
	}

	async resume(): Promise<void> {
		if (this.cancelled || this.state.phase === 'done') return;
		this.paused = false;
		this.state.error = '';
		await this.run();
	}

	async retry(): Promise<void> {
		if (this.cancelled || this.state.phase === 'done') return;
		this.paused = false;
		this.state.error = '';
		await this.run();
	}

	async cancel(): Promise<void> {
		if (this.state.phase === 'done' || this.state.phase === 'cancelled') return;
		this.cancelled = true;
		this.paused = false;
		this.abort?.abort();
		if (this.ingestId && !this.sealed) {
			try {
				await apiJson(`/v1/ingests/${encodeURIComponent(this.ingestId)}/fail`, {
					method: 'POST',
					contentType: 'application/json',
					body: JSON.stringify({
						reason: 'cancelled in browser',
						resumable: false,
						paths: []
					})
				});
			} catch {
				// Best effort: server may already be unreachable or ingest closed.
			}
		}
		this.state.phase = 'cancelled';
		this.state.currentFile = '';
		this.emit();
	}

	async start(): Promise<void> {
		await this.run();
	}

	private async run(): Promise<void> {
		try {
			// 1. First read: BLAKE3 + XXH64 of every file.
			if (!this.offered) {
				this.setPhase('hashing');
				let hashed = 0;
				for (let i = 0; i < this.items.length; i++) {
					const item = this.items[i];
					if (this.digests.has(item.path) || this.readErrors.has(item.path)) {
						hashed += item.file.size;
						continue;
					}
					await this.checkControl();
					this.state.currentFile = item.path;
					this.state.files[i].phase = 'hashing';
					this.emit();
					const startHashed = hashed;
					let fileHashed = 0;
					try {
						const d = await hashFile(item.file, {
							both: true,
							checkControl: this.checkControl,
							onProgress: (delta) => {
								fileHashed += delta;
								this.state.hashedBytes = startHashed + fileHashed;
								this.emit();
							}
						});
						this.digests.set(item.path, d);
						this.state.files[i].cid = d.id;
						this.state.files[i].phase = 'hashed';
						hashed = startHashed + item.file.size;
						this.state.hashedBytes = hashed;
						this.emit();
					} catch (e) {
						if (e instanceof PauseSignal || e instanceof CancelSignal) {
							this.state.hashedBytes = startHashed;
							this.state.files[i].phase = 'queued';
							throw e;
						}
						const msg = e instanceof Error ? e.message : String(e);
						this.readErrors.set(item.path, msg);
						this.state.files[i].phase = 'error';
						this.state.files[i].error = msg;
						hashed = startHashed + item.file.size;
						this.state.hashedBytes = hashed;
						this.emit();
					}
				}
				this.offered = this.items.map((item) => {
					const d = this.digests.get(item.path);
					const err = this.readErrors.get(item.path) ?? null;
					const mtime =
						Number.isFinite(item.file.lastModified) && item.file.lastModified > 0
							? BigInt(Math.round(item.file.lastModified)) * 1_000_000n
							: null;
					return {
						path: item.pathBytes,
						size: item.file.size,
						mtime_ns: mtime,
						digests: d ? { id: d.id, xxh64: d.xxh64 } : null,
						error: err
					};
				});

				// Best-effort post-hash SD card & camera inference before opening the ingest.
				try {
					const inf = await apiJson<UploadCardInference>('/v1/cards/infer', {
						method: 'POST',
						contentType: 'application/json',
						signal: this.nextSignal(),
						body: JSON.stringify({
							files: this.items.map((item) => ({
								path: item.path,
								size: item.file.size,
								content: this.digests.get(item.path)?.id ?? null
							})),
							label: this.label || null
						})
					});
					this.state.cardInference = inf;
					this.emit();
				} catch {
					// Never block ingest if card inference preview fails.
				}
			}

			// 2. Open ingest, report walk accounting, exchange have-list.
			if (!this.missingCids) {
				this.setPhase('opening');
				this.state.currentFile = '';
				this.emit();
				await this.checkControl();
				const sig = this.nextSignal();

				if (!this.ingestId) {
					const began = await apiJson<{ id: string }>('/v1/ingests', {
						method: 'POST',
						contentType: 'application/json',
						signal: sig,
						body: JSON.stringify({
							source_kind: 'browser',
							carrier: {
								source_kind: 'browser',
								filesystem: 'browser',
								label: this.label || null,
								volume_serial: null,
								sd_cid: null
							},
							agent: {
								agent: 'web',
								synchronized: null,
								offset_ms: null
							},
							read_only: true
						})
					});
					this.ingestId = began.id;
					this.state.ingestId = began.id;
					this.emit();
				}

				if (!this.scanned) {
					const dirs = countDirs(this.items);
					const files = this.items.length;
					await apiJson(`/v1/ingests/${encodeURIComponent(this.ingestId)}/scanned`, {
						method: 'POST',
						contentType: 'application/json',
						signal: sig,
						body: JSON.stringify({
							walk: {
								walked: files + dirs,
								files,
								dirs,
								symlinks: 0,
								errors: 0,
								excluded: 0
							},
							collisions: findCollisions(this.items)
						})
					});
					this.scanned = true;
				}

				const missing = await apiJson<string[]>(
					`/v1/ingests/${encodeURIComponent(this.ingestId)}/offer`,
					{
						method: 'POST',
						contentType: 'application/json',
						signal: sig,
						body: jsonWithU64(this.offered)
					}
				);
				this.missingCids = missing;
				const missingSet = new Set(missing);

				let uploadTotal = 0;
				const counted = new Set<string>();
				let alreadyCount = 0;
				let toUploadCount = 0;
				for (let i = 0; i < this.items.length; i++) {
					const cid = this.state.files[i].cid;
					if (!cid) continue;
					if (missingSet.has(cid)) {
						toUploadCount++;
						if (!counted.has(cid)) {
							counted.add(cid);
							uploadTotal += this.items[i].file.size;
						}
					} else {
						alreadyCount++;
						this.state.files[i].phase = 'already-archived';
						this.state.files[i].uploaded = this.items[i].file.size;
					}
				}
				this.state.uploadTotalBytes = uploadTotal;
				this.state.alreadyArchivedFiles = alreadyCount;
				this.state.toUploadFiles = toUploadCount;
				this.emit();
			}

			// 3. Chunked resumable upload for every missing content ID.
			if (!this.staged) {
				this.setPhase('uploading');
				const firstFileByCid = new Map<string, SelectedFile>();
				const indicesByCid = new Map<string, number[]>();
				for (let i = 0; i < this.items.length; i++) {
					const cid = this.state.files[i].cid;
					if (!cid) continue;
					if (!firstFileByCid.has(cid)) firstFileByCid.set(cid, this.items[i]);
					const list = indicesByCid.get(cid) ?? [];
					list.push(i);
					indicesByCid.set(cid, list);
				}

				const calcUploaded = () => {
					let sum = 0;
					for (const cid of this.missingCids!) {
						const idxs = indicesByCid.get(cid);
						if (idxs?.length) sum += this.state.files[idxs[0]].uploaded;
					}
					return sum;
				};

				for (const cid of this.missingCids!) {
					if (this.uploadedCids.has(cid)) continue;
					const item = firstFileByCid.get(cid);
					if (!item) continue;
					const idxs = indicesByCid.get(cid) ?? [];
					this.state.currentFile = item.path;
					for (const idx of idxs) this.state.files[idx].phase = 'uploading';
					this.emit();

					await this.checkControl();
					const stagedResp = await apiJson<{ len: number }>(
						`/v1/contents/${encodeURIComponent(cid)}/staged`,
						{ signal: this.nextSignal() }
					);
					let offset = stagedResp.len;
					for (const idx of idxs) this.state.files[idx].uploaded = Math.min(offset, item.file.size);
					this.state.uploadedBytes = calcUploaded();
					this.emit();

					if (offset >= item.file.size) {
						await this.checkControl();
						await apiJson<{ len: number }>(
							`/v1/contents/${encodeURIComponent(cid)}?offset=${offset}`,
							{
								method: 'PUT',
								contentType: 'application/octet-stream',
								body: new Blob([]),
								signal: this.nextSignal()
							}
						);
					} else {
						while (offset < item.file.size) {
							await this.checkControl();
							const end = Math.min(offset + UPLOAD_CHUNK_BYTES, item.file.size);
							const chunk = item.file.slice(offset, end);
							try {
								const putResp = await apiJson<{ len: number }>(
									`/v1/contents/${encodeURIComponent(cid)}?offset=${offset}`,
									{
										method: 'PUT',
										contentType: 'application/octet-stream',
										body: chunk,
										signal: this.nextSignal()
									}
								);
								offset = putResp.len;
							} catch (e) {
								if (e instanceof ApiError && e.code === 'offset') {
									const have = (e as ExtendedApiError).have;
									if (typeof have === 'number') {
										offset = have;
										continue;
									}
								}
								throw e;
							}
							for (const idx of idxs) this.state.files[idx].uploaded = Math.min(offset, item.file.size);
							this.state.uploadedBytes = calcUploaded();
							this.emit();
						}
					}

					this.uploadedCids.add(cid);
					for (const idx of idxs) {
						this.state.files[idx].uploaded = item.file.size;
						this.state.files[idx].phase = 'uploaded';
					}
					this.state.uploadedBytes = calcUploaded();
					this.emit();
				}

				await this.checkControl();
				await apiJson(`/v1/ingests/${encodeURIComponent(this.ingestId!)}/staged`, {
					method: 'POST',
					signal: this.nextSignal()
				});
				this.staged = true;
			}

			// 4. Second read from source and server verification.
			if (!this.verified) {
				this.setPhase('verifying');
				let verified = 0;
				for (let i = 0; i < this.items.length; i++) {
					const item = this.items[i];
					if (!this.digests.has(item.path)) {
						verified += item.file.size;
						continue;
					}
					if (this.reread.has(item.path)) {
						verified += item.file.size;
						continue;
					}
					await this.checkControl();
					this.state.currentFile = item.path;
					this.state.files[i].phase = 'verifying';
					this.emit();
					const startVerified = verified;
					let fileVerified = 0;
					try {
						const d = await hashFile(item.file, {
							both: false,
							checkControl: this.checkControl,
							onProgress: (delta) => {
								fileVerified += delta;
								this.state.verifiedBytes = startVerified + fileVerified;
								this.emit();
							}
						});
						this.reread.set(item.path, d.id);
						this.state.files[i].phase = 'verified';
						verified = startVerified + item.file.size;
						this.state.verifiedBytes = verified;
						this.emit();
					} catch (e) {
						if (e instanceof PauseSignal || e instanceof CancelSignal) {
							this.state.verifiedBytes = startVerified;
							throw e;
						}
						throw e;
					}
				}

				await this.checkControl();
				const rereadPairs: [number[], string][] = [];
				for (const item of this.items) {
					const cid = this.reread.get(item.path);
					if (cid) rereadPairs.push([item.pathBytes, cid]);
				}
				await apiJson(`/v1/ingests/${encodeURIComponent(this.ingestId!)}/verify`, {
					method: 'POST',
					contentType: 'application/json',
					signal: this.nextSignal(),
					body: JSON.stringify({
						reread: rereadPairs,
						camera_checksums: [],
						// Browser File API cannot guarantee uncached reads (S1.1 / S2 Verified).
						uncached: false
					})
				});
				this.verified = true;
			}

			// 5. Seal the ingest.
			if (!this.sealed) {
				this.setPhase('sealing');
				this.state.currentFile = '';
				this.emit();
				await this.checkControl();
				this.sealed = await apiJson<Sealed>(
					`/v1/ingests/${encodeURIComponent(this.ingestId!)}/seal`,
					{
						method: 'POST',
						signal: this.nextSignal()
					}
				);
				this.state.sealed = this.sealed;
			}

			this.setPhase('done');
		} catch (e) {
			if (e instanceof CancelSignal || this.cancelled) {
				this.state.phase = 'cancelled';
				this.emit();
				return;
			}
			if (e instanceof PauseSignal || this.paused) {
				this.state.phase = 'paused';
				this.emit();
				return;
			}
			if (e instanceof DOMException && e.name === 'AbortError') {
				if (this.cancelled) this.state.phase = 'cancelled';
				else if (this.paused) this.state.phase = 'paused';
				this.emit();
				return;
			}
			this.state.error = e instanceof Error ? e.message : String(e);
			this.state.phase = 'failed';
			this.emit();
		} finally {
			this.abort = null;
		}
	}

	private nextSignal(): AbortSignal {
		this.abort = new AbortController();
		return this.abort.signal;
	}
}
