<script lang="ts">
  import { onMount, tick } from 'svelte';
  import Films from './Films.svelte';
  import { savedKey } from './library.ts';
  import Search from './Search.svelte';
  import { Shelf } from './shelf.svelte.ts';
  import Trouble from './Trouble.svelte';

  const LOOK_AGAIN = 30_000;
  const shelf = new Shelf(savedKey());

  const lookIfSeen = () => {
    if (!document.hidden) shelf.look();
  };
  onMount(() => {
    shelf.look();
    const again = setInterval(lookIfSeen, LOOK_AGAIN);
    return () => clearInterval(again);
  });

  // The address says what is searched for (`/new?q=…`), so Back, reload and a link all work.
  const asked = () => new URLSearchParams(location.search).get('q') ?? '';
  let typed = $state(asked());
  const text = $derived(typed.trim().replace(/\s+/g, ' '));

  let field: HTMLInputElement;
  let search = $state<Search>();
  /** How far down the wall was before the search. */
  let wallAt = 0;
  /** The same, when `/` goes to the field: that scrolls up to it. */
  let jumpedFrom: number | undefined;

  /** A search is one step in the browser's history, however much is typed. */
  function remember(begun: boolean) {
    const url = text ? `/new?q=${encodeURIComponent(text)}` : '/new';
    if (begun && !history.state?.search) history.pushState({ search: true }, '', url);
    else history.replaceState(history.state, '', url);
  }

  async function turnTo(now: string, y = 0) {
    owed = 0;
    typed = now;
    await tick();
    scrollTo(0, y);
  }

  function ontyped(e: Event & { currentTarget: HTMLInputElement }) {
    const before = text;
    // The field stays in sight while it is typed in, also when it is emptied.
    turnTo(e.currentTarget.value);
    if (text !== before) remember(!before);
  }

  function onfocus() {
    if (!text) wallAt = jumpedFrom ?? scrollY;
    jumpedFrom = undefined;
  }

  function leave() {
    field.blur();
    if (history.state?.search) history.back();
    else {
      history.replaceState(null, '', '/new');
      turnTo('', wallAt);
    }
  }

  function onkeydown(e: KeyboardEvent) {
    if (e.isComposing) return;
    const typing = e.target instanceof Element && e.target.matches('input, textarea, select');
    if (e.key === '/' && !typing && !e.ctrlKey && !e.metaKey && !e.altKey) {
      e.preventDefault();
      jumpedFrom = scrollY;
      field.focus();
      field.select();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      if (text) return leave();
      if (document.activeElement === field && !scrollY) scrollTo(0, wallAt);
      field.blur();
    }
  }

  // Coming back from a title's page the browser usually still has this one as it was. When it
  // doesn't, or on reload, the page returns to its place once there is enough on it.
  history.scrollRestoration = 'manual';
  const PLACE = 'web-manager-place';
  let owed = placeLeft();

  function placeLeft(): number {
    try {
      const { href, y } = JSON.parse(sessionStorage.getItem(PLACE) ?? '{}');
      const [how] = performance.getEntriesByType('navigation') as PerformanceNavigationTiming[];
      return href === location.href && how?.type !== 'navigate' ? y : 0;
    } catch {
      return 0;
    }
  }
  function keepPlace() {
    try {
      sessionStorage.setItem(PLACE, JSON.stringify({ href: location.href, y: scrollY }));
    } catch {}
  }
  const settled = async () => {
    const y = owed;
    owed = 0;
    await tick();
    if (y && !scrollY) scrollTo(0, y);
  };
  $effect(() => {
    if (shelf.films && !text) settled();
  });
</script>

<svelte:head><title>{text || 'Films'} · Web Manager</title></svelte:head>
<svelte:document onvisibilitychange={lookIfSeen} />
<svelte:window
  {onkeydown}
  ononline={lookIfSeen}
  onpageshow={e => e.persisted && shelf.look()}
  onpagehide={keepPlace}
  onpopstate={() => turnTo(asked(), asked() ? 0 : wallAt)} />

<!-- What isn't made yet opens in the manager in use today. -->
<header>
  <form
    role="search"
    onsubmit={e => {
      e.preventDefault();
      search?.openFirst();
    }}>
    <label>
      <svg width="20" height="20" viewBox="0 0 22 22" fill="none" stroke="currentColor" stroke-width="2.6" aria-hidden="true">
        <circle cx="9.5" cy="9.5" r="6.5" />
        <path d="m14.5 14.5 5.5 5.5" />
      </svg>
      <input
        bind:this={field}
        value={typed}
        oninput={ontyped}
        {onfocus}
        type="search"
        enterkeyhint="search"
        placeholder="Search"
        aria-label="Search films and series"
        maxlength="200"
        autocomplete="off"
        autocapitalize="off"
        spellcheck="false" />
    </label>
  </form>
  <nav aria-label="Pages">
    <a
      href="/new"
      aria-current={text ? undefined : 'page'}
      onclick={e => {
        if (!text || e.button || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
        e.preventDefault();
        leave();
      }}>Films</a>
    <a href="/#settings/activity">Notifications</a>
    <a href="/#settings">Settings</a>
  </nav>
</header>
<main>
  {#if shelf.trouble}
    <Trouble {shelf} />
  {:else}
    <!-- The wall stays as it is behind a search. -->
    <div hidden={!!text}><Films {shelf} /></div>
    {#if text}<Search bind:this={search} {text} {shelf} onsettled={settled} />{/if}
  {/if}
</main>

<style>
  header {
    display: flex;
    align-items: center;
    gap: 34px;
    height: 96px;
  }
  form {
    width: 520px;
    margin-right: auto;
  }
  label {
    display: flex;
    align-items: center;
    gap: 14px;
    height: 52px;
    padding: 0 18px;
    background: var(--s);
    cursor: text;
  }
  svg {
    flex: none;
  }
  /* Enough to see where the typing goes, no more. */
  label:focus-within {
    box-shadow: inset 0 0 0 1px color-mix(in srgb, #fff 45%, var(--g));
  }
  input {
    flex: 1;
    min-width: 0;
    height: 100%;
    padding: 0;
    border: 0;
    border-radius: 0;
    outline: 0;
    background: none;
    color: inherit;
    font: inherit;
    font-size: 19px;
    appearance: none;
  }
  input::placeholder {
    color: var(--d);
    opacity: 1;
  }
  input::-webkit-search-cancel-button {
    display: none;
  }
  nav {
    display: flex;
    gap: 34px;
  }
  nav a {
    color: var(--d);
    font-weight: 620;
  }
  nav a:hover,
  [aria-current] {
    color: var(--l);
  }
  @media (max-width: 1180px) {
    header,
    nav {
      gap: 20px;
    }
    form {
      flex: 1;
      width: auto;
    }
  }
  @media (max-width: 640px) {
    header {
      flex-wrap: wrap;
      gap: 14px 20px;
      height: auto;
      padding-top: 16px;
    }
    form {
      flex: 1 0 100%;
    }
  }
</style>
