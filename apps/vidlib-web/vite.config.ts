import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';
import { readFileSync } from 'node:fs';
import { Agent } from 'node:https';

// Development against a running vidlib-server: the dev server forwards /v1 with a client
// certificate (VIDLIB_SERVER=https://nas:7443 VIDLIB_TLS_DIR=… VIDLIB_IDENTITY=me npm run dev).
// In production a reverse proxy does the same (nix/modules/web.nix).
function proxy() {
	const { VIDLIB_SERVER: target, VIDLIB_TLS_DIR: dir, VIDLIB_IDENTITY: who } = process.env;
	if (!target || !dir || !who) return undefined;
	const agent = new Agent({
		ca: readFileSync(`${dir}/ca.pem`),
		cert: readFileSync(`${dir}/${who}.pem`),
		key: readFileSync(`${dir}/${who}.key`)
	});
	return { '/v1': { target, changeOrigin: true, secure: true, agent } };
}

export default defineConfig({
	plugins: [
		sveltekit({
			compilerOptions: {
				runes: ({ filename }) =>
					filename.split(/[/\\]/).includes('node_modules') ? undefined : true
			},
			// A static single-page app: every route falls back to index.html; data comes from /v1.
			adapter: adapter({ fallback: 'index.html' })
		})
	],
	server: { proxy: proxy() }
});
