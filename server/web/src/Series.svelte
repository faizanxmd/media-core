<script lang="ts">
  import { why } from './api.ts';
  import Copies from './Copies.svelte';
  import Fetching from './Fetching.svelte';
  import Finder from './Finder.svelte';
  import { targetKey } from './finds.svelte.ts';
  import { useManager } from './manager.svelte.ts';
  import Packs from './Packs.svelte';
  import Poster from './Poster.svelte';
  import { playable, type Season, type Whole } from './titles.ts';
  import { within, type TitlePlace } from './where.ts';
  import { day, hm } from './words.ts';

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
  const { leaving, shelf } = app;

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

  let open = $state(false);
  $effect(() => {
    void season?.number;
    open = false;
  });
  /** "51 min · 1 Dec 2017" */
  const aired = (e?: Whole) => [e?.meta?.runtime && hm(e.meta.runtime), day(e?.meta?.date)].filter(Boolean).join(' · ');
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
            <div class="one">
              {#if episode.meta?.still}
                {#key episode.meta.still}
                  <div class="still"><Poster film={{ title: called, poster: episode.meta.still }} key={shelf.key} captioned wide sizes="240px" /></div>
                {/key}
              {/if}
              <div>
                <h2>{called}</h2>
                <p class="m">{[`Season ${season.number}, episode ${at}`, aired(episode)].filter(Boolean).join(' · ')}</p>
                {#if episode.meta?.overview}<p class="blurb">{episode.meta.overview}</p>{/if}
              </div>
            </div>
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
          {#if target}
            <button class="b" aria-expanded={open} onclick={() => (open = !open)}>Season packs {open ? '−' : '＋'}</button>
          {/if}
        </div>
        {#if open && target}
          <section>{#key season.number}<Packs {tmdb} {season} {seasons} {name} {year} />{/key}</section>
        {/if}
        <ol>
          {#each list as e (e.id)}
            {const to = $derived(within(here, season.number, e.episode))}
            <li>
              <a href={to} onclick={turn(to)}>
                {#key e.meta?.still}
                  <Poster film={{ title: e.title, poster: e.meta?.still }} key={shelf.key} captioned wide sizes="(max-width: 640px) 45vw, 240px" />
                {/key}
                <b>{e.episode}. {e.title}</b>
              </a>
              {#if aired(e)}<p class="m">{aired(e)}</p>{/if}
              {#if e.meta?.overview}<p class="story">{e.meta.overview}</p>{/if}
            </li>
          {/each}
        </ol>
        <div class="acts">
          <button class="x" onclick={() => leaving.remove({ id: seasonId! }, `${name}, season ${season.number}`)}>Delete season</button>
          <button class="x" onclick={() => leaving.remove({ id: t!.id }, name, () => app.go('/'))}>Delete series</button>
        </div>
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
    gap: 4px 20px;
  }
  .seasons a {
    color: color-mix(in srgb, var(--l) 48%, var(--g));
    font-size: 19px;
    font-weight: 720;
    letter-spacing: -0.03em;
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
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    margin-top: 14px;
  }
  .eps a {
    display: grid;
    place-items: center;
    width: 42px;
    height: 34px;
    background: var(--s3);
    border-radius: 7px;
    font-weight: 680;
  }
  .eps .miss {
    background: none;
    box-shadow: inset 0 0 0 1.5px var(--s3);
    color: var(--d);
  }
  .eps a:hover,
  .eps a:focus-visible {
    outline: 2px solid var(--hot);
    outline-offset: 2px;
  }
  .eps [aria-current] {
    background: var(--l);
    box-shadow: none;
    color: var(--g);
  }
  .after {
    margin-top: 22px;
  }
  .one {
    display: flex;
    gap: 20px;
  }
  .one h2 {
    margin-bottom: 6px;
  }
  .still {
    flex: 0 0 240px;
  }
  .blurb {
    max-width: 78ch;
    margin-top: 10px;
    color: color-mix(in srgb, var(--l) 84%, var(--g));
    line-height: 1.5;
  }
  ol {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(210px, 1fr));
    gap: 22px 18px;
    margin: 18px 0 22px;
    padding: 0;
    list-style: none;
  }
  li b {
    display: block;
    margin-top: 8px;
    font-weight: 640;
    line-height: 1.25;
  }
  li a:hover b {
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  li p {
    margin-top: 2px;
    font-size: 13px;
  }
  .story {
    display: -webkit-box;
    margin-top: 5px;
    overflow: hidden;
    color: var(--d);
    line-height: 1.4;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
  }
  @container (max-width: 700px) {
    .eps {
      display: grid;
      grid-template-columns: repeat(6, 1fr);
    }
    .eps a {
      width: auto;
      height: 44px;
    }
    .one {
      flex-direction: column;
    }
    .still {
      flex: none;
    }
    ol {
      grid-template-columns: 1fr 1fr;
      gap: 18px 12px;
    }
  }
</style>
