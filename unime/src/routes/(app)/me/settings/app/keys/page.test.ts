import '@testing-library/jest-dom';

import type { AppState } from '@bindings/AppState';
import { fireEvent, render, screen } from '@testing-library/svelte';

import { dispatch } from '$lib/dispatcher';
import { state as appState } from '$lib/stores';

import Page from './+page.svelte';

// The components' Lottie player needs a canvas, which jsdom lacks.
vi.mock('@lottiefiles/lottie-player', () => ({}));
vi.mock('$lib/dispatcher', () => ({ dispatch: vi.fn() }));
vi.mock('$lib/navigation', () => ({ useParentRoute: () => vi.fn() }));

function renderKeys(preferred_key_types: string[]) {
  appState.set({ profile_settings: { preferred_key_types } } as unknown as AppState);
  return render(Page);
}

const algorithmButton = (algorithm: string) =>
  screen.getAllByTestId('signing-algorithm').find((button) => button.textContent?.includes(algorithm))!;

describe('signing algorithms', () => {
  beforeEach(() => vi.mocked(dispatch).mockClear());

  test('marks the first enabled algorithm as preferred and the others as enabled', () => {
    renderKeys(['ES256', 'EdDSA']);

    expect(algorithmButton('ES256')).toHaveTextContent('preferred');
    expect(algorithmButton('EdDSA')).toHaveTextContent('enabled');
    expect(algorithmButton('EdDSA')).toBeEnabled();
  });

  test('shows ML-DSA-65 as a key the wallet does not sign with', async () => {
    renderKeys(['EdDSA', 'ES256']);
    const mlDsa = algorithmButton('ML-DSA-65');

    expect(mlDsa).toHaveTextContent('key only');
    expect(mlDsa).toHaveTextContent('ml-dsa-65-0');
    expect(mlDsa).toBeDisabled();

    await fireEvent.click(mlDsa);
    expect(dispatch).not.toHaveBeenCalled();
  });

  test('sets an enabled algorithm as preferred', async () => {
    renderKeys(['EdDSA', 'ES256']);

    await fireEvent.click(algorithmButton('ES256'));

    expect(dispatch).toHaveBeenCalledWith({ type: '[Keys] Set preferred key type', payload: { key_type: 'ES256' } });
  });
});
