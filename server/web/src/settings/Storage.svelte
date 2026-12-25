<script lang="ts">
  import { onMount } from 'svelte';
  import { why } from '../api.ts';
  import { useManager } from '../manager.svelte.ts';
  import { bytes } from '../words.ts';

  // The server decides by itself what it stores at home. This shows how full it is.
  const app = useManager();
  const { desk, shelf } = app;
  const disk = $derived(desk.system?.machine?.disk);
  const films = $derived(Math.min(desk.system?.library_bytes ?? 0, disk ? disk.total - disk.free : 0));
  let store = $state.raw<{ enabled: boolean; disk_usage?: number; max_bytes?: number }>();
  onMount(() => {
    desk.lookSystem().catch(app.leaving.fail);
    app.ask<NonNullable<typeof store>>('/api/v2/cache').then(c => (store = c), () => {});
  });

  let busy = $state('');
  let said = $state<Record<string, string>>({});
  async function run(what: 'rescan' | 'tmdb') {
    busy = what;
    said[what] = 'Looking…';
    try {
      if (what === 'rescan') {
        await app.ask('/api/library/rescan', {}, { patience: 600_000 });
        said[what] = 'Up to date';
      } else {
        const { updated = 0 } = await app.ask<{ updated?: number }>('/api/tmdb/sync', {}, { patience: 600_000 });
        said[what] = updated ? `${updated} updated` : 'Nothing new';
      }
      await shelf.look(true);
    } catch (e) {
      said[what] = why(e);
    }
    busy = '';
  }
</script>

{#if disk}
  <p class="num">{bytes(disk.free)}<small>free of {bytes(disk.total)}</small></p>
  <div class="disk" aria-hidden="true">
    <i class="films" style:width="{(films / disk.total) * 100}%"></i>
    <i style:width="{((disk.total - disk.free - films) / disk.total) * 100}%"></i>
  </div>
  <p class="m">{bytes(films)} of films and series, {bytes(disk.total - disk.free - films)} of everything else on this disk</p>
{/if}
<section>
  {#if store}
    <div class="line">
      <p>Stored for playback<small>The server chooses what, and makes room by itself</small></p>
      <span class="m">{store.enabled ? `${bytes(store.disk_usage)} of ${bytes(store.max_bytes)}` : 'Off'}</span>
    </div>
  {/if}
  <div class="line">
    <p>Files on the server<small role="status">{said.rescan}</small></p>
    <button class="b" disabled={!!busy} onclick={() => run('rescan')}>Look for changes</button>
  </div>
  <div class="line">
    <p>Posters and descriptions<small role="status">{said.tmdb}</small></p>
    <button class="b" disabled={!!busy} onclick={() => run('tmdb')}>Ask TMDB again</button>
  </div>
</section>

<style>
  .num {
    font-size: clamp(42px, 5.6cqw, 72px);
    font-weight: 835;
    font-stretch: 88%;
    letter-spacing: -0.045em;
  }
  .num small {
    margin-left: 12px;
    color: var(--d);
    font-size: 0.4em;
    font-weight: 650;
    letter-spacing: -0.02em;
  }
  .disk {
    display: flex;
    gap: 1px;
    height: 38px;
    margin: 18px 0 14px;
    background: var(--s2);
  }
  .disk i {
    background: var(--s3);
  }
  .disk .films {
    background: color-mix(in srgb, var(--hot) 80%, var(--g));
  }
</style>
