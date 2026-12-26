<script lang="ts">
  import { TopNavBar } from '$lib/components';
  import { dispatch } from '$lib/dispatcher';
  import { InfoRegularIcon } from '$lib/icons';
  import { useParentRoute } from '$lib/navigation';
  import { state } from '$lib/stores';

  const navigateUp = useParentRoute('/me/settings/app');

  // The algorithms the wallet signs with in OpenID4VC, most preferred first.
  $: enabled_algorithms = $state.profile_settings.preferred_key_types;
  $: preferred_key_type = enabled_algorithms.at(0);

  interface Key {
    algorithm: string;
    key_type: string;
    key_id: string; // The id of the key in the Stronghold vault
  }

  const keys: Key[] = [
    { algorithm: 'EdDSA', key_type: 'Ed25519', key_id: 'ed25519-0' },
    { algorithm: 'ES256', key_type: 'P-256', key_id: 'es256-0' },
    // Post-quantum (FIPS 204). The wallet holds the key, but the OpenID4VC library signs only with the algorithms of
    // `jsonwebtoken`, which has no ML-DSA, so the backend does not enable it for signing yet.
    { algorithm: 'ML-DSA-65', key_type: 'ML-DSA-65 (post-quantum)', key_id: 'ml-dsa-65-0' },
  ];
</script>

<TopNavBar on:back={navigateUp} title={'Manage keys'} class="sticky top-0 z-10" />

<div class="flex flex-col space-y-[15px] bg-silver px-4 py-5 dark:bg-navy">
  <div class="flex flex-col space-y-[10px]">
    <p class="text-[14px]/[22px] font-medium text-slate-500 dark:text-slate-300">Signing algorithms</p>
    {#each keys as key (key.key_id)}
      {@const enabled = enabled_algorithms.includes(key.algorithm)}
      <button
        class={`rounded-xl border bg-white p-4 dark:bg-dark ${key.algorithm === preferred_key_type ? 'border-primary ring-1 ring-primary' : 'border-slate-200 dark:border-slate-600'}`}
        on:click={() =>
          enabled && dispatch({ type: '[Keys] Set preferred key type', payload: { key_type: key.algorithm } })}
        disabled={!enabled}
        data-testid="signing-algorithm"
      >
        <div class="flex h-7 items-center justify-between">
          <div class="flex items-center">
            <p class={`text-base font-semibold ${enabled ? 'text-slate-800 dark:text-grey' : 'text-slate-400'}`}>
              {key.algorithm}
            </p>
          </div>
          {#if key.algorithm === preferred_key_type}
            <div class="flex items-center space-x-1 rounded-full bg-ex-blue-2 px-2 py-1 dark:bg-primary">
              <p class="text-[12px]/[20px] font-medium text-secondary dark:text-dark">preferred</p>
            </div>
          {:else if enabled}
            <div class="flex items-center space-x-1 rounded-full bg-silver px-2 py-1 dark:bg-navy">
              <p class="text-[12px]/[20px] font-medium text-slate-500 dark:text-slate-300">enabled</p>
            </div>
          {:else}
            <div class="flex items-center space-x-1 rounded-full bg-silver px-2 py-1 dark:bg-navy">
              <p class="text-[12px]/[20px] font-medium text-slate-500 dark:text-slate-300">key only</p>
            </div>
          {/if}
        </div>
        <div class="flex items-center justify-between space-x-4 pt-4">
          <p class="text-left text-[12px]/[20px] font-medium text-slate-500 dark:text-slate-300">{key.key_type}</p>
          <p class="text-right font-mono text-[11px]/[14px] font-medium break-all text-slate-500 dark:text-slate-300">
            {key.key_id}
          </p>
        </div>
      </button>
    {/each}
  </div>

  <div class="flex w-full items-center rounded-lg bg-white px-4 py-4 dark:bg-dark">
    <span class="mr-4 h-6 w-6">
      <InfoRegularIcon class="h-6 w-6 text-primary" />
    </span>
    <div class="flex flex-col">
      <p class="text-[13px]/[24px] font-medium text-slate-800 dark:text-grey">Developer info</p>
      <ul class="ml-3 list-disc text-[12px]/[20px] font-medium text-slate-500 dark:text-slate-300">
        <li>All keys are generated once on profile creation; keys added in later versions at the next unlock.</li>
        <li>Enabled algorithms sign OpenID4VC requests, proofs and presentations.</li>
        <li>
          "Key only": the wallet holds the key, but does not sign with it yet. ML-DSA needs support in the OpenID4VC
          library first.
        </li>
        <li>Only one key per type is currently supported.</li>
        <li>
          UniMe will automatically select the key type based on the server capabilities, but respect your preference if
          there's multiple matches.
        </li>
      </ul>
    </div>
  </div>
</div>
