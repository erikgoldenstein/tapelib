// Zero-dependency streaming BLAKE3 (32-byte unkeyed) and XXH64 (seed 0) hashers for browser
// verified ingest. Produces ContentId (`blake3-s<size>-<64 hex>`) and exact 64-bit XXH64 bigint
// matching `b3sum`, `xxhsum` and `tapelib-io`.

const IV = new Uint32Array([
	0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
	0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19
]);

const MSG_PERM = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

const BLOCK_LEN = 64;
const CHUNK_LEN = 1024;
const CHUNK_START = 1;
const CHUNK_END = 2;
const PARENT = 4;
const ROOT = 8;

const rotr32 = (x: number, n: number): number => (x >>> n) | (x << (32 - n));

function compress(
	cv: Uint32Array,
	blockWords: Uint32Array,
	counter: number,
	blockLen: number,
	flags: number
): Uint32Array {
	const s = new Uint32Array(16);
	s.set(cv.subarray(0, 8), 0);
	s[8] = IV[0];
	s[9] = IV[1];
	s[10] = IV[2];
	s[11] = IV[3];
	s[12] = counter >>> 0;
	s[13] = Math.floor(counter / 0x100000000) >>> 0;
	s[14] = blockLen >>> 0;
	s[15] = flags >>> 0;

	const m = new Uint32Array(blockWords);
	const tmp = new Uint32Array(16);

	const g = (a: number, b: number, c: number, d: number, mx: number, my: number) => {
		s[a] = (s[a] + s[b] + mx) | 0;
		s[d] = rotr32(s[d] ^ s[a], 16);
		s[c] = (s[c] + s[d]) | 0;
		s[b] = rotr32(s[b] ^ s[c], 12);
		s[a] = (s[a] + s[b] + my) | 0;
		s[d] = rotr32(s[d] ^ s[a], 8);
		s[c] = (s[c] + s[d]) | 0;
		s[b] = rotr32(s[b] ^ s[c], 7);
	};

	for (let r = 0; r < 7; r++) {
		g(0, 4, 8, 12, m[0], m[1]);
		g(1, 5, 9, 13, m[2], m[3]);
		g(2, 6, 10, 14, m[4], m[5]);
		g(3, 7, 11, 15, m[6], m[7]);
		g(0, 5, 10, 15, m[8], m[9]);
		g(1, 6, 11, 12, m[10], m[11]);
		g(2, 7, 8, 13, m[12], m[13]);
		g(3, 4, 9, 14, m[14], m[15]);
		if (r < 6) {
			for (let i = 0; i < 16; i++) tmp[i] = m[MSG_PERM[i]];
			m.set(tmp);
		}
	}

	for (let i = 0; i < 8; i++) {
		s[i] ^= s[i + 8];
		s[i + 8] ^= cv[i];
	}
	return s;
}

function wordsFromBytes(buf: Uint8Array, offset = 0): Uint32Array {
	const out = new Uint32Array(16);
	for (let i = 0; i < 16; i++) {
		const o = offset + i * 4;
		out[i] = (buf[o] | (buf[o + 1] << 8) | (buf[o + 2] << 16) | (buf[o + 3] << 24)) >>> 0;
	}
	return out;
}

interface Output {
	inputCv: Uint32Array;
	blockWords: Uint32Array;
	counter: number;
	blockLen: number;
	flags: number;
}

function outputCv(o: Output): Uint32Array {
	return compress(o.inputCv, o.blockWords, o.counter, o.blockLen, o.flags).subarray(0, 8);
}

function parentOutput(left: Uint32Array, right: Uint32Array): Output {
	const blockWords = new Uint32Array(16);
	blockWords.set(left.subarray(0, 8), 0);
	blockWords.set(right.subarray(0, 8), 8);
	return { inputCv: IV, blockWords, counter: 0, blockLen: BLOCK_LEN, flags: PARENT };
}

class ChunkState {
	cv: Uint32Array = new Uint32Array(IV);
	block = new Uint8Array(BLOCK_LEN);
	blockLen = 0;
	blocksCompressed = 0;
	chunkCounter: number;
	constructor(chunkCounter: number) {
		this.chunkCounter = chunkCounter;
	}

