import type { Action } from '@bindings/actions/Action';
import type { AppState } from '@bindings/AppState';
import type { UserError } from '@bindings/error/UserError';
import { emit } from '@tauri-apps/api/event';
import { mockIPC } from '@tauri-apps/api/mocks';

/**
 * Stands in for the Rust backend. Bundled by `fixtures.ts` and run in the page before the app starts, so it must not
 * import anything from the app itself.
 */
export interface MockBackend {
  /** Every action the frontend dispatched, oldest first. */
  actions: Action[];
  /** Commands the frontend invoked that this mock does not know. */
  unknownCommands: string[];
  setState(state: AppState): Promise<void>;
  sendError(error: UserError): Promise<void>;
}

declare global {
  interface Window {
    mockBackend: MockBackend;
    initialState: AppState;
  }
}

let state = window.initialState;

const backend: MockBackend = {
  actions: [],
  unknownCommands: [],
  setState: async (newState) => {
    state = newState;
    await emit('state-changed', state);
  },
  sendError: (error) => emit('error', error),
};

window.mockBackend = backend;
window.__TAURI_OS_PLUGIN_INTERNALS__ = {
  eol: '\n',
  os_type: 'android',
  platform: 'android',
  family: 'unix',
  version: '16',
  arch: 'aarch64',
  exe_extension: '',
};

mockIPC(
  async (command, args) => {
    if (command === 'handle_action') {
      const { action } = args as { action: Action };
      backend.actions.push(action);
      if (action.type === '[App] Get state') await emit('state-changed', state);
      return;
    }

    switch (command) {
      case 'plugin:log|log':
        return;
      // The app was not opened with a deep link.
      case 'plugin:deep-link|get_current':
        return null;
      // No logos on disk: the app falls back to its icons.
      case 'plugin:path|resolve_directory':
        return '/app-data';
      case 'plugin:path|join':
        return (args as { paths: string[] }).paths.join('/');
      case 'plugin:fs|exists':
        return false;
      default:
        backend.unknownCommands.push(command);
        throw new Error(`${command} is not mocked`);
    }
  },
  { shouldMockEvents: true },
);
