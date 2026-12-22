import type { AppState } from '@bindings/AppState';
import type { CurrentUserPrompt } from '@bindings/user_prompt/CurrentUserPrompt';

import { empty_state } from '../../src/lib/stores';

/** A wallet with a profile, as the backend reports it before the password is entered. */
export const locked: AppState = {
  ...empty_state,
  profile_settings: {
    ...empty_state.profile_settings,
    profile: { name: 'Ferris', picture: null, theme: 'light' },
  },
  current_user_prompt: { type: 'password-required' },
};

/** The same wallet after the backend accepted the password. */
export const unlocked: AppState = {
  ...locked,
  is_unlocked: true,
  current_user_prompt: { type: 'redirect', target: 'me' },
};

type CredentialOffer = Extract<CurrentUserPrompt, { type: 'credential-offer' }>;

/** The unlocked wallet with an offer of one credential from Capella. */
export function offered(tx_code?: CredentialOffer['tx_code']): AppState {
  return {
    ...unlocked,
    current_user_prompt: {
      type: 'credential-offer',
      issuer_name: 'Capella',
      credential_configurations: {
        degree: { format: 'dc+sd-jwt', credential_metadata: { display: [{ name: 'Bachelor Degree' }] } },
      },
      tx_code,
    },
  };
}
