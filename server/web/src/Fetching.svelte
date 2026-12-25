<script lang="ts">
  import { useManager } from './manager.svelte.ts';

  // Only while TorBox fetches a release of this.
  let { of }: { of: string } = $props();
  const { desk } = useManager();
  const list = $derived(desk.fetching.filter(f => f.of === of));
</script>

{#each list as f (f.torrent)}
  {const done = $derived(desk.progress(f))}
  <div class="line">
    <p>TorBox is fetching it{#if done !== undefined}<small>{done}%</small>{/if}</p>
    <div class="prog" role="progressbar" aria-label="Fetched" aria-valuenow={done}><i style:width="{done ?? 0}%"></i></div>
  </div>
{/each}

<style>
  .prog {
    flex: 0 1 300px;
  }
</style>