	len(): number {
		return BLOCK_LEN * this.blocksCompressed + this.blockLen;
	}

	private startFlag(): number {
		return this.blocksCompressed === 0 ? CHUNK_START : 0;
	}

	update(input: Uint8Array, start: number, end: number): void {
		let pos = start;
		while (pos < end) {
			if (this.blockLen === BLOCK_LEN) {
				this.cv = compress(
					this.cv,
					wordsFromBytes(this.block),
					this.chunkCounter,
					BLOCK_LEN,
					this.startFlag()
				).subarray(0, 8);
				this.blocksCompressed++;
				this.block.fill(0);
				this.blockLen = 0;
			}
			const take = Math.min(BLOCK_LEN - this.blockLen, end - pos);
			this.block.set(input.subarray(pos, pos + take), this.blockLen);
			this.blockLen += take;
			pos += take;
		}
	}

	output(): Output {
		const padded = new Uint8Array(BLOCK_LEN);
		padded.set(this.block.subarray(0, this.blockLen));
		return {
			inputCv: this.cv,
			blockWords: wordsFromBytes(padded),
			counter: this.chunkCounter,
			blockLen: this.blockLen,
			flags: this.startFlag() | CHUNK_END
		};
	}
}

export class Blake3Hasher {
	private chunk = new ChunkState(0);
	private cvStack: Uint32Array[] = [];
	bytes = 0;

	private addChunkCv(newCv: Uint32Array, totalChunks: number): void {
		let cv = newCv;
		let t = totalChunks;
		while ((t & 1) === 0) {
			const left = this.cvStack.pop()!;
			cv = outputCv(parentOutput(left, cv));
			t = Math.floor(t / 2);
		}
		this.cvStack.push(cv);
	}

	update(input: Uint8Array): void {
		this.bytes += input.length;
		let pos = 0;
		const end = input.length;
		while (pos < end) {
			if (this.chunk.len() === CHUNK_LEN) {
				const cv = outputCv(this.chunk.output());
				const total = this.chunk.chunkCounter + 1;
				this.addChunkCv(cv, total);
				this.chunk = new ChunkState(total);
			}
			const take = Math.min(CHUNK_LEN - this.chunk.len(), end - pos);
			this.chunk.update(input, pos, pos + take);
			pos += take;
		}
	}

	finalizeHex(): string {
		let out = this.chunk.output();
		for (let i = this.cvStack.length - 1; i >= 0; i--) {
			out = parentOutput(this.cvStack[i], outputCv(out));
		}
		const words = compress(out.inputCv, out.blockWords, out.counter, out.blockLen, out.flags | ROOT);
		let hex = '';
		for (let i = 0; i < 8; i++) {
			const w = words[i];
			hex += (w & 0xff).toString(16).padStart(2, '0');
			hex += ((w >>> 8) & 0xff).toString(16).padStart(2, '0');
			hex += ((w >>> 16) & 0xff).toString(16).padStart(2, '0');
			hex += ((w >>> 24) & 0xff).toString(16).padStart(2, '0');
		}
		return hex;
	}

	contentId(): string {
		return `blake3-s${this.bytes}-${this.finalizeHex()}`;
	}
}

const P1 = 0x9e3779b185ebca87n;
const P2 = 0xc2b2ae3d27d4eb4fn;
const P3 = 0x165667b19e3779f9n;
const P4 = 0x85ebca77c2b2ae63n;
const P5 = 0x27d4eb2f165667c5n;
const M64 = 0xffffffffffffffffn;

const rotl64 = (x: bigint, r: bigint): bigint => ((x << r) | (x >> (64n - r))) & M64;
const xxhRound = (acc: bigint, lane: bigint): bigint =>
	(rotl64((acc + ((lane * P2) & M64)) & M64, 31n) * P1) & M64;
const xxhMerge = (acc: bigint, val: bigint): bigint =>
	(((acc ^ xxhRound(0n, val)) * P1 + P4) & M64);

