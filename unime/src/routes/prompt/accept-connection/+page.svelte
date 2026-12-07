<script lang="ts">
  import { onDestroy, onMount } from 'svelte';

  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import LL from '$i18n/i18n-svelte';

  import { debug } from '@tauri-apps/plugin-log';

  import { Button, Image, PaddedIcon, TopNavBar } from '$lib/components';
  import { isMockPrompt, resolveAcceptConnectionPrompt } from '$lib/dev/mocks/resolve';
  import { dispatch } from '$lib/dispatcher';
  import { PlugsConnectedFillIcon, ShieldCheckRegularIcon, WarningCircleFillIcon } from '$lib/icons';
  import { cancelUserFlow, useBackNavigation } from '$lib/navigation';
  import { state as appState, error } from '$lib/stores';
  import { formatRelativeDateTime, hash } from '$lib/utils';
  import { countInteractions } from '$lib/utils/history';
  import { hostname } from '$lib/utils/url';

  import CertificationCard from './CertificationCard.svelte';
  import CertificationsSummary from './CertificationsSummary.svelte';
  import DomainName from './DomainName.svelte';
  import DomainPill from './DomainPill.svelte';
  import EcosystemCard from './EcosystemCard.svelte';
  import EcosystemsSummary from './EcosystemsSummary.svelte';
  import SectionHeader from './SectionHeader.svelte';

  // How many certifications or ecosystems to show before linking to the full list.
  const PREVIEW_COUNT = 3;

  let loading = false;

  let prompt = resolveAcceptConnectionPrompt(page.url, $appState)!;
  $: {
    const next = resolveAcceptConnectionPrompt(page.url, $appState);
    if (next) prompt = next;
  }

  $: ({ client_metadata, connection_data, domain_validation } = prompt);
  $: ({ client_name, logo_uri, connection_url } = client_metadata);

  $: certifications = prompt.linked_verifiable_presentations ?? [];

  $: ecosystems = prompt.ecosystems ?? [];

  $: profile_settings = $appState.profile_settings;
  // The party being connected to, which is what belongs beside the validation pill — not
  // `redirect_uri`, which is only where the response is sent afterwards. `hostname` returns
  // `undefined` on a URL it cannot parse, where a raw `new URL()` would take the page down.
  $: domain = hostname(connection_url);
  $: imageId = logo_uri ? hash(logo_uri) : '_';

  // For DEV previews only: `?mock=` renders a fixture instead of a real prompt.
  $: isMock = isMockPrompt(page.url, $appState);

  onMount(() => {
    if ($appState.dev_mode !== 'Off' && domain_validation.message) {
      debug(`Domain validation (${domain_validation.status}): ${domain_validation.message}`);
    }
  });

  // Going back rejects the connection request, just like the "Reject" button (which is disabled while loading).
  const reject = useBackNavigation(() => {
    if (loading) return;
    if (isMock) goto('/me', { replaceState: true });
    else cancelUserFlow();
  });

  // Release the buttons on error. Cancelling the flow is the layout's job.
  const unsubscribe = error.subscribe((err) => {
    if (err) loading = false;
  });

  onDestroy(unsubscribe);
</script>

