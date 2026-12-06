import { defineConfig } from '@playwright/test';

export default defineConfig({
	testDir: 'e2e',
	timeout: 30_000,
	use: { baseURL: 'http://localhost:4173' },
	webServer: { command: './e2e/serve.sh', url: 'http://localhost:4173', timeout: 60_000, reuseExistingServer: false }
});
