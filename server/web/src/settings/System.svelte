<script lang="ts">
  import { onMount } from 'svelte';
  import { useManager } from '../manager.svelte.ts';
  import { ago, bytes, count, lasted } from '../words.ts';

  const app = useManager();
  const { desk, leaving } = app;
  const s = $derived(desk.system);
  const memory = $derived(s?.machine?.memory);
  let problems = $state.raw<{ at: number; kind: string; message: string }[]>();
  let open = $state(false);

  const read = async () => {
    const list = (await app.ask<{ problems?: NonNullable<typeof problems> }>('/api/v2/journal/problems')).problems ?? [];
    problems = list.sort((a, b) => b.at - a.at);
  };
  onMount(() => {
    desk.lookSystem().catch(leaving.fail);
    read().catch(leaving.fail);
  });
  async function clear() {
    try {
      await app.ask('/api/v2/journal/problems/clear', {});
      await read();
    } catch (e) {
      leaving.fail(e);
    }
  }
</script>

{#if s}
  <div class="line">
    <p>Media Core {s.version}<small>Running for {lasted(s.uptime)}</small></p>
    {#if s.update?.available}
      <a class="b" href="https://github.com/faizanxmd/media-core/releases/latest" target="_blank" rel="noopener">{s.update.latest} is out</a>
    {/if}
  </div>
{/if}
{#if problems}
  <div class="line">
    <p>{problems.length ? count(problems.length, 'recent problem') : 'No recent problems'}</p>
    {#if problems.length}<button class="b" aria-expanded={open} onclick={() => (open = !open)}>Problems {open ? '−' : '＋'}</button>{/if}
  </div>
  {#if open && problems.length}
    <ul>
      {#each problems.slice(0, 40) as p, n (n)}<li><span class="m">{ago(p.at)}</span>{p.message}</li>{/each}
    </ul>
    <button class="x" onclick={clear}>Clear</button>
  {/if}
{/if}
{#if memory}
  <div class="line">
    <p>The machine</p>
    <span class="m">Memory {bytes(memory.total - memory.available)} of {bytes(memory.total)} · Processor {Math.round(s?.machine?.cpu ?? 0)}%</span>
  </div>
{/if}
<div class="line"><p>How playing went</p><a class="b" href="/old#settings/playback">Open in the old manager</a></div>

<style>
  ul {
    padding: 4px 0 10px;
    list-style: none;
    font-size: 15px;
  }
  li {
    display: grid;
    grid-template-columns: 130px 1fr;
    gap: 16px;
    padding: 6px 0;
    overflow-wrap: anywhere;
  }
</style>
