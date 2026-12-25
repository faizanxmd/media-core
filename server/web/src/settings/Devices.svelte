<script lang="ts">
  import { onMount } from 'svelte';
  import { KIND, type Device } from '../desk.svelte.ts';
  import { useManager } from '../manager.svelte.ts';
  import Pairing from '../Pairing.svelte';
  import { ago } from '../words.ts';

  const app = useManager();
  const { desk, leaving } = app;
  let asked = $state('');
  let adding = $state(false);
  onMount(() => void desk.lookDevices().catch(leaving.fail));

  async function remove(d: Device) {
    // It has to be paired again afterwards, so this one asks.
    if (asked !== d.id) return (asked = d.id);
    asked = '';
    try {
      await app.ask(`/api/devices/${encodeURIComponent(d.id)}/revoke`, {});
      leaving.say({ text: `${d.name} removed` });
      await desk.lookDevices();
    } catch (e) {
      leaving.fail(e);
    }
  }
</script>

<Pairing />
{#each desk.devices ?? [] as d (d.id)}
  <div class="line">
    <p>
      {d.name}
      <small>{[KIND[d.kind] ?? d.kind, d.role === 'admin' && 'admin', d.seen && `seen ${ago(d.seen)}`].filter(Boolean).join(', ')}</small>
      {#if asked === d.id}<small class="warn">It has to be paired again to come back.</small>{/if}
    </p>
    {#if asked === d.id}<button class="x" onclick={() => (asked = '')}>Keep</button>{/if}
    <button class={['b', { get: asked === d.id }]} aria-label="Remove {d.name}" onclick={() => remove(d)}>{asked === d.id ? 'Remove anyway' : 'Remove'}</button>
  </div>
{/each}
<div class="line">
  <p>Another device{#if adding}<small>Open Media Core on it. It shows a code and asks to join here.</small>{/if}</p>
  <button class="b" aria-expanded={adding} onclick={() => (adding = !adding)}>Add {adding ? '−' : '＋'}</button>
</div>
