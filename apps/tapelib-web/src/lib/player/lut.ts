// Client-side Adobe/Resolve .cube 3D LUT parser & WebGL2 hardware-trilinear video renderer.

export interface ParsedCubeLut {
	title: string | null;
	size: number;
	domainMin: [number, number, number];
	domainMax: [number, number, number];
	/** Packed RGB8 data (size * size * size * 3 bytes; R fastest, G middle, B slowest). */
	data: Uint8Array;
}

const lutCache = new Map<string, Promise<ParsedCubeLut>>();

export function parseCubeLut(text: string): ParsedCubeLut {
	let title: string | null = null;
	let size = 0;
	let domainMin: [number, number, number] = [0, 0, 0];
	let domainMax: [number, number, number] = [1, 1, 1];
	const values: number[] = [];

	for (const raw of text.split(/\r?\n/)) {
		const line = raw.split('#')[0].trim();
		if (!line) continue;
		if (line.startsWith('TITLE')) {
			const m = line.slice(5).trim().replace(/^"|"$/g, '');
			if (m) title = m;
			continue;
		}
		if (line.startsWith('LUT_3D_SIZE')) {
			size = Number.parseInt(line.slice(11).trim(), 10);
			continue;
		}
		if (line.startsWith('DOMAIN_MIN')) {
			const p = line.slice(10).trim().split(/\s+/).map(Number);
			if (p.length === 3 && p.every(Number.isFinite)) domainMin = [p[0], p[1], p[2]];
			continue;
		}
		if (line.startsWith('DOMAIN_MAX')) {
			const p = line.slice(10).trim().split(/\s+/).map(Number);
			if (p.length === 3 && p.every(Number.isFinite)) domainMax = [p[0], p[1], p[2]];
			continue;
		}
		if (line.startsWith('LUT_3D_INPUT_RANGE') || line.startsWith('LUT_1D_SIZE')) continue;
		const p = line.split(/\s+/);
		if (p.length === 3) {
			const r = Number(p[0]);
			const g = Number(p[1]);
			const b = Number(p[2]);
			if (Number.isFinite(r) && Number.isFinite(g) && Number.isFinite(b)) {
				values.push(r, g, b);
			}
		}
	}

	if (size < 2 || size > 65) {
		throw new Error(`Unsupported LUT_3D_SIZE: ${size}`);
	}
	const expected = size * size * size * 3;
	if (values.length !== expected) {
		throw new Error(`Expected ${expected / 3} LUT entries for size ${size}, got ${values.length / 3}`);
	}
	const data = new Uint8Array(expected);
	for (let i = 0; i < expected; i++) {
		data[i] = Math.max(0, Math.min(255, Math.round(values[i] * 255)));
	}
	return { title, size, domainMin, domainMax, data };
}

export function fetchCubeLut(url: string): Promise<ParsedCubeLut> {
	const existing = lutCache.get(url);
	if (existing) return existing;
	const p = fetch(url)
		.then((r) => {
			if (!r.ok) throw new Error(`Failed to fetch LUT (${r.status})`);
			return r.text();
		})
		.then(parseCubeLut);
	lutCache.set(url, p);
	p.catch(() => lutCache.delete(url));
	return p;
}

const VERT_SRC = `#version 300 es
in vec2 aPos;
out vec2 vUv;
void main() {
	vUv = vec2(aPos.x * 0.5 + 0.5, 0.5 - aPos.y * 0.5);
	gl_Position = vec4(aPos, 0.0, 1.0);
}`;

const FRAG_SRC = `#version 300 es
precision highp float;
precision highp sampler3D;
uniform sampler2D uVideo;
uniform sampler3D uLut;
uniform float uLutSize;
uniform vec3 uDomainMin;
uniform vec3 uDomainMax;
uniform float uStrength;
in vec2 vUv;
out vec4 fragColor;
void main() {
	vec4 src = texture(uVideo, vUv);
	vec3 norm = clamp((src.rgb - uDomainMin) / max(uDomainMax - uDomainMin, vec3(1e-5)), 0.0, 1.0);
	vec3 coord = (norm * (uLutSize - 1.0) + 0.5) / uLutSize;
	vec3 graded = texture(uLut, coord).rgb;
	fragColor = vec4(mix(src.rgb, graded, uStrength), src.a);
}`;

export class LutVideoRenderer {
	private gl: WebGL2RenderingContext | null = null;
	private program: WebGLProgram | null = null;
	private videoTex: WebGLTexture | null = null;
	private lutTex: WebGLTexture | null = null;
	private vao: WebGLVertexArrayObject | null = null;
	private lut: ParsedCubeLut | null = null;
	private rafId: number | null = null;
	private rvfcId: number | null = null;
	private active = false;
	private destroyed = false;

	constructor(
		private canvas: HTMLCanvasElement,
		private video: HTMLVideoElement
	) {
		this.initGl();
	}

