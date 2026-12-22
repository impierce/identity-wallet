import { defineConfig, devices } from '@playwright/test';

const port = 4180;
const baseURL = `http://localhost:${port}`;

/** Runs the built frontend in a browser, against a mocked Tauri backend (`tests/browser/mock-backend.ts`). */
export default defineConfig({
  testDir: './tests/browser',
  fullyParallel: true,
  forbidOnly: !!process.env.CI,
  reporter: process.env.CI ? [['github'], ['html', { open: 'never' }]] : 'list',
  use: {
    ...devices['Pixel 7'],
    baseURL,
    trace: 'retain-on-failure',
  },
  webServer: {
    command: `pnpm build && pnpm preview --port ${port} --strictPort`,
    url: baseURL,
    timeout: 180_000,
  },
});
