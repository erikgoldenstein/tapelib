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

export const levelText: Record<string, string> = {
	None: 'Not protected',
	Ingested: 'One copy',
	TravelSafe: 'Travel-safe',
	SafeToFormat: 'Safe to format',
	Archived: 'Archived offsite'
};