	private initGl() {
		const gl = this.canvas.getContext('webgl2', {
			alpha: false,
			antialias: false,
			depth: false,
			stencil: false,
			preserveDrawingBuffer: false
		});
		if (!gl) return;
		this.gl = gl;

		const compile = (type: number, src: string) => {
			const s = gl.createShader(type);
			if (!s) return null;
			gl.shaderSource(s, src);
			gl.compileShader(s);
			if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) {
				gl.deleteShader(s);
				return null;
			}
			return s;
		};
		const vs = compile(gl.VERTEX_SHADER, VERT_SRC);
		const fs = compile(gl.FRAGMENT_SHADER, FRAG_SRC);
		if (!vs || !fs) return;
		const prog = gl.createProgram();
		if (!prog) return;
		gl.attachShader(prog, vs);
		gl.attachShader(prog, fs);
		gl.linkProgram(prog);
		gl.deleteShader(vs);
		gl.deleteShader(fs);
		if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
			gl.deleteProgram(prog);
			return;
		}
		this.program = prog;

		const vao = gl.createVertexArray();
		gl.bindVertexArray(vao);
		const buf = gl.createBuffer();
		gl.bindBuffer(gl.ARRAY_BUFFER, buf);
		gl.bufferData(
			gl.ARRAY_BUFFER,
			new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]),
			gl.STATIC_DRAW
		);
		const loc = gl.getAttribLocation(prog, 'aPos');
		gl.enableVertexAttribArray(loc);
		gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);
		gl.bindVertexArray(null);
		this.vao = vao;

		const vtex = gl.createTexture();
		gl.bindTexture(gl.TEXTURE_2D, vtex);
		gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
		gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
		gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
		gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
		this.videoTex = vtex;

		const ltex = gl.createTexture();
		gl.bindTexture(gl.TEXTURE_3D, ltex);
		gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
		gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
		gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
		gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
		gl.texParameteri(gl.TEXTURE_3D, gl.TEXTURE_WRAP_R, gl.CLAMP_TO_EDGE);
		this.lutTex = ltex;
	}

	setLut(lut: ParsedCubeLut | null) {
		this.lut = lut;
		const gl = this.gl;
		if (!gl || !this.lutTex || !lut) {
			this.stop();
			return;
		}
		gl.bindTexture(gl.TEXTURE_3D, this.lutTex);
		gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
		gl.texImage3D(
			gl.TEXTURE_3D,
			0,
			gl.RGB8,
			lut.size,
			lut.size,
			lut.size,
			0,
			gl.RGB,
			gl.UNSIGNED_BYTE,
			lut.data
		);
		this.start();
		this.drawNow();
	}

	drawNow() {
		if (this.destroyed || !this.active || !this.lut) return;
		const gl = this.gl;
		const v = this.video;
		if (!gl || !this.program || !this.vao || !this.videoTex || !this.lutTex) return;
		if (v.readyState < 2 || v.videoWidth === 0 || v.videoHeight === 0) return;

		if (this.canvas.width !== v.videoWidth || this.canvas.height !== v.videoHeight) {
			this.canvas.width = v.videoWidth;
			this.canvas.height = v.videoHeight;
		}
		gl.viewport(0, 0, this.canvas.width, this.canvas.height);
		gl.useProgram(this.program);
		gl.bindVertexArray(this.vao);

		gl.activeTexture(gl.TEXTURE0);
		gl.bindTexture(gl.TEXTURE_2D, this.videoTex);
		gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, v);
		gl.uniform1i(gl.getUniformLocation(this.program, 'uVideo'), 0);

		gl.activeTexture(gl.TEXTURE1);
		gl.bindTexture(gl.TEXTURE_3D, this.lutTex);
		gl.uniform1i(gl.getUniformLocation(this.program, 'uLut'), 1);

		gl.uniform1f(gl.getUniformLocation(this.program, 'uLutSize'), this.lut.size);
		gl.uniform3fv(gl.getUniformLocation(this.program, 'uDomainMin'), this.lut.domainMin);
		gl.uniform3fv(gl.getUniformLocation(this.program, 'uDomainMax'), this.lut.domainMax);
		gl.uniform1f(gl.getUniformLocation(this.program, 'uStrength'), 1.0);

		gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
	}

	private schedule() {
		if (!this.active || this.destroyed) return;
		const v = this.video as HTMLVideoElement & {
			requestVideoFrameCallback?: (cb: () => void) => number;
			cancelVideoFrameCallback?: (id: number) => void;
		};
		if (typeof v.requestVideoFrameCallback === 'function') {
			this.rvfcId = v.requestVideoFrameCallback(() => {
				this.rvfcId = null;
				this.drawNow();
				this.schedule();
			});
		} else {
			this.rafId = requestAnimationFrame(() => {
				this.rafId = null;
				this.drawNow();
				this.schedule();
			});
		}
	}

	private onMediaEvent = () => {
		this.drawNow();
	};

	start() {
		if (this.active || this.destroyed || !this.lut) return;
		this.active = true;
		for (const ev of ['loadeddata', 'seeked', 'play', 'timeupdate']) {
			this.video.addEventListener(ev, this.onMediaEvent);
		}
		this.schedule();
	}

	stop() {
		this.active = false;
		for (const ev of ['loadeddata', 'seeked', 'play', 'timeupdate']) {
			this.video.removeEventListener(ev, this.onMediaEvent);
		}
		if (this.rafId !== null) {
			cancelAnimationFrame(this.rafId);
			this.rafId = null;
		}
		const v = this.video as HTMLVideoElement & { cancelVideoFrameCallback?: (id: number) => void };
		if (this.rvfcId !== null && typeof v.cancelVideoFrameCallback === 'function') {
			v.cancelVideoFrameCallback(this.rvfcId);
			this.rvfcId = null;
		}
	}

	destroy() {
		this.stop();
		this.destroyed = true;
	}
}
