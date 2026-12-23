import { expect, test } from '@playwright/test';

test('protection panel shows the archive state', async ({ page }) => {
	await page.goto('/');
	const p = page.getByTestId('protection');
	await expect(p).toContainText('3 originals');
	await expect(p).toContainText('One copy');
	await expect(p).toContainText('not safe yet');
});

test('library opens in clips collection view with vertical ingest dividers, and shoots view still renames', async ({ page }) => {
	await page.goto('/');
	await expect(page.getByTestId('clips-collection')).toBeVisible();
	await expect(page.getByTestId('ingest-divider').first()).toBeVisible();
	await expect(page.getByTestId('clip-card').first()).toBeVisible();

	// Switch to Shoots / Ingests secondary view and verify rename persists.
	await page.getByTestId('view-shoots').click();
	const shoot = page.getByTestId('shoot').first();
	await expect(shoot).toContainText('3 clips');
	await expect(shoot).toContainText('2019 Garden');
	await shoot.getByRole('button', { name: 'Rename' }).click();
	await page.getByLabel('Shoot name').fill('Summer garden');
	await page.getByRole('button', { name: 'Save' }).click();
	await expect(shoot).toContainText('Summer garden');
	await page.reload();
	await page.getByTestId('view-shoots').click();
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
	await page.getByTestId('clip-card').first().locator('a.card-name').click();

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
	await page.getByRole('button', { name: 'Search', exact: true }).click();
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

test('live HLS playback and mid-clip seek work on an MPEG-TS video clip', async ({ page }) => {
	// Generate a real 9-second MPEG-TS clip with H.265 + AAC via ffmpeg (same codec stack as HDZero DVR).
	const { execFileSync } = await import('node:child_process');
	const fs = await import('node:fs');
	const os = await import('node:os');
	const path = await import('node:path');
	const tmpTs = path.join(os.tmpdir(), `tapelib-e2e-${Date.now()}.ts`);
	execFileSync('ffmpeg', [
		'-y',
		'-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=30:duration=9',
		'-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000:duration=9',
		'-c:v', 'libx265', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p',
		'-c:a', 'aac', '-b:a', '96k',
		'-f', 'mpegts', tmpTs
	], { stdio: 'ignore' });
	const tsBuf = fs.readFileSync(tmpTs);
	fs.rmSync(tmpTs, { force: true });

	// Upload via browser ingest so it lands in the live archive.
	await page.goto('/ingests');
	await page.getByLabel('Upload files').setInputFiles([
		{ name: 'hdz_0999.ts', mimeType: 'video/mp2t', buffer: tsBuf }
	]);
	await page.getByLabel('Label').fill('hls-test-card');
	await page.getByRole('button', { name: 'Start ingest' }).click();
	await expect(page.getByTestId('upload-status')).toContainText('Ingest sealed', { timeout: 15000 });

	// Look up the uploaded clip ID and navigate to its review page.
	const clips = (await (await page.request.get('/v1/clips')).json()) as { id: string; primary: string }[];
	const hdz = clips.find((c) => c.primary.includes('hdz_0999.ts'));
	expect(hdz).toBeTruthy();

	const hlsMasterResp = await page.request.get(`/v1/contents/${hdz!.id}/hls/master.m3u8`);
	expect(hlsMasterResp.status()).toBe(200);
	const masterText = await hlsMasterResp.text();
	expect(masterText).toContain('#EXTM3U');
	expect(masterText).toContain('index.m3u8?quality=720p');

	await page.goto(`/review/${hdz!.id}`);
	await expect(page.getByTestId('video-player')).toBeVisible();

	// Wait for HLS.js to parse manifest and load the initial segment cleanly without error.
	await page.waitForFunction(() => {
		const v = document.querySelector('video');
		return Boolean(v && v.readyState >= 2 && v.videoWidth > 0 && !v.error);
	}, null, { timeout: 20000 });
	await expect(page.locator('.player-error')).toHaveCount(0);

	// Seek to ~60% (~5.4s, segment 1) on the timeline and verify playback starts from there, NOT 0:00.
	const track = page.getByTestId('player-timeline');
	const box = await track.boundingBox();
	expect(box).toBeTruthy();
	await page.mouse.move(box!.x + box!.width * 0.6, box!.y + box!.height / 2);
	await page.mouse.down();
	await page.mouse.up();

	await page.waitForFunction(() => {
		const v = document.querySelector('video');
		return Boolean(v && v.readyState >= 2 && v.currentTime >= 4.0 && !v.error);
	}, null, { timeout: 20000 });
	await expect(page.locator('.player-error')).toHaveCount(0);
});

test('the protection panel links to what is not safe yet and what each still needs', async ({ page }) => {
	await page.goto('/');
	await page.getByTestId('unsafe-link').click();
	await expect(page).toHaveURL(/\/ingests\?unsafe/);
	await expect(page.getByTestId('unsafe-filter')).toContainText('not safe to format yet');
	await expect(page.getByTestId('ingests')).toContainText('second, independent device');
});

test('a search shows how it was read, and an ambiguous date is explained, not guessed', async ({ page }) => {
	await page.goto('/');
	await page.getByLabel('Search clips').fill('03/04/2019 untagged');
	await page.getByRole('button', { name: 'Search', exact: true }).click();
	const parsed = page.getByTestId('parsed-query');
	await expect(parsed).toContainText('untagged');
	await expect(parsed).toContainText('write the date as YYYY-MM-DD');
});

test('a shoot offers a one-click checkout; without folder access it lists downloads', async ({ page }) => {
	await page.addInitScript(() => {
		delete (window as unknown as { showDirectoryPicker?: unknown }).showDirectoryPicker;
	});
	await page.goto('/');
	await page.getByTestId('view-shoots').click();
	await page.getByTestId('shoot').first().locator('button.title').click();
	const co = page.getByTestId('checkout').first();
	await co.getByRole('button', { name: /Check out \d+ for editing/ }).click();
	// The fixture archive has no proxies yet: the missing ones are named, not dropped.
	await expect(co).toContainText(/proxies ready|no proxy yet/);
});

test('an admin removes a tag from a clip and it stays removed', async ({ page }) => {
	await page.goto('/');
	await page.getByLabel('Search clips').fill('untagged');
	await page.getByRole('button', { name: 'Search', exact: true }).click();
	const results = page.getByTestId('search-results');
	await results.locator('input[type="checkbox"]').first().check();
	await results.getByLabel('Project tag for selected clips').fill('to-remove');
	await results.getByRole('button', { name: /Add .* selected to project/ }).click();
	await expect(page.getByTestId('project-tags')).toContainText('to-remove');

	await page.getByTestId('view-shoots').click();
	await page.getByTestId('shoot').first().locator('button.title').click();
	await page.getByRole('button', { name: 'Remove #to-remove' }).click();
	await page.reload();
	await expect(page.getByTestId('project-tags')).not.toContainText('to-remove');
});

test('hovering a video clip for >1s scrubs via sprite sheet and clip analysis renders under player', async ({ page }) => {
	const { execFileSync } = await import('node:child_process');
	const fs = await import('node:fs');
	const os = await import('node:os');
	const path = await import('node:path');
	const tmpMp4 = path.join(os.tmpdir(), `tapelib-scrub-${Date.now()}.mp4`);
	execFileSync(
		'ffmpeg',
		[
			'-y',
			'-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=25:duration=6',
			'-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p',
			tmpMp4
		],
		{ stdio: 'ignore' }
	);
	const buf = fs.readFileSync(tmpMp4);
	fs.rmSync(tmpMp4, { force: true });

	await page.goto('/ingests');
	await page.getByLabel('Upload files').setInputFiles([
		{ name: 'C0099.MP4', mimeType: 'video/mp4', buffer: buf }
	]);
	// Test browser card custody check before ingest: should report NOT safe to format (1 new).
	await page.getByRole('button', { name: 'Check safe to format' }).click();
	await expect(page.getByTestId('custody-report')).toContainText('NOT safe to format');
	await expect(page.getByTestId('custody-report')).toContainText('1 new');

	await page.getByLabel('Label').fill('scrub-test');
	await page.getByRole('button', { name: 'Start ingest' }).click();
	await expect(page.getByTestId('upload-status')).toContainText('Ingest sealed', { timeout: 15000 });

	const clips = (await (await page.request.get('/v1/clips')).json()) as { id: string; primary: string }[];
	const clip = clips.find((c) => c.primary.includes('C0099.MP4'));
	expect(clip).toBeTruthy();

	// Search for the clip and hover its thumbnail for >1s to trigger sprite scrub.
	await page.goto('/');
	await page.getByLabel('Search clips').fill('C0099');
	await page.getByRole('button', { name: 'Search', exact: true }).click();
	const scrub = page.getByTestId('clip-scrub').first();
	await expect(scrub).toBeVisible();
	const box = await scrub.boundingBox();
	expect(box).toBeTruthy();
	await page.mouse.move(box!.x + box!.width * 0.2, box!.y + box!.height / 2);
	await expect(scrub.getByTestId('scrub-badge')).toBeVisible({ timeout: 5000 });
	await expect(scrub.getByTestId('scrub-sprite')).toBeVisible({ timeout: 15000 });
	await expect(scrub.getByTestId('scrub-badge')).toContainText('20%');
	await page.mouse.move(box!.x + box!.width * 0.7, box!.y + box!.height / 2);
	await expect(scrub.getByTestId('scrub-badge')).toContainText('70%');

	// Open review page cold (without pre-fetching HLS), verify metadata renders immediately, then run
	// on-demand host analysis and verify the granular multi-lane panel (including Artifacts) & intent lenses appear.
	await page.goto(`/review/${clip!.id}`);
	await expect(page.getByTestId('metadata-summary')).toBeVisible({ timeout: 5000 });
	await expect(page.getByTestId('video-player')).toBeVisible();
	await page.getByRole('button', { name: 'Analyze clip' }).click();
	const qaPanel = page.getByTestId('analysis-timeline');
	await expect(qaPanel).toBeVisible({ timeout: 20000 });
	await expect(qaPanel).toContainText('Focus');
	await expect(qaPanel).toContainText('Motion');
	await expect(qaPanel).toContainText('Shake');
	await expect(qaPanel).toContainText('Artifacts');
	await expect(page.getByTestId('artifacts-lane')).toBeVisible();
	await qaPanel.getByRole('button', { name: 'Crash/Shaky' }).click();
	await qaPanel.getByRole('button', { name: 'Artifacts', exact: true }).click();
	await qaPanel.getByRole('button', { name: 'Clean' }).click();
	await qaPanel.getByRole('button', { name: /Tune/ }).click();
	await expect(page.getByTestId('analysis-tune-grid')).toBeVisible();
	await expect(page.getByTestId('proposals-and-fields')).toBeVisible();

	// Back on Library overview, the Selects Lens bar, custom metric scales, and compound search
	// (including overexposed + shaking + date + camera + future speech phrase) all work cleanly.
	await page.goto('/');
	await expect(page.getByTestId('library-lens-bar')).toBeVisible();
	await page.getByRole('button', { name: /Custom Scales/ }).click();
	await expect(page.getByTestId('library-custom-scales')).toBeVisible();
	await page
		.getByLabel('Search clips')
		.fill('overexposed shaking footage on 19.12.2026 from dji where the sentence "i was there" is being said');
	await page.getByRole('button', { name: 'Search', exact: true }).click();
	const parsedBox = page.getByTestId('parsed-query');
	await expect(parsedBox).toContainText('date 2026-12-19');
	await expect(parsedBox).toContainText('overexposed');
	await expect(parsedBox).toContainText('shaking');
	await expect(parsedBox).toContainText('speech "i was there"');

	// Settings & Pairing tab shows worker nodes, modular analyzers, pending job queues, durable work logs, and server status.
	await page.goto('/settings');
	await expect(page.getByTestId('workers-panel')).toBeVisible();
	await expect(page.getByTestId('analyzers-panel')).toBeVisible();
	await expect(page.getByTestId('pending-jobs-panel')).toBeVisible();
	await expect(page.getByTestId('job-queue-row').first()).toBeVisible();
	await expect(page.getByTestId('work-log-panel')).toBeVisible();
	await expect(page.getByTestId('work-log-entry').first()).toBeVisible();
	await expect(page.getByTestId('server-settings-panel')).toBeVisible();
	await expect(page.getByTestId('pairing-panel')).toBeVisible();

	// Upload a 3D .cube LUT and configure a project-scoped Lumix S9 V-Log default rule.
	await expect(page.getByTestId('luts-panel')).toBeVisible();
	const cubeBody = [
		'TITLE "V-Log Test"',
		'LUT_3D_SIZE 2',
		'0 0 0',
		'1 0 0',
		'0 1 0',
		'1 1 0',
		'0 0 1',
		'1 0 1',
		'0 1 1',
		'1 1 1',
		''
	].join('\n');
	await page.getByLabel('Upload .cube LUT file').setInputFiles({
		name: 'vlog-test.cube',
		mimeType: 'text/plain',
		buffer: Buffer.from(cubeBody)
	});
	await page.getByRole('button', { name: 'Upload .cube LUT', exact: true }).click();
	await expect(page.getByTestId('lut-item').first()).toContainText('V-Log Test');
	await page.getByLabel('LUT rule project').fill('2026/trip');
	await page.getByLabel('LUT rule camera').fill('Panasonic Lumix S9');
	await page.getByLabel('LUT rule color profile').fill('v-log');
	await page.getByRole('button', { name: 'Save rule' }).click();
	await expect(page.getByTestId('luts-panel')).toContainText('2026/trip');
	await expect(page.getByTestId('luts-panel')).toContainText('Panasonic Lumix S9');
	await expect(page.getByTestId('luts-panel')).toContainText('v-log');
});
