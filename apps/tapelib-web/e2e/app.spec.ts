import { expect, test } from '@playwright/test';

test('protection panel shows the archive state', async ({ page }) => {
	await page.goto('/');
	const p = page.getByTestId('protection');
	await expect(p).toContainText('3 originals');
	await expect(p).toContainText('One copy');
	await expect(p).toContainText('not safe yet');
});

test('a shoot from an import is listed, renamed, and the rename sticks', async ({ page }) => {
	await page.goto('/');
	const shoot = page.getByTestId('shoot').first();
	await expect(shoot).toContainText('3 clips');
	await expect(shoot).toContainText('2019 Garden');
	await shoot.getByRole('button', { name: 'Rename' }).click();
	await page.getByLabel('Shoot name').fill('Summer garden');
	await page.getByRole('button', { name: 'Save' }).click();
	await expect(shoot).toContainText('Summer garden');
	await page.reload();
	await expect(page.getByTestId('shoot').first()).toContainText('Summer garden');
});

test('ingests list the sealed import', async ({ page }) => {
	await page.goto('/ingests');
	await expect(page.getByTestId('ingests')).toContainText('sealed');
	await expect(page.getByTestId('ingests')).toContainText('import');
});

test('an edit with a foreign reference is refused with the reason', async ({ page }) => {
	await page.goto('/edit');
	const otio = JSON.stringify({
		OTIO_SCHEMA: 'Timeline.1',
		tracks: { children: [{ OTIO_SCHEMA: 'Track.1', kind: 'Video', children: [{
			OTIO_SCHEMA: 'Clip.2', name: 'x',
			source_range: { start_time: { value: 0, rate: 25 }, duration: { value: 25, rate: 25 } },
			media_references: { DEFAULT_MEDIA: { OTIO_SCHEMA: 'ExternalReference.1', target_url: 'file:///Users/x/holiday.mov' } },
			active_media_reference_key: 'DEFAULT_MEDIA'
		}] }] }
	});
	await page.getByLabel('Project file').setInputFiles({ name: 'cut.otio', mimeType: 'application/json', buffer: Buffer.from(otio) });
	await page.getByRole('button', { name: 'Send' }).click();
	await expect(page.getByRole('alert')).toContainText('not a tapelib proxy');
});

test('a clock period is entered and listed', async ({ page }) => {
	await page.goto('/devices');
	await page.getByLabel('Device', { exact: true }).fill('cam-a');
	await page.getByLabel('From (device time)').fill('2019-07-14T09:00');
	await page.getByLabel('Clock ahead by (s)').fill('3600');
	await page.getByLabel('Zone').fill('Europe/Berlin');
	const [res] = await Promise.all([
		page.waitForResponse((r) => r.url().endsWith('/v1/clock-periods') && r.request().method() === 'POST'),
		page.getByRole('button', { name: 'Add' }).click()
	]);
	expect(res.status(), await res.text()).toBe(200);
	await expect(page.locator('table')).toContainText('cam-a');
	await expect(page.locator('table')).toContainText('+3600 s');
});

test('browser upload runs verified ingest and deduplicates on re-upload', async ({ page }) => {
	await page.goto('/ingests');
	const clip = Buffer.alloc(4096);
	for (let i = 0; i < clip.length; i++) clip[i] = (i * 31 + 7) & 0xff;

	await page.getByLabel('Upload files').setInputFiles([
		{ name: 'B001_C001.MOV', mimeType: 'video/quicktime', buffer: clip },
		{ name: 'empty.txt', mimeType: 'text/plain', buffer: Buffer.alloc(0) }
	]);
	await page.getByLabel('Label').fill('test-shoot');
	await page.getByRole('button', { name: 'Start ingest' }).click();

	const status = page.getByTestId('upload-status');
	await expect(status).toContainText('Ingest sealed', { timeout: 15000 });
	await expect(status).toContainText('2 new, 0 already archived');
	await expect(page.getByTestId('ingests')).toContainText('browser');
	await expect(page.getByTestId('protection')).toContainText('5 originals');

	await page.getByRole('button', { name: 'Upload more' }).click();
	await page.getByLabel('Upload files').setInputFiles([
		{ name: 'B001_C001.MOV', mimeType: 'video/quicktime', buffer: clip }
	]);
	await page.getByRole('button', { name: 'Start ingest' }).click();

	await expect(status).toContainText('Ingest sealed', { timeout: 15000 });
	await expect(status).toContainText('0 new, 1 already archived');
	await expect(page.getByTestId('protection')).toContainText('5 originals');
	await expect(page.getByTestId('card-inference')).toContainText('Duplicate read');
	await expect(page.getByTestId('cards')).toContainText('test-shoot');
});

test('review page shows all metadata and live player controls', async ({ page }) => {
	await page.goto('/');
	const shoot = page.getByTestId('shoot').first();
	await shoot.locator('button.title').click();
	await shoot.getByRole('link', { name: /Play & all metadata/ }).first().click();

	await expect(page.getByTestId('metadata-summary')).toBeVisible();
	const inspector = page.getByTestId('metadata-inspector');
	await expect(inspector).toContainText('Content ID (BLAKE3)');
	await expect(inspector).toContainText('XXH64');
	await expect(inspector).toContainText('__vl-');
	await expect(inspector).toContainText('Inferred camera');
	await expect(inspector).toContainText('Inferred SD card session');
	await expect(page.getByTestId('player-panel')).toBeVisible();
});

test('search clips, select results, deselect one, and assign hierarchical project tags', async ({ page }) => {
	await page.goto('/');
	await page.getByLabel('Search clips').fill('untagged');
	await page.getByRole('button', { name: 'Search' }).click();
	const results = page.getByTestId('search-results');
	await expect(results).toContainText('matching clip(s)');

	await results.getByRole('button', { name: /Select all results/ }).click();
	// Deselect the first clip so only a subset is tagged.
	await results.locator('input[type="checkbox"]').first().uncheck();
	await results.getByLabel('Project tag for selected clips').fill('animal-documentary-part-10');
	await results.getByRole('button', { name: /Add .* selected to project/ }).click();

	// Both parent `animal-documentary` (inherited) and child `animal-documentary-part-10` appear.
	const tags = page.getByTestId('project-tags');
	await expect(tags).toContainText('animal-documentary');
	await expect(tags).toContainText('animal-documentary-part-10');
});
