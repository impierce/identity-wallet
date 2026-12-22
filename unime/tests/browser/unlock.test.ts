import { expect, test } from './fixtures';
import { locked, unlocked } from './states';

test('opens the wallet with the password', async ({ page, backend }) => {
  await backend.launch(locked);
  const unlock = page.getByRole('button', { name: 'Unlock wallet' });
  await expect(unlock).toBeDisabled();

  await page.getByPlaceholder('Enter your password').fill('sup3rSecr3t');
  await unlock.click();
  await backend.expectAction({ type: '[Storage] Unlock', payload: { password: 'sup3rSecr3t' } });
  await backend.setState(unlocked);

  await expect(page).toHaveURL('/me');
  await expect(page.getByText('Ferris')).toBeVisible();
});

test('stays locked and explains a wrong password', async ({ page, backend }) => {
  await backend.launch(locked);

  await page.getByPlaceholder('Enter your password').fill('wrong');
  await page.getByRole('button', { name: 'Unlock wallet' }).click();
  await backend.expectAction({ type: '[Storage] Unlock', payload: { password: 'wrong' } });
  await backend.sendError({
    context: 'unlock',
    cause: 'wrong_password',
    counterparty: null,
    detail: 'Wrong Stronghold password',
  });

  await expect(page.getByText("Couldn't unlock your wallet")).toBeVisible();
  await expect(page.getByText("That password isn't right. Check it and try again.")).toBeVisible();
  await expect(page).toHaveURL('/prompt/password-required');
});
