<script lang="ts">
  import { why } from './api.ts';
  import type { Grabbed } from './desk.svelte.ts';
  import { useManager } from './manager.svelte.ts';
  import { packs, type Listed } from './releases.ts';
  import { shortHdr, type Season } from './titles.ts';

  // Releases with a whole season in them. The index only knows episodes, so these are the ones it
  // lists for the first and for the last.
  interface Props {
    tmdb?: number;
    season: Season;
    seasons: Season[];
    name: string;
    year?: number;
  }
  let { tmdb, season, seasons, name, year }: Props = $props();
  const app = useManager();
  const { leaving, desk } = app;

  const SOME = 8;
  let found = $state.raw<Listed[]>();
  let trouble = $state('');
  let getting = $state('');
  let all = $state(false);
  let tries = $state(0);

  $effect(() => {
    void tries;
    const left = new AbortController();
    trouble = '';
    look(left.signal).then(
      p => !left.signal.aborted && (found = p),
      e => !left.signal.aborted && (trouble = why(e)),
    );
    return () => left.abort();
  });

  async function look(signal: AbortSignal) {
    const listed = async (of: number, episode: number) =>
      (await app.ask<{ releases: Listed[] }>(`/api/torbox/discover?kind=show&tmdb=${tmdb}&season=${of}&episode=${episode}`, undefined, { signal })).releases;
    const [first, last] = await Promise.all([listed(season.number, 1), season.episodes > 1 ? listed(season.number, season.episodes) : undefined]);
    if (!packs(first, last ?? first, []).length) return [];
    const beside = seasons.filter(s => Math.abs(s.number - season.number) === 1);
    return packs(first, last ?? first, (await Promise.all(beside.map(s => listed(s.number, 1)))).flat());
  }

  async function get(p: Listed) {
    getting = p.hash;
    const grab = { hash: p.hash, mode: 'stream', kind: 'show', tmdb, title: name, year: year ?? 0 };
    const what = `${name}, season ${season.number}`;
    try {
      await leaving.finish();
      const g = await app.ask<Grabbed>('/api/torbox/grab', grab, { patience: 120_000 });
      if (g.ready) {
        leaving.say({ text: `${what} added` });
        await app.changed();
        if (!g.title_id) setTimeout(app.changed, 4000);
      } else {
        desk.fetch({ torrent: g.torrent_id, of: `show:${tmdb}:${season.number}`, name: what, href: location.hash, grab, prefer: false });
        leaving.say({ text: 'TorBox is fetching it. It appears here once it is ready.' });
      }
    } catch (e) {
      leaving.say({ text: why(e), bad: true });
    }
    getting = '';
  }
</script>

<h2>Season packs</h2>
{#if trouble}
  <div class="hint" role="alert"><p>{trouble}</p><button class="b" onclick={() => tries++}>Try again</button></div>
{:else if !found}
  <p class="hint" role="status">Finding season packs…</p>
{:else if !found.length}
  <p class="hint" role="status">No packs found. Single episodes may still be there.</p>
{:else}
  <ul>
    {#each all ? found : found.slice(0, SOME) as p (p.hash)}
      <li class="line">
        <p>
          {[p.resolution, shortHdr(p.hdr)].filter(Boolean).join(' · ') || 'Unknown picture'} <span class="m">{p.cached ? 'Instantly available' : 'Needs fetching'}</span>
          <small>{p.title}</small>
        </p>
        <button class="b" disabled={!!getting} aria-label="Get {p.title}" onclick={() => get(p)}>{getting === p.hash ? 'Adding…' : 'Get season'}</button>
      </li>
    {/each}
  </ul>
  {#if found.length > SOME && !all}<button class="x" onclick={() => (all = true)}>Show all {found.length}</button>{/if}
{/if}

<style>
  ul {
    margin-top: 10px;
    padding: 0;
    list-style: none;
  }
  li p {
    flex: 1;
  }
  .m {
    margin-left: 10px;
    font-weight: 500;
    font-size: 15px;
  }
  small {
    overflow-wrap: anywhere;
  }
</style>
