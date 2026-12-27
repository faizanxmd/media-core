<script lang="ts">
  import { slide } from 'svelte/transition';
  import { why } from './api.ts';
  import type { Grabbed } from './desk.svelte.ts';
  import Fetching from './Fetching.svelte';
  import { targetKey, type Target } from './finds.svelte.ts';
  import { useManager } from './manager.svelte.ts';
  import { aspect, details, doubts, FILTERS, fits, has, hdrOf, kindOf, reasonOf, rows, sizeOf, soundOf, suggested, weight, type Filter, type Release, type Row } from './releases.ts';
  import type { Edition } from './titles.ts';
  import { count } from './words.ts';

  // The releases of a film or an episode, as dots on a row for each kind.
  interface Props {
    target: Target;
    name: string;
    year?: number;
    heading: string;
    owned?: Edition[];
    isMine?: (hash: string) => boolean;
    /** One was added. */
    ongot?: () => void;
  }
  let { target, name, year, heading, owned = [], isMine = () => false, ongot = () => {} }: Props = $props();
  const app = useManager();
  const { leaving, desk } = app;

  // Drawn anew for each target (`{#key}` where it is used).
  // svelte-ignore state_referenced_locally
  const find = app.finds.of(target);
  // svelte-ignore state_referenced_locally
  if (!find.found && !find.busy) find.look(owned);

  let wish = $state(find.asked);
  let more = $state(false);
  let sure = $state(false);
  let getting = $state(false);

  const all = $derived(rows(find.releases));
  const total = $derived(find.releases.length);
  const fitting = $derived(find.releases.filter(r => fits(r, find.filters)));
  const best = $derived(find.found && suggested(find.found, find.filters));
  const reason = $derived(find.found && reasonOf(find.found));
  const unapplied = $derived(find.found?.asked?.unsupported);
  const chosen = $derived(find.releases.find(r => r.hash === find.open));

  /** The one a row stands for: the open one, the suggestion, or the first that fits, in the server's order. */
  function first(row: Row): Release | undefined {
    const mine = row.dots.map(d => d.release);
    if (chosen && mine.includes(chosen)) return chosen;
    if (best && mine.includes(best)) return best;
    const fit = fitting.filter(r => mine.includes(r));
    return fit.find(r => r.cached && !doubts(r).length) ?? fit[0];
  }

  function open(hash: string) {
    find.open = hash;
    more = sure = false;
  }
  function pick(e: MouseEvent & { currentTarget: HTMLElement }, row: Row) {
    // Dots can stand close together, so a click counts for the nearest. A key press has no place.
    const button = e.target instanceof Element ? e.target.closest<HTMLElement>('[data-hash]') : null;
    if (!e.detail) return button && open(button.dataset.hash!);
    const { left, width } = e.currentTarget.getBoundingClientRect();
    const at = ((e.clientX - left) / width) * 100;
    // One that fits goes before one beside it that doesn't.
    const far = (d: Row['dots'][number]) => Math.abs(d.at - at) + (fits(d.release, find.filters) ? 0 : 1.5);
    const near = row.dots.reduce((a, b) => (far(b) < far(a) ? b : a));
    if (Math.abs(near.at - at) * width < 2200) open(near.release.hash);
  }
  function onkeydown(e: KeyboardEvent & { currentTarget: HTMLElement }, row: Row) {
    const by = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
    if (!by) return;
    e.preventDefault();
    const now = row.dots.findIndex(d => d.release === first(row));
    const next = row.dots[Math.min(row.dots.length - 1, Math.max(0, now + by))]!;
    open(next.release.hash);
    e.currentTarget.querySelector<HTMLElement>(`[data-hash="${next.release.hash}"]`)?.focus();
  }

  function toggle(f: Filter) {
    find.filters = find.filters.includes(f) ? find.filters.filter(x => x !== f) : [...find.filters, f];
  }
  function ask(e: SubmitEvent) {
    e.preventDefault();
    const text = wish.trim();
    if (text === find.asked) return;
    open('');
    if (text) find.look(owned, text);
    else find.reset();
  }
  function reset() {
    wish = '';
    find.reset();
  }

  async function get(r: Release) {
    if (doubts(r).length && !sure) return (sure = true);
    getting = true;
    const grab = {
      hash: r.hash,
      filename: r.filename,
      mode: 'stream',
      kind: target.kind,
      tmdb: target.tmdb,
      title: name,
      year: year ?? 0,
      ...(target.season && { season: target.season, episode: target.episode }),
    };
    const what = target.episode ? `${name}, season ${target.season} episode ${target.episode}` : name;
    try {
      await leaving.finish();
      const g = await app.ask<Grabbed>('/api/torbox/grab', grab, { patience: 120_000 });
      if (!g.ready) {
        desk.fetch({ torrent: g.torrent_id, of: targetKey(target), name: what, href: location.hash, grab, prefer: owned.length > 0 });
        leaving.say({ text: 'TorBox is fetching it. It appears here once it is ready.' });
      } else {
        if (owned.length && g.title_id && g.edition_id)
          await app.ask('/api/v2/editions/default', { title_id: g.title_id, edition_id: g.edition_id });
        leaving.say({ text: owned.length ? 'This one plays first now. The copy you had stays.' : `${what} added` });
        await app.changed();
        // The library may need a moment to take it in.
        if (!g.title_id) setTimeout(app.changed, 4000);
      }
      open('');
      ongot();
    } catch (e) {
      leaving.say({ text: why(e), bad: true });
    }
    getting = false;
  }
  const picture = (r: Release) => [r.facts.res || r.resolution, hdrOf(r), soundOf(r), aspect(r)].filter(Boolean).join(' · ') || 'Unknown picture';
  const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