<div class="safe-area-height flex hide-scrollbar flex-col items-stretch overflow-y-auto bg-silver dark:bg-navy">
  <TopNavBar
    title={$LL.SCAN.CONNECTION_REQUEST.NAVBAR_TITLE()}
    on:back={reject}
    disabled={loading}
    class="sticky top-0 z-10"
  />

  <div class="flex grow flex-col items-center space-y-6 p-4">
    {#if logo_uri}
      <div class="flex h-[75px] w-[75px] items-center justify-center">
        <Image
          id={imageId}
          iconFallback="BankLight"
          isTempAsset={true}
          imgClass="size-full rounded-3xl bg-transparent object-contain"
        />
      </div>
    {:else}
      <PaddedIcon icon={PlugsConnectedFillIcon} />
    {/if}
    <div class="text-center">
      <p class="text-[22px]/[30px] font-semibold text-slate-700 dark:text-grey">
        {client_name}
      </p>
      {#if domain}
        <DomainName {domain} status={domain_validation.status} class="pt-[10px]" />
      {/if}
      <div class="flex justify-center pt-[6px]">
        <DomainPill status={domain_validation.status} />
      </div>
    </div>

    <div class="w-full space-y-3">
      <!-- An OID4VCI issuer without a DID document: no DID yet, bound to the DID that signs its credential (ADR 0005).
           A verifier identified by its Entity Identifier has no DID either, but is authenticated by it (ADR 0007). -->
      {#if client_metadata.client_id === null && !client_metadata.identified_by_entity_id}
        <div
          class="flex w-full items-center rounded-xl border border-slate-200 bg-white p-4 dark:border-slate-600 dark:bg-dark"
        >
          <span class="mr-4 h-6 w-6">
            <WarningCircleFillIcon class="h-6 w-6 text-amber-500" />
          </span>
          <div class="flex flex-col">
            <p class="text-[13px]/[24px] font-medium text-slate-800 dark:text-grey">
              {$LL.SCAN.CONNECTION_REQUEST.UNVERIFIED_IDENTITY_TITLE()}
            </p>
            <p class="text-[12px]/[20px] font-medium text-slate-500 dark:text-slate-300">
              {$LL.SCAN.CONNECTION_REQUEST.UNVERIFIED_IDENTITY_DESCRIPTION()}
            </p>
          </div>
        </div>
      {/if}

      {#if !connection_data}
        <div
          class="flex w-full items-center rounded-xl border border-slate-200 bg-white p-4 dark:border-slate-600 dark:bg-dark"
        >
          <span class="mr-4 h-6 w-6">
            <WarningCircleFillIcon class="h-6 w-6 text-amber-500" />
          </span>
          <div class="flex flex-col">
            <p class="text-[13px]/[24px] font-medium text-slate-800 dark:text-grey">
              {$LL.SCAN.CONNECTION_REQUEST.TITLE()}
            </p>
            <p class="text-[12px]/[20px] font-medium text-slate-500 dark:text-slate-300">
              {$LL.SCAN.CONNECTION_REQUEST.DESCRIPTION()}
            </p>
          </div>
        </div>
      {/if}

      <!-- Connected previously, interactions counter -->
      {#if connection_data}
        <div
          class="flex w-full items-center rounded-xl border border-slate-200 bg-white p-4 dark:border-slate-600 dark:bg-dark"
        >
          <span class="mr-4 h-6 w-6 shrink-0">
            <ShieldCheckRegularIcon class="h-6 w-6 text-primary" />
          </span>
          <div class="flex min-w-0 grow flex-col">
            <p class="text-[13px]/[24px] font-medium text-slate-800 dark:text-grey">
              {$LL.SCAN.CONNECTION_REQUEST.KNOWN_CONNECTION()}
            </p>
            <p class="text-[12px]/[20px] font-medium text-slate-500 dark:text-slate-300">
              {$LL.SCAN.CONNECTION_REQUEST.FIRST_INTERACTION({
                duration: formatRelativeDateTime(connection_data.first_interacted_at, profile_settings.locale, {
                  capitalize: false,
                }),
              })}
            </p>
            <p class="text-[12px]/[20px] font-medium text-slate-500 dark:text-slate-300">
              {$LL.SCAN.CONNECTION_REQUEST.LAST_INTERACTION({
                duration: formatRelativeDateTime(connection_data.last_interacted_at, profile_settings.locale, {
                  capitalize: false,
                }),
              })}
            </p>
          </div>
          <div class="ml-4 flex shrink-0 flex-col items-center">
            <p class="text-[12px]/[20px] font-medium text-slate-500 dark:text-slate-300">
              {$LL.SCAN.CONNECTION_REQUEST.INTERACTIONS()}
            </p>
            <p class="text-[22px]/[30px] font-semibold text-slate-800 dark:text-grey">
              {countInteractions(connection_data.interactions).total}
            </p>
          </div>
        </div>
      {/if}
    </div>

    <!-- Certifications, sourced from the linked verifiable presentations. -->
    {#if certifications.length > 0}
      <section class="w-full">
        {#if connection_data}
          <CertificationsSummary {certifications} />
        {:else}
          <SectionHeader
            title={$LL.SCAN.CONNECTION_REQUEST.CERTIFICATIONS()}
            href={certifications.length > PREVIEW_COUNT
              ? `/prompt/accept-connection/certifications${page.url.search}`
              : undefined}
          />
          <div class="space-y-2">
            {#each certifications.slice(0, PREVIEW_COUNT) as certification}
              <CertificationCard {certification} />
            {/each}
          </div>
        {/if}
      </section>
    {/if}

    <!-- Mirrors the certifications section: collapsed on a known connection, listed on a new one. -->
    {#if ecosystems.length > 0}
      <section class="w-full">
        {#if connection_data}
          <EcosystemsSummary {ecosystems} />
        {:else}
          <SectionHeader
            title={$LL.SCAN.CONNECTION_REQUEST.ECOSYSTEMS()}
            href={ecosystems.length > PREVIEW_COUNT
              ? `/prompt/accept-connection/ecosystems${page.url.search}`
              : undefined}
          />
          <div class="space-y-2">
            {#each ecosystems.slice(0, PREVIEW_COUNT) as ecosystem, index (index)}
              <EcosystemCard {ecosystem} {index} />
            {/each}
          </div>
        {/if}
      </section>
    {/if}
  </div>

  <div class="sticky bottom-0 flex flex-col space-y-[10px] rounded-t-2xl bg-white p-6 dark:bg-dark">
    <Button
      label={$LL.SCAN.CONNECTION_REQUEST.ACCEPT()}
      on:click={() => {
        // In a mock preview there is no backend to answer, so leaving `loading` set would
        // spin forever. Only latch it when a real dispatch is on its way.
        if (isMock) return;
        loading = true;
        if (!isMock) {
          dispatch({
            type: '[Authenticate] Connection accepted',
          });
        }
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
