import type { InteractionOutcome } from '@bindings/interaction_result/InteractionOutcome';

import { expect, test } from './fixtures';
import { offered, unlocked } from './states';

/** The backend's answer to an accepted offer: back to "Me", with the outcome in a sheet. */
const answered = (outcome: InteractionOutcome) => ({
  ...unlocked,
  interaction_result: { kind: 'issuance' as const, counterparty: 'Capella', outcome, continue_to: null },
});

test.beforeEach(async ({ page, backend }) => {
  await backend.launch(unlocked);
  await expect(page).toHaveURL('/me');
});

test('accepts an offer and shows that the credential arrived', async ({ page, backend }) => {
  await backend.setState(offered());
  await expect(page).toHaveURL('/prompt/credential-offer');
  await expect(page.getByText('Capella')).toBeVisible();
  await expect(page.getByText('Bachelor Degree')).toBeVisible();

  await page.getByRole('button', { name: 'Accept credentials' }).click();
  await backend.expectAction({
    type: '[Credential Offer] Selected',
    payload: { credential_configuration_ids: ['degree'] },
  });
  await expect(page.getByText('Requesting from Capella…')).toBeVisible();

  await backend.setState(answered({ status: 'approved' }));
  await expect(page.getByText('Your new credential from Capella is in your wallet.')).toBeVisible();
  await expect(page).toHaveURL('/me');
});

test('sends the transaction code and explains when the issuer refuses it', async ({ page, backend }) => {
  await backend.setState(offered({ input_mode: 'numeric', length: 4 }));
  const accept = page.getByRole('button', { name: 'Accept credentials' });
  await expect(accept).toBeDisabled();

  await page.getByRole('textbox').first().click();
  // The code boxes move the focus in a timeout after each digit, so digits typed without any delay get lost.
  await page.keyboard.type('1234', { delay: 50 });
  await accept.click();
  await backend.expectAction({
    type: '[Credential Offer] Selected',
    payload: { credential_configuration_ids: ['degree'], tx_code: '1234' },
  });

  await backend.setState(
    answered({ status: 'rejected', error_code: 'invalid_grant', error_description: null, http_status: 400 }),
  );
  await expect(page.getByText("Capella didn't issue this")).toBeVisible();
  await expect(page.getByText("That code isn't right, or the offer has expired.")).toBeVisible();
});

test('rejects an offer and returns to the wallet', async ({ page, backend }) => {
  await backend.setState(offered());
  await page.getByRole('button', { name: 'Reject' }).click();

  await backend.expectAction({ type: '[User Flow] Cancel', payload: { redirect: 'me' } });
  await backend.setState(unlocked);
  await expect(page).toHaveURL('/me');
});
