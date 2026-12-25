<script lang="ts">
  import { why } from './api.ts';
  import Copies from './Copies.svelte';
  import Fetching from './Fetching.svelte';
  import Finder from './Finder.svelte';
  import { targetKey } from './finds.svelte.ts';
  import { useManager } from './manager.svelte.ts';
  import Packs from './Packs.svelte';
  import { playable, type Season, type Whole } from './titles.ts';
  import { within, type TitlePlace } from './where.ts';

  // A series: its seasons, a square for each episode, and below them the season or the episode.
  interface Props {
    /** Missing when nothing of it is here. */
    t?: Whole;
    name: string;
    year?: number;
    tmdb?: number;
    place: TitlePlace;
    seasons: Season[];
  }
  let { t, name, year, tmdb, place, seasons }: Props = $props();
  const app = useManager();
  const { leaving } = app;

  const season = $derived(seasons.find(s => s.number === place.season) ?? seasons.find(s => s.id) ?? seasons[0]);
  const seasonId = $derived(season?.id);

  let kids = $state.raw<{ of: string; list: Whole[] }>();
  let whole = $state.raw<Whole>();
  let trouble = $state('');
  let tries = $state(0);

  async function read(id: string, signal: AbortSignal) {
    return (await app.ask<{ title: Whole }>(`/api/v2/title/${encodeURIComponent(id)}`, undefined, { signal })).title;
  }
  function reading(id: string | undefined, then: (t: Whole) => void) {
    void app.version;
    void tries;
    trouble = '';
    if (!id) return;
    const left = new AbortController();
    app.reads(read(id, left.signal)).then(
      t => !left.signal.aborted && then(t),
      e => !left.signal.aborted && (trouble = why(e)),
    );
    return () => left.abort();
  }
  $effect(() => reading(seasonId, s => (kids = { of: s.id, list: s.children ?? [] })));

  const list = $derived(
    kids && kids.of === seasonId ? kids.list.filter(e => !leaving.gone(e.id)).sort((a, b) => (a.episode ?? 0) - (b.episode ?? 0)) : [],
  );
  const ready = $derived(!seasonId || kids?.of === seasonId);
  const total = $derived(Math.max(season?.episodes ?? 0, ...list.map(e => e.episode ?? 0)));
  const at = $derived(place.episode <= total ? place.episode : 0);
  const mine = $derived(new Map(list.map(e => [e.episode, e])));
  const episode = $derived(mine.get(at));
  const episodeId = $derived(episode?.id);
  $effect(() => reading(episodeId, e => (whole = e)));

  const copies = $derived(whole && whole.id === episodeId ? playable(whole).filter(e => !e.files.every(f => leaving.gone(f.id))) : []);
  const target = $derived(tmdb && season ? { kind: 'show' as const, tmdb, season: season.number, episode: at } : undefined);
  const called = $derived(episode?.title && !/^episode \d+$/i.test(episode.title) ? episode.title : `Episode ${at}`);
  const full = $derived(`${name}, season ${season?.number} episode ${at}`);

  let open = $state<'' | 'details' | 'packs'>('');
  $effect(() => {
    void season?.number;
    open = '';
  });
  const toggle = (what: typeof open) => () => (open = open === what ? '' : what);
  const here = $derived(place.id ? place : { ...place, kind: 'show' as const });

  /** The page stays where it is: these are parts of one page. */
  const turn = (href: string) => (e: MouseEvent) => {
    if (e.button || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    app.go(href, { replace: true });
  };
</script>

{#snippet link(href: string, label: string, state: { pressed: boolean; class?: string; says?: string })}
  <a {href} class={state.class} aria-current={state.pressed ? 'true' : undefined} aria-label={state.says} onclick={turn(href)}><b>{label}</b></a>
{/snippet}

<section>
  {#if season}
    <nav class="seasons" aria-label="Seasons">
      {#each seasons as s (s.number)}
        {@render link(within(here, s.number), `Season ${s.number}`, { pressed: s === season })}
      {/each}
    </nav>
    <nav class={['eps', { waiting: !ready }]} aria-label="Episodes">
      {@render link(within(here, season.number), 'All', { pressed: !at, class: 'all' })}
      {#each { length: total }, n}
        {const e = $derived(mine.get(n + 1))}
        {@render link(within(here, season.number, n + 1), String(n + 1), {
          pressed: at === n + 1,
          class: e ? '' : 'miss',
          says: `Episode ${n + 1}${e ? '' : ', not here'}`,
        })}
      {/each}
    </nav>
    {#if trouble}
      <div class="hint" role="alert"><p>{trouble}</p><button class="b" onclick={() => tries++}>Try again</button></div>
    {:else if !ready}
      <p class="hint" role="status">Loading</p>
    {:else if at}
      {#key `${season.number}:${at}`}
        <div class="after">
          {#if episode && copies.length && whole}
            <h2 class="name">{called}</h2>
            <Copies t={whole} {copies} name={full} {year} {target} ondeleted={() => app.go(within(here, season.number), { replace: true })} />
          {:else if episode && whole?.id !== episodeId}
            <p class="hint" role="status">Loading</p>
          {:else}
            {#if episode}
              <div class="line">
                <p>{called}<small>Its files are gone</small></p>
                <button class="b" onclick={() => leaving.remove({ id: episode.id }, full)}>Delete</button>
              </div>
            {/if}
            {#if target}<Finder {target} {name} {year} heading={episode ? 'Find a release' : `Find episode ${at}`} />{/if}
          {/if}
        </div>
      {/key}
    {:else}
      {#if target}<Fetching of={targetKey({ kind: 'show', tmdb: target.tmdb, season: season.number })} />{/if}
      {#if list.length}
        <div class="bar">
          <p>{total ? `${list.length} of ${total} episodes here` : `${list.length} here`}</p>
          <button class="b" aria-expanded={open === 'details'} onclick={toggle('details')}>Details {open === 'details' ? '−' : '＋'}</button>
          {#if target}
            <button class="b" aria-expanded={open === 'packs'} onclick={toggle('packs')}>Season packs {open === 'packs' ? '−' : '＋'}</button>
          {/if}
        </div>
        {#if open === 'details'}
          <section>
            <h2>Season {season.number}</h2>
            <ol>
              {#each list as e (e.id)}
                <li value={e.episode}><a href={within(here, season.number, e.episode)} onclick={turn(within(here, season.number, e.episode))}>{e.title}</a></li>
              {/each}
            </ol>
            <div class="acts">
              <button class="b" onclick={() => leaving.remove({ id: seasonId! }, `${name}, season ${season.number}`)}>Delete season</button>
              <button class="b" onclick={() => leaving.remove({ id: t!.id }, name, () => app.go('/'))}>Delete series</button>
            </div>
          </section>
        {:else if open === 'packs' && target}
          <section>{#key season.number}<Packs {tmdb} {season} {seasons} {name} {year} />{/key}</section>
        {/if}
      {:else if target && total}
        <div class="after">{#key season.number}<Packs {tmdb} {season} {seasons} {name} {year} />{/key}</div>
      {/if}
    {/if}
  {:else}
    <p class="hint">{tmdb ? 'TMDB lists no seasons yet' : 'No seasons'}</p>
    {#if t}<button class="b" onclick={() => leaving.remove({ id: t.id }, name, () => app.go('/'))}>Delete series</button>{/if}
  {/if}
</section>

<style>
  .seasons {
    display: flex;
    flex-wrap: wrap;
    gap: 6px 28px;
  }
  .seasons a {
    color: color-mix(in srgb, var(--l) 48%, var(--g));
    font-size: clamp(24px, 3cqw, 38px);
    font-weight: 835;
    font-stretch: 88%;
    letter-spacing: -0.04em;
  }
  .seasons b {
    font-weight: inherit;
  }
  .seasons a:hover {
    color: var(--d);
  }
  .seasons [aria-current] {
    color: var(--l);
  }
  .eps {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(76px, 1fr));
    gap: 7px;
    margin-top: 22px;
  }
  .eps a {
    display: grid;
    place-items: center;
    aspect-ratio: 1.12;
    background: var(--s3);
    font-size: 23px;
    font-weight: 760;
    font-stretch: 88%;
    letter-spacing: -0.03em;
  }
  .eps .all {
    font-size: 18px;
  }
  .eps .miss {
    background: none;
    box-shadow: inset 0 0 0 1.5px var(--s3);
    color: var(--d);
  }
  .eps a:hover,
  .eps a:focus-visible {
    outline: 2px solid var(--l);
    outline-offset: 2px;
  }
  .eps [aria-current] {
    background: var(--l);
    box-shadow: none;
    color: var(--g);
  }
  .after {
    margin-top: 32px;
  }
  .name {
    margin-bottom: -8px;
  }
  ol {
    margin: 16px 0 24px;
    padding: 0;
    list-style: none;
    columns: 2;
    column-gap: 40px;
  }
  li {
    display: flex;
    gap: 16px;
    padding: 9px 0;
    break-inside: avoid;
    font-weight: 640;
  }
  li::before {
    content: attr(value);
    min-width: 1.6em;
    color: var(--d);
    font-weight: 500;
  }
  li a:hover {
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  @container (max-width: 700px) {
    .eps {
      grid-template-columns: repeat(6, 1fr);
    }
    ol {
      columns: 1;
    }
  }
</style>
