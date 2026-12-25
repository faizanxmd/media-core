<script lang="ts">
  import Poster from './Poster.svelte';
  import { askTmdb, isLink, results, type Hit, type Trouble } from './search.ts';
  import type { Shelf } from './shelf.svelte.ts';

  interface Props {
    text: string;
    shelf: Shelf;
    /** Everything there is to show is on the page. */
    onsettled: () => void;
  }
  let { text, shelf, onsettled }: Props = $props();

  /** TMDB is asked once the typing rests. */
  const REST = 250;
  const PLACES = 6;
  const KEPT = 50;

  const earlier = new Map<string, Hit[]>();
  /** TMDB's last answer, and to what. */
  let last = $state.raw<{ asked: string; hits: Hit[]; trouble?: Trouble }>({ asked: '', hits: [] });
  let asking: AbortController | undefined;
  let rest: ReturnType<typeof setTimeout> | undefined;

  const found = $derived(results(text, shelf.films ?? [], last.hits, last.asked));
  const settled = $derived(last.asked === text && !!shelf.films);

  function stop() {
    clearTimeout(rest);
    asking?.abort();
  }

  async function ask(text: string) {
    stop();
    const mine = (asking = new AbortController());
    const said = await askTmdb(text, shelf.key, mine.signal);
    // Typed on since: this answers a question nobody asks any more.
    if (mine.signal.aborted) return;
    if ('hits' in said) {
      if (earlier.size >= KEPT) earlier.clear();
      earlier.set(text, said.hits);
      last = { asked: text, hits: said.hits };
    } else {
      last = { asked: text, hits: [], trouble: said.trouble };
      if (said.trouble === 'refused') shelf.look();
    }
  }

  $effect(() => {
    const now = text;
    const known = isLink(now) ? [] : earlier.get(now);
    if (known) last = { asked: now, hits: known };
    else rest = setTimeout(() => ask(now), REST);
    return stop;
  });
  $effect(() => {
    if (settled) onsettled();
  });

  /** Enter: the first result, unless a better one may still come. Then TMDB is asked at once. */
  export function openFirst() {
    const first = found[0];
    if (first && (settled || first.owned)) location.assign(first.href);
    else if (!settled && (!asking || asking.signal.aborted)) ask(text);
  }

  const again = () => {
    last = { asked: '', hits: [] };
    ask(text);
  };
</script>

<h1 class="hid">Search</h1>
<p class="hid" role="status">
  {settled ? (found.length === 1 ? '1 result' : `${found.length || 'No'} results`) : 'Searching'}
</p>
{#if found.length}
  <ul class="wall found">
    {#each found as f (f.id)}
      <li>
        <a href={f.href}>
          {#key f.poster}
            <Poster film={f} key={shelf.key} captioned sizes="(max-width: 640px) 46vw, (max-width: 1180px) 23vw, 199px" />
          {/key}
          <b>{f.title}</b>
          <span>{[f.year, f.show && 'series'].filter(Boolean).join(', ')}</span>
        </a>
      </li>
    {/each}
  </ul>
{:else if !settled}
  <div class="wall found waiting" aria-hidden="true">
    {#each { length: PLACES }}<i></i>{/each}
  </div>
{:else if !last.trouble}
  <h2>No match</h2>
{/if}
{#if settled && last.trouble && last.trouble !== 'refused'}
  <div class="trouble" role="alert">
    {#if last.trouble === 'off'}
      <p>TMDB isn’t set up</p>
      <a class="b" href="/#settings/connections">Settings</a>
    {:else}
      <p>{last.trouble === 'offline' ? 'Can’t reach the server' : 'TMDB didn’t answer'}</p>
      <button class="b" onclick={again}>Try again</button>
    {/if}
  </div>
{/if}

<style>
  .found {
    gap: 34px 24px;
    padding-bottom: 60px;
  }
  a:not(.b) {
    display: block;
  }
  a:not(.b):focus-visible {
    outline: none;
  }
  a:not(.b):is(:hover, :focus-visible) > :global(.poster) {
    outline: 4px solid var(--l);
    outline-offset: 3px;
  }
  b {
    display: block;
    margin-top: 14px;
    font-size: 18px;
    font-weight: 720;
    line-height: 1.15;
    letter-spacing: -0.01em;
    overflow-wrap: anywhere;
  }
  a > span:last-child {
    display: block;
    margin-top: 4px;
    color: var(--d);
  }
  h2 {
    padding: 20px 0;
  }
  .trouble {
    display: flex;
    align-items: center;
    gap: 22px;
    padding: 0 0 60px;
  }
  .trouble:not(.found + .trouble) {
    padding-top: 20px;
  }
  .trouble p {
    font-size: 21px;
    font-weight: 640;
  }
  @media (max-width: 1180px) {
    .found {
      gap: 26px 16px;
    }
    b {
      font-size: 16px;
    }
    a > span:last-child {
      font-size: 15px;
    }
  }
  @media (max-width: 640px) {
    .found {
      grid-template-columns: 1fr 1fr;
    }
  }
</style>
