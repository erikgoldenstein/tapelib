export const fmtDate = (t?: string | null) =>
	t ? new Date(t).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' }) : '—';

export const fmtDay = (t: string) => new Date(t).toLocaleDateString(undefined, { dateStyle: 'full' });

export function fmtAge(s?: number): string {
	if (s === undefined) return 'never';
	if (s < 120) return 'just now';
	if (s < 7200) return `${Math.round(s / 60)} min ago`;
	if (s < 172800) return `${Math.round(s / 3600)} h ago`;
	return `${Math.round(s / 86400)} days ago`;
}

export const fileName = (p: string) => p.split('/').pop() ?? p;

export function fmtBytes(bytes: number): string {
	if (bytes < 1024) return `${bytes} B`;
	const units = ['KiB', 'MiB', 'GiB', 'TiB'];
	let v = bytes / 1024;
	let i = 0;
	while (v >= 1024 && i < units.length - 1) {
		v /= 1024;
		i++;
	}
	return `${v >= 100 ? v.toFixed(0) : v >= 10 ? v.toFixed(1) : v.toFixed(2)} ${units[i]}`;
}

export function fmtDuration(seconds?: number | null): string {
	if (seconds === undefined || seconds === null || !Number.isFinite(seconds) || seconds < 0) {
		return '—';
	}
	const total = Math.floor(seconds);
	const h = Math.floor(total / 3600);
	const m = Math.floor((total % 3600) / 60);
	const s = total % 60;
	if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`;
	if (m > 0) return `${m}:${String(s).padStart(2, '0')}`;
	return `${seconds >= 10 ? seconds.toFixed(1) : seconds.toFixed(2)} s`;
}

export function fmtBitrate(bps?: number | null): string {
	if (!bps || bps <= 0) return '—';
	if (bps >= 1_000_000) return `${(bps / 1_000_000).toFixed(2)} Mbps`;
	return `${Math.round(bps / 1000)} kbps`;
}

/**
 * Recursively clips arrays longer than `maxItems` (default 16) so huge numeric arrays
 * (e.g. waveform peaks, analysis strips, EXIF byte arrays) never flood the UI.
 */
export function clipLargeArrays(v: unknown, maxItems = 16): unknown {
	if (Array.isArray(v)) {
		if (v.length <= maxItems) {
			return v.map((item) => clipLargeArrays(item, maxItems));
		}
		const head = v.slice(0, maxItems).map((item) => clipLargeArrays(item, maxItems));
		return [...head, `… (+${v.length - maxItems} more)`];
	}
	if (v && typeof v === 'object') {
		const out: Record<string, unknown> = {};
		for (const [k, val] of Object.entries(v as Record<string, unknown>)) {
			out[k] = clipLargeArrays(val, maxItems);
		}
		return out;
	}
	return v;
}

/** True when `v` contains an array (or comma/space-separated number list) longer than `maxItems`. */
export function hasLargeArray(v: unknown, maxItems = 16): boolean {
	if (Array.isArray(v)) {
		return v.length > maxItems || v.some((item) => hasLargeArray(item, maxItems));
	}
	if (typeof v === 'string') {
		const parts = v.split(/[,\s]+/).filter(Boolean);
		if (parts.length > maxItems && parts.slice(0, maxItems + 1).every((p) => /^-?\d+(\.\d+)?$/.test(p))) {
			return true;
		}
		return false;
	}
	if (v && typeof v === 'object') {
		return Object.values(v as Record<string, unknown>).some((val) => hasLargeArray(val, maxItems));
	}
	return false;
}

function clipNumericString(s: string, maxItems: number): string {
	const parts = s.split(/[,\s]+/).filter(Boolean);
	if (parts.length > maxItems && parts.slice(0, maxItems + 1).every((p) => /^-?\d+(\.\d+)?$/.test(p))) {
		return `${parts.slice(0, maxItems).join(', ')} … (+${parts.length - maxItems} more)`;
	}
	return s;
}

export function fmtMetaValue(v: unknown, maxArrayItems: number | null = 16): string {
	if (v === null || v === undefined) return '—';
	if (typeof v === 'string') return maxArrayItems === null ? v : clipNumericString(v, maxArrayItems);
	if (typeof v === 'number') return Number.isInteger(v) ? String(v) : v.toFixed(4).replace(/\.?0+$/, '');
	if (typeof v === 'boolean') return v ? 'yes' : 'no';
	if (Array.isArray(v)) {
		const clipped = maxArrayItems === null ? v : clipLargeArrays(v, maxArrayItems);
		return JSON.stringify(clipped);
	}
	if (typeof v === 'object') {
		const o = v as Record<string, unknown>;
		if (typeof o.Text === 'string') return fmtMetaValue(o.Text, maxArrayItems);
		if (typeof o.Num === 'number') return fmtMetaValue(o.Num, maxArrayItems);
		if (typeof o.Bool === 'boolean') return o.Bool ? 'yes' : 'no';
		if (o.Time && typeof o.Time === 'object') {
			const t = o.Time as { digits?: string; offset_min?: number | null };
			if (t.digits) {
				if (typeof t.offset_min === 'number') {
					const sign = t.offset_min >= 0 ? '+' : '-';
					const abs = Math.abs(t.offset_min);
					const hh = String(Math.floor(abs / 60)).padStart(2, '0');
					const mm = String(abs % 60).padStart(2, '0');
					return `${t.digits}${sign}${hh}:${mm}`;
				}
				return t.digits;
			}
		}
		if (typeof o.digits === 'string') return o.digits;
		const clipped = maxArrayItems === null ? v : clipLargeArrays(v, maxArrayItems);
		return JSON.stringify(clipped);
	}
	return String(v);
}

export const levelText: Record<string, string> = {
	None: 'Not protected',
	Ingested: 'One copy',
	TravelSafe: 'Travel-safe',
	SafeToFormat: 'Safe to format',
	Archived: 'Archived offsite'
};

export const cardStatusText: Record<string, string> = {
	'new-card': 'New card',
	'formatted-new-card': 'Formatted (new card)',
	'unformatted-continuation': 'Unformatted card (continuation)',
	'duplicate-read': 'Duplicate read (all old files)',
	'pending-hash': 'Pre-hash preview'
};

export const cameraConfidenceText: Record<string, string> = {
	metadata: 'embedded metadata',
	'container-tag': 'container tag',
	'card-signature': 'card/filename signature',
	'card-context': 'inferred from card',
	'carrier-label': 'carrier label'
};

/** What a level still lacks before the card may be formatted (spec §2.1): the next step. */
export const levelNext: Record<string, string> = {
	None: 'Not yet copied and verified: finish or retry the ingest.',
	Ingested: 'Only one verified copy: let it copy to a second, independent device.',
	TravelSafe: 'Copies exist but none at home: verify a copy at home before formatting.'
};
