<script lang="ts">
  import { onMount } from 'svelte';
  import { useManager } from '../manager.svelte.ts';
  import type { Said } from '../prefs.ts';

  const app = useManager();
  const { desk, leaving } = app;
  let prefs = $state.raw<Said>();
  onMount(() => {
    desk.lookSystem().catch(leaving.fail);
    app.ask<Said>('/api/releases/prefs').then(p => (prefs = p), leaving.fail);
  });
  const services = $derived(
    desk.system
      ? ([
          ['TorBox', desk.system.torbox_ok, 'Finds releases and streams them'],
          ['TMDB', desk.system.tmdb_ok, 'Names, posters and descriptions'],
          ['DeepSeek', desk.system.deepseek_ok, 'Reads what you ask for, and helps name TorBox files'],
        ] as const)
      : [],
  );
  let busy = $state(false);
  async function turn() {
    busy = true;
    try {
      prefs = await app.ask<Said>('/api/releases/prefs', { ai: !prefs!.ai });
      app.finds.forget();
    } catch (e) {
      leaving.fail(e);
    }
    busy = false;
  }
</script>

{#each services as [name, ok, what] (name)}
  <div class="line"><p>{name}<small>{what}</small></p><span class={ok ? '' : 'm'}>{ok ? 'Has a key' : 'No key'}</span></div>
{/each}
{#if services.length}<p class="m keys">Keys are set on the server, never in the browser.</p>{/if}
{#if prefs?.ai_ready}
  <section class="line">
    <p>Use DeepSeek<small>It gets what you write about releases, searches in the old manager, and names of TorBox files. It never sees or picks releases.</small></p>
    <button class="switch" role="switch" aria-checked={prefs.ai} aria-label="Use DeepSeek" disabled={busy} onclick={turn}>{prefs.ai ? 'On' : 'Off'}</button>
  </section>
{/if}

<style>
  .keys {
    padding: 12px 0;
    font-size: 15px;
  }
  .switch {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .switch::before {
    content: '';
    width: 40px;
    height: 22px;
    background: linear-gradient(var(--d) 0 0) 3px 3px/16px 16px no-repeat var(--s3);
  }
  .switch[aria-checked='true']::before {
    background: linear-gradient(var(--g) 0 0) 21px 3px/16px 16px no-repeat var(--l);
  }
</style>
