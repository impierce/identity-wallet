import { fileURLToPath } from 'node:url';

import { build, type Rollup } from 'vite';

import type { Action } from '@bindings/actions/Action';
import type { AppState } from '@bindings/AppState';
import type { UserError } from '@bindings/error/UserError';
import { test as base, expect, type Page } from '@playwright/test';

// Loads the types of `window.mockBackend`.
import type {} from './mock-backend';

/** Bundles the mock backend into a single script that can run in the page before the app starts. */
async function bundleMockBackend(): Promise<string> {
  const output = (await build({
    configFile: false,
    logLevel: 'error',
    build: {
      write: false,
      minify: false,
      lib: {
        entry: fileURLToPath(new URL('./mock-backend.ts', import.meta.url)),
        formats: ['iife'],
        name: 'mockBackendScript',
      },
    },
  })) as Rollup.RollupOutput[];
  return output[0].output[0].code;
}

/** Plays the part of the Rust backend: the test decides which state follows on which action. */
export class Backend {
  constructor(
    private readonly page: Page,
    private readonly script: string,
  ) {}

  /** Opens the app like a launch does: at `/`, where the backend answers with `initialState`. */
  async launch(initialState: AppState) {
    await this.page.addInitScript((state) => (window.initialState = state), initialState);
    await this.page.addInitScript({ content: this.script });
    await this.page.goto('/');
  }

  setState(state: AppState) {
    return this.page.evaluate((state) => window.mockBackend.setState(state), state);
  }

  sendError(error: UserError) {
    return this.page.evaluate((error) => window.mockBackend.sendError(error), error);
  }

  /** Waits until the frontend dispatched `action`, and checks that it dispatched its type only once. */
  async expectAction(action: Action) {
    await expect
      .poll(() =>
        this.page.evaluate((type) => window.mockBackend.actions.filter((sent) => sent.type === type), action.type),
      )
      .toEqual([action]);
  }

  unknownCommands() {
    return this.page.evaluate(() => window.mockBackend?.unknownCommands ?? []);
  }
}

export const test = base.extend<{ backend: Backend }, { mockBackendScript: string }>({
  mockBackendScript: [
    // Playwright requires the first argument to be a destructured object.
    // eslint-disable-next-line no-empty-pattern
    async ({}, use) => use(await bundleMockBackend()),
    { scope: 'worker' },
  ],
  backend: async ({ page, mockBackendScript }, use) => {
    const pageErrors: string[] = [];
    page.on('pageerror', (error) => pageErrors.push(error.message));

    const backend = new Backend(page, mockBackendScript);
    await use(backend);

    expect(pageErrors, 'uncaught errors in the page').toEqual([]);
    expect(await backend.unknownCommands(), 'commands missing in `mock-backend.ts`').toEqual([]);
  },
});

export { expect };
