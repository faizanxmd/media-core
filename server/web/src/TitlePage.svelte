<script lang="ts">
  import { Failed, why } from './api.ts';
  import Copies from './Copies.svelte';
  import Finder from './Finder.svelte';
  import { targetKey } from './finds.svelte.ts';
  import { useManager } from './manager.svelte.ts';
  import Poster from './Poster.svelte';
  import Series from './Series.svelte';
  import { tintOf, type Tint } from './tint.ts';
  import { bestFile, glance, playable, seasons, shortHdr, shortSound, type Facts, type Whole } from './titles.ts';
  import { inOld, within, type TitlePlace } from './where.ts';
  import { count, hm } from './words.ts';

  let { place }: { place: TitlePlace } = $props();
  const app = useManager();
  const { shelf, leaving } = app;

  // A title that is here has one page, whichever link led to it.
  const id = $derived(place.id);
  const kind = $derived(place.kind);
  const tmdb = $derived(place.tmdb);
  const own = $derived(
    id ??
      (place.app
        ? shelf.all?.find(t => t.v1_ids?.includes(place.app!))
        : shelf.films?.find(t => t.tmdb_id === tmdb && t.kind === kind)
      )?.id,
  );
  $effect(() => {
    if (!id && own) app.go(within({ ...place, id: own }, place.season, place.episode).replace(/\/0$/, ''), { replace: true });
  });
  const wanted = $derived(own ?? (kind ? `${kind}:${tmdb}` : shelf.all && 'nothing'));

  let got = $state.raw<{ of: string; t?: Whole; facts: Facts }>();
  let trouble = $state<{ of: string; text: string; again: boolean }>();
  let tries = $state(0);

  $effect(() => {
    void app.version;
    void tries;
    const of = wanted;
    // Whether it is here isn't known yet.
    if (!of || (!own && !shelf.all)) return;
    const left = new AbortController();
    app.reads(read(of, left.signal)).catch(e => {
      if (left.signal.aborted) return;
      const missing = e instanceof Failed && e.status === 404;
      if (got?.of !== of || missing) trouble = { of, text: missing ? 'This title isn’t here any more' : why(e), again: !missing };
    });
    return () => left.abort();
  });

  async function read(of: string, signal: AbortSignal) {
    if (of === 'nothing') throw new Failed(404, '');
    const facts = (show: boolean, n: number) => app.ask<Facts>(`/api/tmdb/details?kind=${show ? 'show' : 'movie'}&tmdb=${n}`, undefined, { signal });
    const [ownId, k, n] = [own, kind, tmdb];
    if (!ownId) got = { of, facts: await facts(k === 'show', n!) };
    else {
      const { title: t } = await app.ask<{ title: Whole }>(`/api/v2/title/${encodeURIComponent(ownId)}`, undefined, { signal });
      const known = got?.of === of ? got.facts : {};
      if (t.meta?.title && t.kind === 'movie') got = { of, t, facts: { ...known, ...t.meta } };
      // The page is as good without TMDB, only shorter.
      const more = t.tmdb_id ? await facts(t.kind === 'show', t.tmdb_id).catch(() => known) : {};
      if (signal.aborted) return;
      got = { of, t, facts: { ...more, ...t.meta, seasons: more.seasons } };
    }
    trouble = undefined;
  }

  const here = $derived(got?.of === wanted ? got : undefined);
  const stuck = $derived(trouble?.of === wanted ? trouble : undefined);
  const facts = $derived(here?.facts ?? {});
  const show = $derived((here?.t?.kind ?? kind) === 'show');
  const name = $derived(facts.title || here?.t?.title || 'Untitled');
  const year = $derived(here?.t?.year || facts.year);
  const row = $derived(shelf.all?.find(t => t.id === here?.t?.id));
  const number = $derived(here?.t?.tmdb_id || tmdb);
  const copies = $derived(playable(here?.t).filter(e => !e.files.every(f => leaving.gone(f.id))));
  const list = $derived(show ? seasons(here?.t, facts, leaving.gone) : []);

  const date = $derived(
    [year, show ? list.length && count(list.length, 'season') : facts.runtime && hm(facts.runtime), facts.language].filter(Boolean),
  );
  const people = $derived(
    (
      [
        [show ? 'Created by' : 'Director', (show ? facts.creator : facts.director)?.slice(0, 2).join(', ')],
        ['Cinematography', facts.cinematography?.slice(0, 2).join(', ')],
        [show ? 'Network' : 'Studio', facts.studio],
      ] as [string, string | undefined][]
    ).filter(([, who]) => who),
  );
  /** The box beside the name: what is here. */
  const box = $derived.by((): [string, string][] => {
    if (!show) return copies[0] ? glance(bestFile(copies[0]).info) : [];
    if (!row?.available) return [];
    const { res, hdr, audio, mixed } = row.quality ?? {};
    const all: [string, string][] = [
      ['Episodes', String(row.episodes ?? 0)],
      ['Picture', mixed ? 'Mixed' : (res ?? '')],
      ['HDR', mixed || !res ? '' : shortHdr(hdr) || 'None'],
      ['Sound', mixed ? '' : shortSound(audio)],
    ];
    return all.filter(([, v]) => v);
  });
  const long = $derived(name.length > 34 ? 'longest' : name.length > 17 ? 'long' : '');

  // The page takes its colours from the poster.
  let colours = $state.raw<Tint>();
  $effect(() => {
    const poster = facts.poster;
    if (poster) colours = tints.get(poster);
  });
  function onpicture(img: HTMLImageElement) {
    colours = tintOf(img);
    if (colours && facts.poster) tints.set(facts.poster, colours);
  }
  $effect(() => {
    if (!colours) return;
    const { style } = document.documentElement;
    style.setProperty('--g', colours.ground);
    style.setProperty('--hot', colours.light);
    return () => (style.removeProperty('--g'), style.removeProperty('--hot'));
  });