export class Xxh64Hasher {
	private v1 = (P1 + P2) & M64;
	private v2 = P2;
	private v3 = 0n;
	private v4 = (M64 + 1n - P1) & M64;
	private buf = new Uint8Array(32);
	private bufLen = 0;
	private totalLen = 0n;

	private processStripe(view: DataView, off: number): void {
		this.v1 = xxhRound(this.v1, view.getBigUint64(off, true));
		this.v2 = xxhRound(this.v2, view.getBigUint64(off + 8, true));
		this.v3 = xxhRound(this.v3, view.getBigUint64(off + 16, true));
		this.v4 = xxhRound(this.v4, view.getBigUint64(off + 24, true));
	}

	update(input: Uint8Array): void {
		const len = input.length;
		if (len === 0) return;
		this.totalLen += BigInt(len);
		let pos = 0;

		if (this.bufLen > 0) {
			const take = Math.min(32 - this.bufLen, len);
			this.buf.set(input.subarray(0, take), this.bufLen);
			this.bufLen += take;
			pos += take;
			if (this.bufLen === 32) {
				this.processStripe(new DataView(this.buf.buffer, this.buf.byteOffset, 32), 0);
				this.bufLen = 0;
			}
		}

		if (pos + 32 <= len) {
			const view = new DataView(input.buffer, input.byteOffset, len);
			while (pos + 32 <= len) {
				this.processStripe(view, pos);
				pos += 32;
			}
		}

		if (pos < len) {
			this.buf.set(input.subarray(pos), 0);
			this.bufLen = len - pos;
		}
	}

	finalize(): bigint {
		let h: bigint;
		if (this.totalLen >= 32n) {
			h = (rotl64(this.v1, 1n) + rotl64(this.v2, 7n) + rotl64(this.v3, 12n) + rotl64(this.v4, 18n)) & M64;
			h = xxhMerge(h, this.v1);
			h = xxhMerge(h, this.v2);
			h = xxhMerge(h, this.v3);
			h = xxhMerge(h, this.v4);
		} else {
			h = P5;
		}

		h = (h + this.totalLen) & M64;

		const view = new DataView(this.buf.buffer, this.buf.byteOffset, this.bufLen);
		let p = 0;
		while (p + 8 <= this.bufLen) {
			const k1 = xxhRound(0n, view.getBigUint64(p, true));
			h = (rotl64(h ^ k1, 27n) * P1 + P4) & M64;
			p += 8;
		}
		if (p + 4 <= this.bufLen) {
			const u = BigInt(view.getUint32(p, true));
			h = (rotl64(h ^ ((u * P1) & M64), 23n) * P2 + P3) & M64;
			p += 4;
		}
		while (p < this.bufLen) {
			h = (rotl64(h ^ ((BigInt(this.buf[p]) * P5) & M64), 11n) * P1) & M64;
			p++;
		}

		h = ((h ^ (h >> 33n)) * P2) & M64;
		h = ((h ^ (h >> 29n)) * P3) & M64;
		h = (h ^ (h >> 32n)) & M64;
		return h;
	}
}

export const HASH_CHUNK_BYTES = 2 * 1024 * 1024;

export interface FileDigests {
	id: string;
	xxh64: bigint;
}

/** Stream-hash a browser File in chunks (never loads whole file into memory). */
export async function hashFile(
	file: File,
	opts: {
		both?: boolean;
		onProgress?: (deltaBytes: number) => void;
		checkControl?: () => Promise<void>;
	} = {}
): Promise<FileDigests> {
	const b3 = new Blake3Hasher();
	const xxh = opts.both ? new Xxh64Hasher() : null;
	let pos = 0;
	while (pos < file.size) {
		if (opts.checkControl) await opts.checkControl();
		const end = Math.min(pos + HASH_CHUNK_BYTES, file.size);
		const buf = new Uint8Array(await file.slice(pos, end).arrayBuffer());
		b3.update(buf);
		if (xxh) xxh.update(buf);
		pos = end;
		opts.onProgress?.(buf.length);
		// Yield so the UI repaints progress bars smoothly on large files.
		await new Promise((r) => setTimeout(r, 0));
	}
	return {
		id: b3.contentId(),
		xxh64: xxh ? xxh.finalize() : 0n
	};
}