</script>

<div class="spread">
  <h2>{heading}</h2>
  {#if find.asked || find.filters.length}<button class="x" onclick={reset}>Reset</button>{/if}
</div>
{#if !owned.length}<Fetching of={targetKey(target)} />{/if}

{#if total || find.asked}
  <form class="find" onsubmit={ask}>
    <div class="ask">
      <input bind:value={wish} aria-label="What the release should be" placeholder="Under 30 GB, keep Atmos…" maxlength="240" autocomplete="off" />
      <button aria-label="Apply" disabled={find.busy}>→</button>
    </div>
    {#each FILTERS as f (f)}
      <button type="button" aria-pressed={find.filters.includes(f)} disabled={!find.releases.some(r => has(r, f))} onclick={() => toggle(f)}>{f}</button>
    {/each}
  </form>
{/if}

{#if find.busy}
  <p class="hint" role="status">{find.asked ? 'Looking for that…' : `Finding releases for ${name}…`}</p>
{:else if find.trouble}
  <div class="hint" role="alert">
    <p>{find.trouble.text}</p>
    {#if find.trouble.status === 503}<a class="b" href="/#settings/connections">Connections</a>
    {:else}<button class="b" onclick={() => find.look(owned, find.asked)}>Try again</button>{/if}
  </div>
{:else if !total}
  <div class="hint" role="status">
    <p>No releases found for {name}</p>
    <button class="b" onclick={() => find.look(owned, find.asked)}>Try again</button>
  </div>
{/if}

{#if total && !find.busy}
  {#if best}
    <div class="tip">
      <p role="status">
        <small>Suggested</small>
        <b>{picture(best)}</b>
        <small>{[kindOf(best), sizeOf(best), isMine(best.hash) ? 'You have this one' : best.cached ? 'Instantly available' : 'Needs fetching'].filter(Boolean).join(' · ')}</small>
      </p>
      {#if doubts(best).length}
        <button class="b get" onclick={() => open(best.hash)}>View</button>
      {:else if !isMine(best.hash)}
        <button class="b get" disabled={getting} onclick={() => get(best)}>{getting ? 'Adding…' : owned.length ? 'Switch' : 'Get'}</button>
      {/if}
    </div>
  {/if}
  <div class="status" role="status">
    {#if unapplied?.length}<p>Not applied: {unapplied.join(', ')}</p>{/if}
    {#if find.found?.asked?.notice}<p>{find.found.asked.notice}</p>{/if}
    {#if fitting.length < total}<p>{fitting.length} of {count(total, 'release')}</p>{/if}
    {#if !find.best && reason}<p>{reason}</p>{/if}
    {#if find.reading}<p>Checking picture and sound…</p>{/if}
  </div>
  {#each all as row (row.kind)}
    {const x = $derived(first(row))}
    {const isOpen = $derived(!!x && x === chosen)}
    <div class={['track', { best: !!x && x === best, sel: isOpen }]}>
      <button class="pick" disabled={!x} onclick={() => open(isOpen ? '' : x!.hash)}>
        <b>{row.kind}</b>
        <small>{!x ? 'Nothing fits' : isMine(x.hash) ? 'You have this one' : x.cached ? 'Instantly available' : 'Needs fetching'}</small>
      </button>
      <!-- svelte-ignore a11y_no_static_element_interactions, a11y_click_events_have_key_events -->
      <div class="rail" onclick={e => pick(e, row)} onkeydown={e => onkeydown(e, row)}>
        <span>
          {#each row.dots as { release: r, at } (r.hash)}
            <button
              data-hash={r.hash}
              style:left="{at}%"
              class={{ chosen: r === x, away: !fits(r, find.filters), hollow: !r.cached }}
              tabindex={r === (x ?? row.dots[0]?.release) ? 0 : -1}
              aria-pressed={r === chosen}
              title={[weight(r), aspect(r)].filter(Boolean).join(' · ')}
              aria-label="{row.kind}, {weight(r)}{aspect(r) ? ', ' + aspect(r) : ''}{r.cached ? '' : ', needs fetching'}{fits(r, find.filters) ? '' : ', doesn’t fit'}"></button>
          {/each}
        </span>
      </div>
      <div class="weight">
        {x ? weight(x) : '—'}
        {#if x && aspect(x)}<small>{aspect(x)}</small>{/if}
      </div>
      {#if x}
        <button class="take" aria-expanded={isOpen} aria-label="{isOpen ? 'Close' : 'View'} {row.kind}" onclick={() => open(isOpen ? '' : x.hash)}>
          {isOpen ? 'Close' : 'View'}
        </button>
      {/if}
    </div>
    {#if isOpen}
      {const r = $derived(x!)}
      {const worry = $derived(doubts(r))}
      <div class="open" transition:slide={{ duration: still ? 0 : 160 }}>
        <div class="acts">
          <p>
            {picture(r)}
            <span>{sizeOf(r)}</span>
            {#if !r.facts.probed && !aspect(r)}<small>by its name</small>{/if}
          </p>
          <button class="b" aria-expanded={more} onclick={() => (more = !more)}>Details {more ? '−' : '＋'}</button>
          {#if !isMine(r.hash)}
            {#if sure}<button class="x" onclick={() => (sure = false)}>Cancel</button>{/if}
            <button class="b get" disabled={getting} onclick={() => get(r)}>
              {getting ? 'Adding…' : sure ? 'Get anyway' : owned.length ? 'Switch' : 'Get'}
            </button>
          {/if}
        </div>
        {#each worry as text (text)}<p class="alert">{text}</p>{/each}
        {#if r === find.best && reason}<p class="plain">{reason}</p>{/if}
        {#if !r.cached && !isMine(r.hash)}<p class="plain">TorBox has to fetch this one first.</p>{/if}
        {#if more}
          <dl>
            {#each details(r) as [k, v], n (n)}<dt>{k}</dt><dd>{v}</dd>{/each}
          </dl>
        {/if}
      </div>
    {/if}
  {/each}
{/if}

<style>
  .find {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin: 14px 0 8px;
  }
  .find > button {
    min-height: 36px;
    padding: 0 12px;
    background: var(--s2);
    border-radius: 9px;
    font-size: 13.5px;
  }
  .find > [aria-pressed='true'] {
    background: var(--l);
    color: var(--g);
  }
  .tip {
    display: flex;
    align-items: center;
    gap: 16px;
    margin: 12px 0;
    padding: 12px 16px;
    border-radius: 12px;
    background: var(--s2);
  }
  .tip p {
    flex: 1;
    min-width: 0;
  }
  .tip b {
    display: block;
    margin: 2px 0;
    font-size: 17px;
    line-height: 1.15;
  }
  .tip small:first-child {
    color: var(--hot);
    font-weight: 700;
  }
  .status {
    color: var(--d);
    font-size: 13px;
  }
  .status p {
    padding: 4px 0;
  }
  .track {
    display: grid;
    grid-template-columns: 22% 1fr 110px 62px;
    gap: 2%;
    align-items: center;
    min-height: 54px;
    border-bottom: 1px solid var(--r);
  }
  .track:last-child,
  .open:last-child {
    border: 0;
  }
  .pick {
    padding: 0;
  }
  .pick b {
    display: block;
    font-size: 15px;
  }
  small {
    color: var(--d);
    font-size: 13px;
    font-weight: 500;
  }
  .pick:hover:enabled {
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .best .pick b,
  .sel .pick b {
    color: var(--hot);
  }
  .weight small {
    display: block;
  }
  .weight {
    font-weight: 700;
    text-align: right;
    white-space: nowrap;
  }
  .take {
    height: 32px;
    padding: 0;
    background: var(--s2);
    border-radius: 9px;
    font-size: 13.5px;
    text-align: center;
  }
  .sel .take {
    background: none;
    color: var(--l);
  }
  .rail {
    padding: 16px 0;
    cursor: pointer;
  }
  .rail span {
    display: block;
    position: relative;
    height: 1px;
    background: var(--r);
  }
  .rail button {
    position: absolute;
    display: grid;
    place-items: center;
    width: 18px;
    height: 30px;
    padding: 0;
    transform: translate(-50%, -50%);
  }
  .rail button::before {
    content: '';
    width: 10px;
    height: 10px;
    border-radius: 50%;
    background: color-mix(in srgb, var(--hot) 62%, var(--g));
  }
  .rail .hollow::before {
    background: var(--g);
    box-shadow: inset 0 0 0 2px color-mix(in srgb, var(--hot) 62%, var(--g));
  }
  .rail .away {
    opacity: 0.24;
  }
  .rail .chosen {
    z-index: 1;
    opacity: 1;
  }
  .rail .chosen::before {
    width: 17px;
    height: 17px;
    background: var(--l);
  }
  .rail .chosen.hollow::before {
    background: var(--g);
    box-shadow: inset 0 0 0 3px var(--l);
  }
  .sel .chosen::before,
  .best .chosen::before {
    outline: 1px solid var(--hot);
    outline-offset: 3px;
  }
  .open {
    padding: 14px 16px;
    background: var(--s);
    border-bottom: 1px solid var(--r);
  }
  .acts p {
    margin-right: auto;
    font-weight: 700;
  }
  .acts p span {
    margin: 0 10px;
    font-weight: 560;
  }
  .plain {
    margin-top: 10px;
    color: var(--d);
  }
  dl {
    display: grid;
    grid-template-columns: 1fr 2.4fr;
    margin-top: 12px;
    overflow-wrap: anywhere;
  }
  dt,
  dd {
    padding: 6px 12px 6px 0;
    border-top: 1px solid var(--r);
  }
  dt {
    color: var(--d);
  }
  dd {
    font-weight: 640;
  }
  @container (max-width: 700px) {
    .find .ask {
      flex-basis: 100%;
    }
    .find > button {
      flex: auto;
      min-height: 46px;
      text-align: center;
    }
    .track {
      grid-template-columns: 1fr auto auto;
      gap: 4px 14px;
      padding: 15px 0;
    }
    .rail {
      grid-row: 2;
      grid-column: 1/-1;
      margin: 0 8px;
    }
    .take {
      min-width: 62px;
      height: 40px;
    }
    .open .acts p {
      flex: 1 0 100%;
    }
    .open .acts button {
      flex: 1;
      justify-content: center;
    }
  }
</style>
