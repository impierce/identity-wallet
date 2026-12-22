<script lang="ts">
  import { onDestroy } from 'svelte';

  import LL from '$i18n/i18n-svelte';
  import { PinInput } from 'melt/builders';

  import type { CurrentUserPrompt } from '@bindings/user_prompt/CurrentUserPrompt';

  import { Button, Checkbox, Image, ListItemCard, PaddedIcon, TopNavBar } from '$lib/components';
  import { dispatch } from '$lib/dispatcher';
  import { DownloadSimpleFillIcon } from '$lib/icons';
  import { cancelUserFlow, useBackNavigation } from '$lib/navigation';
  import { state as appState, error, pendingInteraction } from '$lib/stores';
  import { hash } from '$lib/utils';
  import { fillPinInput } from '$lib/utils/pinInput';

  // TypeScript does not know that the `current_user_prompt` is of type `credential-offer`.
  // Extract the type from `CurrentUserPrompt`.
  type IsCredentialOfferPrompt<T> = T extends { type: 'credential-offer' } ? T : never;
  type CredentialOfferPrompt = IsCredentialOfferPrompt<CurrentUserPrompt>;

  const { credential_configurations, issuer_name, logo_uri, tx_code } =
    $appState.current_user_prompt as CredentialOfferPrompt;

  // let credential_configurations: Record<string, CredentialConfiguration> =
  //   $state.current_user_prompt?.credential_configurations;

  let all_credential_configuration_ids: string[] = Object.keys(credential_configurations);

  let loading = $state(false);

  const imageId = logo_uri ? hash(logo_uri) : '_';

  const numeric = (tx_code?.input_mode ?? 'numeric') === 'numeric';

  // One box per character fits up to six boxes; a longer code, or one without a length, gets a single field.
  const useBoxes = !!tx_code?.length && tx_code.length <= 6;

  const pinInput = new PinInput({
    type: numeric ? 'numeric' : 'text',
    maxLength: tx_code?.length ?? 6,
    placeholder: '',
    onPaste: (text) => fillPinInput(pinInput, text),
  });

  let fieldValue = $state('');

  const txCodeValue = $derived(useBoxes ? pinInput.value : fieldValue);

  // Lengths count characters, not UTF-16 code units, so a character outside the BMP (an emoji) counts once.
  const complete = $derived(tx_code?.length ? [...txCodeValue].length === tx_code.length : txCodeValue.length > 0);

  // Going back rejects the offer, just like the "Reject" button (which is disabled while loading).
  const reject = useBackNavigation(() => {
    if (!loading) cancelUserFlow();
  });

  // When an error is received, cancel the flow and redirect to the "me" page
  const unsubscribe = error.subscribe((err) => {
    if (err) {
      loading = false;
      dispatch({ type: '[User Flow] Cancel', payload: { redirect: 'me' } });
    }
  });

  onDestroy(() => {
    unsubscribe();
    // We skip clearing the temp assets folder here so that assets are not cleared prematurely during the interactive
    // authorization flow.
    // dispatch({ type: '[User Flow] Cancel', payload: {} });
  });
</script>

