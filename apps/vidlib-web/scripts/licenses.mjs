// UI licence check (PLAN 5.1, Inv. 16): every package in the lockfile carries a licence from
// the same allow list as deny.toml. Exits non-zero and names the offenders otherwise.
import { readFileSync } from 'node:fs';

const allow = new Set([
	'MIT', 'Apache-2.0', 'BSD-2-Clause', 'BSD-3-Clause', 'ISC', 'Zlib', 'Unlicense', 'CC0-1.0',
	'0BSD', 'MPL-2.0', 'BSL-1.0', 'BlueOak-1.0.0'
]);
// SPDX expressions: an OR needs one allowed side, an AND needs both.
const ok = (expr) =>
	expr
		.replace(/[()]/g, '')
		.split(/\s+OR\s+/)
		.some((alt) => alt.split(/\s+AND\s+/).every((l) => allow.has(l.trim())));

const lock = JSON.parse(readFileSync(new URL('../package-lock.json', import.meta.url)));
const bad = Object.entries(lock.packages)
	.filter(([path]) => path)
	.filter(([, p]) => !p.license || !ok(p.license))
	.map(([path, p]) => `${path.replace(/.*node_modules\//, '')}: ${p.license ?? 'no licence'}`);
if (bad.length) {
	console.error(`Licences outside the allow list:\n  ${bad.join('\n  ')}`);
	process.exit(1);
}
console.log(`${Object.keys(lock.packages).length - 1} packages, all licences allowed`);