</script>

<script module lang="ts">
  import type { Tint as T } from './tint.ts';
  /** The colours of posters seen before, so that a page has them at once. */
  const tints = new Map<string, T>();
</script>

<svelte:head><title>{here ? name : 'Title'} · Media Core</title></svelte:head>

{#if here}
  <article>
    <div class={['top', { own: box.length }]}>
      {#key facts.poster}
        <div class="picture">
          <Poster film={{ title: name, year, poster: facts.poster }} key={shelf.key} captioned sizes="(max-width: 640px) 30vw, 290px" {onpicture} />
        </div>
      {/key}
      <div class="info">
        <div>
          <h1 class={long} tabindex="-1">{name}</h1>
          <p class="date">{date.join(' · ')}</p>
        </div>
        {#if !box.length && facts.overview}<p class="blurb">{facts.overview}</p>{/if}
        {#if people.length}
          <dl class={box.length ? 'credits' : 'byline'}>
            {#each people as [what, who] (what)}<div><dt>{what}</dt><dd>{who}</dd></div>{/each}
          </dl>
        {/if}
      </div>
      {#if box.length}
        <dl class="technical">
          {#each box as [what, value] (what)}<div><dt>{what}</dt><dd>{value}</dd></div>{/each}
        </dl>
      {/if}
    </div>
    {#if row?.on_server?.match === 'none' || row?.on_server?.match === 'pending'}
      <div class="line match">
        <p>TMDB doesn’t know which title this is yet</p>
        <a class="b" href={inOld(place)}>Choose it</a>
      </div>
    {/if}
    {#if show}
      <Series t={here.t} {name} {year} tmdb={number} {place} seasons={list} />
    {:else}
      {const target = $derived(number ? { kind: 'movie' as const, tmdb: number } : undefined)}
      {#key target ? targetKey(target) : here.t?.id}
        {#if copies.length && here.t}
          <Copies t={here.t} {copies} {name} {year} {target} ondeleted={() => app.go('/')} />
        {:else}
          {#if here.t?.editions?.length}
            <section class="line">
              <p>Its files are gone</p>
              <button class="b" onclick={() => leaving.remove({ id: here.t!.id }, name, () => app.go('/'))}>Delete</button>
            </section>
          {/if}
          <section>
            {#if target}<Finder {target} {name} {year} heading="Find a release" />
            {:else}<p class="m">Its releases can be found once TMDB knows which title this is.</p>{/if}
          </section>
        {/if}
      {/key}
    {/if}
  </article>
{:else if stuck}
  <div class="stuck" role="alert">
    <h1 tabindex="-1">{stuck.text}</h1>
    {#if stuck.again}<button class="b get" onclick={() => ((trouble = undefined), tries++)}>Try again</button>
    {:else}<a class="b get" href="/">Films</a>{/if}
  </div>
{:else}
  <h1 class="hid" tabindex="-1">Title</h1>
  <p class="hid" role="status">Loading</p>
  <div class="top waiting" aria-hidden="true"><i></i></div>
{/if}

<style>
  article {
    padding-bottom: 60px;
  }
  .top {
    display: grid;
    grid-template-columns: 22fr 74fr;
    gap: 3cqw;
    align-items: center;
    padding-top: 20px;
  }
  .own {
    grid-template-columns: 22fr 43fr 29fr;
    align-items: stretch;
  }
  .picture {
    align-self: center;
  }
  .waiting i {
    display: block;
  }
  .info {
    display: flex;
    flex-direction: column;
    justify-content: center;
    gap: 2.4cqw;
    min-width: 0;
  }
  h1 {
    font-size: min(9cqw, 116px);
    line-height: 1;
    overflow-wrap: break-word;
  }
  .long {
    font-size: min(6.6cqw, 84px);
  }
  .longest {
    font-size: min(4.8cqw, 60px);
  }
  .own .info {
    justify-content: space-between;
    gap: 20px;
  }
  .own h1 {
    font-size: min(6.8cqw, 90px);
  }
  .own .long {
    font-size: min(5.2cqw, 66px);
  }
  .own .longest {
    font-size: min(3.9cqw, 50px);
  }
  .date {
    margin-top: 12px;
    color: var(--d);
    font-size: clamp(15px, 1.7cqw, 21px);
    word-spacing: 0.2em;
  }
  .blurb {
    max-width: 60ch;
    color: color-mix(in srgb, var(--l) 84%, var(--g));
    font-size: clamp(16px, 1.65cqw, 20px);
    line-height: 1.48;
  }
  .byline {
    display: flex;
    flex-wrap: wrap;
    gap: 12px 3.5cqw;
  }
  dt {
    color: var(--d);
  }
  dd {
    font-weight: 640;
  }
  .byline dt {
    margin-bottom: 3px;
    font-size: 0.91em;
  }
  .credits {
    display: grid;
    grid-template-columns: auto 1fr;
    gap: 14px 20px;
    padding: 20px;
    background: var(--s);
    border-left: 2px solid color-mix(in srgb, var(--hot) 55%, var(--g));
  }
  .credits div,
  .technical div {
    display: grid;
    grid-template-columns: subgrid;
    grid-column: 1/-1;
    align-items: baseline;
  }
  .technical {
    display: grid;
    grid-template-columns: auto 1fr;
    align-content: space-evenly;
    gap: 8px 14px;
    padding: 14px 22px;
    background: var(--s);
    border: 1px solid var(--r);
    font-size: clamp(15px, 1.6cqw, 20px);
  }
  .technical dd {
    text-align: right;
  }
  .match {
    margin-top: 28px;
  }
  .stuck {
    padding: 40px 0;
  }
  .stuck h1 {
    margin-bottom: 26px;
    font-size: clamp(34px, 5cqw, 60px);
  }
  @container (max-width: 700px) {
    .top,
    .own {
      grid-template-columns: 30fr 66fr;
      gap: 16px;
    }
    .top:not(.own) .info {
      display: contents;
    }
    h1,
    .own h1 {
      font-size: 10cqw;
    }
    .long,
    .own .long {
      font-size: 7.6cqw;
    }
    .longest,
    .own .longest {
      font-size: 5.8cqw;
    }
    .blurb,
    .byline,
    .technical {
      grid-column: 1/-1;
    }
    .credits {
      gap: 6px 12px;
      padding: 10px 12px;
      font-size: 14px;
    }
  }
</style>