<div class="safe-area-height flex flex-col items-stretch overflow-y-auto bg-silver dark:bg-navy">
  <TopNavBar
    title={$LL.SCAN.CREDENTIAL_OFFER.NAVBAR_TITLE()}
    on:back={reject}
    disabled={loading}
    class="sticky top-0 z-10"
  />

  <div class="flex grow flex-col items-center justify-center space-y-6 p-4">
    {#if logo_uri}
      <div class="flex h-[75px] w-[75px] items-center justify-center">
        <Image id={imageId} isTempAsset={true} imgClass="size-full rounded-3xl bg-transparent object-contain" />
      </div>
    {:else}
      <PaddedIcon icon={DownloadSimpleFillIcon} />
    {/if}
    <p class="text-[22px]/[30px] font-semibold text-slate-700 dark:text-grey">
      {issuer_name}
    </p>

    <p class="w-full text-center text-[13px]/[24px] font-medium text-slate-500 dark:text-slate-300">
      {$LL.SCAN.CREDENTIAL_OFFER.DESCRIPTION()}
    </p>

    <div
      class="mt-3 w-full rounded-[20px] border border-slate-200 bg-white p-[10px] dark:border-slate-600 dark:bg-dark"
    >
      {#each Object.entries(credential_configurations) as [credential_configuration_id, credential_configuration]}
        <!-- TODO: bug: long list is not correctly displayed -->
        <ListItemCard
          id={hash(credential_configuration.credential_metadata?.display?.at(0)?.logo?.uri ?? '')}
          title={credential_configuration.credential_metadata?.display?.at(0)?.name ?? credential_configuration_id}
          isTempAsset={true}
        >
          <div slot="right" class="mr-2">
            <Checkbox checked={true} disabled={true} />
          </div>
        </ListItemCard>
      {/each}
    </div>

    <!-- Transaction code -->
    {#if tx_code}
      <div class="w-full">
        <p class="w-full text-center text-[13px]/[24px] font-medium text-slate-500 dark:text-slate-300">
          {$LL.SCAN.CREDENTIAL_OFFER.TX_CODE_REQUIRED()}
        </p>
        {#if tx_code.description}
          <p class="w-full text-center text-[13px]/[24px] font-medium text-slate-800 dark:text-grey">
            {tx_code.description}
          </p>
        {/if}

        {#if useBoxes}
          <div {...pinInput.root} class="mt-6 flex items-center justify-center gap-2 font-mono">
            {#each pinInput.inputs as input}
              <input
                {...input}
                class="size-12 rounded-xl border border-slate-300 bg-background-alt text-center text-2xl font-semibold text-text-alt outline-hidden focus:border-primary disabled:cursor-not-allowed dark:border-slate-500"
              />
            {/each}
          </div>
        {:else}
          <input
            class="mt-6 w-full rounded-xl border border-slate-300 bg-background-alt px-3 py-3 text-[14px]/[22px] font-medium text-slate-800 dark:border-slate-600 dark:text-grey"
            placeholder={$LL.SCAN.CREDENTIAL_OFFER.TX_CODE_PLACEHOLDER()}
            inputmode={numeric ? 'numeric' : 'text'}
            autocomplete="one-time-code"
            value={fieldValue}
            oninput={(event) => {
              // A numeric code only takes digits, also when pasted or autofilled. The length limit applies after
              // the non-digits are gone: a native `maxlength` would cut a pasted "1234 5678" to "1234 567" first.
              const raw = event.currentTarget.value;
              const characters = [...(numeric ? raw.replace(/\D/g, '') : raw)];
              const value = characters.slice(0, tx_code.length || undefined).join('');
              event.currentTarget.value = value;
              fieldValue = value;
            }}
          />
        {/if}
      </div>
    {/if}
  </div>

  <!-- `sticky` is relative to the nearest scrolling ancestor, which is the enclosing `div` above and not the viewport. -->
  <div class="sticky bottom-0 left-0 flex flex-col space-y-[10px] rounded-t-2xl bg-white p-6 dark:bg-dark">
    <Button
      label={$LL.SCAN.CREDENTIAL_OFFER.ACCEPT()}
      disabled={tx_code && !complete}
      on:click={() => {
        loading = true;
        pendingInteraction.set({ kind: 'issuance', counterparty: issuer_name, txCodeEntered: !!tx_code });
        dispatch({
          type: '[Credential Offer] Selected',
          payload: {
            credential_configuration_ids: all_credential_configuration_ids,
            tx_code: tx_code ? txCodeValue : undefined,
          },
        });
      }}
      {loading}
    />
    <Button label={$LL.REJECT()} variant="secondary" on:click={reject} disabled={loading} />
  </div>
</div>

<style>
  .safe-area-height {
    height: calc(100vh - var(--safe-area-inset-top) - var(--safe-area-inset-bottom));
  }
</style>
