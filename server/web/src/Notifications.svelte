<script lang="ts">
  import { live, type Job } from './desk.svelte.ts';
  import { useManager } from './manager.svelte.ts';
  import Pairing from './Pairing.svelte';
  import { bytes } from './words.ts';

  const app = useManager();
  const { desk, leaving } = app;

  $effect(() => {
    desk.watched = true;
    desk.lookTorBox().catch(() => {});
    return () => (desk.watched = false);
  });

  const running = $derived(desk.jobs.filter(live));
  const over = $derived(desk.jobs.some(j => !live(j)));
  // Those somebody asked for here have their own name; the rest are called what TorBox calls them.
  const coming = $derived([
    ...desk.fetching.map(f => ({ id: f.torrent, name: f.name, href: `/${f.href}`, done: desk.progress(f) })),
    ...(desk.torrents ?? [])
      .filter(t => !t.ready && !desk.fetching.some(f => f.torrent === t.id))
      .map(t => ({ id: t.id, name: t.name, href: '', done: Math.floor(t.progress * 100) })),
  ]);
  const quiet = $derived(!desk.news && !running.length && !coming.length);

  const called = (j: Job) =>
    [j.title || 'Download', j.season && `season ${j.season}${j.episode ? ` episode ${j.episode}` : ''}`].filter(Boolean).join(', ');
  const percent = (j: Job) => (j.total_bytes ? Math.min(100, Math.floor((j.done_bytes * 100) / j.total_bytes)) : 0);
  const STATE = { queued: 'Waiting', downloading: 'Saving to the server', paused: 'Paused', placing: 'Moving into the library' };

  let busy = $state('');
  async function act(j: Job, what: 'pause' | 'resume' | 'cancel' | 'retry') {
    busy = j.id;
    try {
      await app.ask(`/api/jobs/${encodeURIComponent(j.id)}/${what}`, {});
      await desk.lookJobs();
    } catch (e) {
      leaving.fail(e);
    }
    busy = '';
  }
  async function clear() {
    try {
      await app.ask('/api/clear', {});
      await desk.lookJobs();
    } catch (e) {
      leaving.fail(e);
    }
  }
</script>

<div class="page">
  <h1 tabindex="-1">{quiet && desk.system ? 'Nothing needs you' : 'Notifications'}</h1>
  <Pairing />
  {#each desk.warnings as [what, more] (what)}
    <div class="line"><p>{what}<small>{more}</small></p></div>
  {/each}
  {#each desk.failed as j (j.id)}
    <div class="line">
      <p>{called(j)} wasn’t saved to the server<small class="warn">{j.error || 'The download failed'}</small></p>
      <button class="b get" disabled={busy === j.id} onclick={() => act(j, 'retry')}>Try again</button>
    </div>
  {/each}
  {#if coming.length}
    <section>
      <h2>TorBox is fetching</h2>
      {#each coming as t (t.id)}
        <div class="line">
          <p>{#if t.href}<a href={t.href}>{t.name}</a>{:else}{t.name}{/if}{#if t.done !== undefined}<small>{t.done}%</small>{/if}</p>
          <div class="prog" role="progressbar" aria-label={t.name} aria-valuenow={t.done}><i style:width="{t.done ?? 0}%"></i></div>
        </div>
      {/each}
    </section>
  {/if}
  {#if running.length}
    <section>
      <h2>Downloads</h2>
      {#each running as j (j.id)}
        <div class="line">
          <p>{called(j)}<small>{STATE[j.state as keyof typeof STATE]}, {percent(j)}%{j.total_bytes ? ` of ${bytes(j.total_bytes)}` : ''}</small></p>
          <div class="prog" role="progressbar" aria-label={called(j)} aria-valuenow={percent(j)}><i style:width="{percent(j)}%"></i></div>
          {#if j.state !== 'placing'}
            <button class="b" disabled={busy === j.id} onclick={() => act(j, j.state === 'paused' ? 'resume' : 'pause')}>{j.state === 'paused' ? 'Resume' : 'Pause'}</button>
            <button class="x" disabled={busy === j.id} onclick={() => act(j, 'cancel')}>Cancel</button>
          {/if}
        </div>
      {/each}
    </section>
  {/if}
  {#if over}<button class="x" onclick={clear}>Clear finished and failed downloads</button>{/if}
</div>

<style>
  .prog {
    flex: 0 1 300px;
  }
  a {
    text-decoration: underline;
    text-underline-offset: 3px;
  }
</style>
