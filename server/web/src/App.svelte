<script lang="ts">
  import { onMount, tick } from 'svelte';
  import Films from './Films.svelte';
  import Gate from './Gate.svelte';
  import { Manager, provide } from './manager.svelte.ts';
  import Notice from './Notice.svelte';
  import Notifications from './Notifications.svelte';
  import Search from './Search.svelte';
  import Settings from './Settings.svelte';
  import TitlePage from './TitlePage.svelte';
  import Trouble from './Trouble.svelte';
  import { inOld, read, searchFor, tidy, type Place } from './where.ts';

  const app = provide(new Manager());
  const { shelf, desk, leaving } = app;

  const LOOK_AGAIN = 30_000;
  const TICK = 2_000;
  const LEFT = 'web-manager-left';
  const seen = (what: () => void) => () => {
    if (!document.hidden) what();
  };
  const lookIfSeen = seen(shelf.look);
  const signed = $derived(!!shelf.all);
  onMount(() => {
    shelf.look();
    const again = setInterval(lookIfSeen, LOOK_AGAIN);
    // Reloaded in the middle of a delete: the first answer may still have what is going.
    const soon = sessionStorage.getItem(LEFT) && setTimeout(app.changed, 3000);
    sessionStorage.removeItem(LEFT);
    return () => (clearInterval(again), clearTimeout(soon || undefined));
  });
  $effect(() => {
    if (!signed) return;
    desk.tick();
    const again = setInterval(seen(desk.tick), TICK);
    return () => clearInterval(again);
  });

  // The address says which page this is, so Back, reload and a link all work.
  let place = $state.raw<Place>(read(location));
  let typed = $state('');
  let field = $state<HTMLInputElement>();
  let search = $state<Search>();
  const text = $derived(place.page === 'search' ? place.text : '');

  function show() {
    place = read(location);
    typed = place.page === 'search' ? place.text : '';
    if (place.page === 'films' && place.find) tick().then(() => field?.focus());
  }
  // svelte-ignore state_referenced_locally
  if (place.page === 'search') typed = place.text;

  // Every step in the browser's history keeps its place on the page. The browser itself would
  // return to it before the page has its films back.
  history.scrollRestoration = 'manual';
  const PLACES = 'web-manager-places';
  const places: Record<string, number> = kept();
  /** Where to go once the page is long enough. */
  let owed = 0;
  /** How far down the page was before `/` went up to the field. */
  let jumpedFrom: number | undefined;

  function kept() {
    try {
      return JSON.parse(sessionStorage.getItem(PLACES) ?? '{}');
    } catch {
      return {};
    }
  }
  const step = () => (history.state?.step as string | undefined) ?? '';
  const newStep = () => `${Date.now()}-${Math.random()}`;
  if (!step()) history.replaceState({ step: newStep() }, '');
  /** The step on the page. In `popstate` the browser is already at the next one. */
  let shown = step();
  const leaveStep = () => (places[shown] = jumpedFrom ?? scrollY);

  function settle() {
    if (!owed || document.documentElement.scrollHeight < owed + innerHeight) return;
    scrollTo(0, owed);
    owed = 0;
  }
  onMount(() => {
    owed = places[shown] ?? 0;
    const grows = new ResizeObserver(settle);
    grows.observe(document.body);
    if (place.page === 'films' && place.find) field?.focus();
    return () => grows.disconnect();
  });
  const letGo = () => (owed = 0);

  app.go = (href, { replace = false } = {}) => {
    if (replace) {
      history.replaceState(history.state, '', href);
      show();
      return;
    }
    leaveStep();
    history.pushState({ step: newStep() }, '', href);
    arrive(0);
    // Where a screen reader goes on reading.
    tick().then(() => document.querySelector<HTMLElement>('main h1')?.focus({ preventScroll: true }));
  };
  async function arrive(y: number) {
    shown = step();
    jumpedFrom = undefined;
    owed = 0;
    show();
    await tick();
    scrollTo(0, y);
    if (scrollY < y) owed = y;
  }
  function onpopstate() {
    leaveStep();
    // Somebody wrote another address after `#`.
    if (!step()) history.replaceState({ step: newStep() }, '');
    arrive(places[step()] ?? 0);
  }

  /** Links to the manager's own pages open without loading it again. */
  function onclick(e: MouseEvent) {
    if (e.defaultPrevented || e.button || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    const a = e.target instanceof Element ? e.target.closest('a') : null;
    if (!a || a.target || a.origin !== location.origin || a.pathname !== '/') return;
    e.preventDefault();
    app.go(a.href, { replace: a.href === location.href });
  }

  /** A search is one step in the history, however much is typed. */
  function ontyped() {
    const now = tidy(typed);
    letGo();
    if (now === text) return;
    if (now && !history.state?.search) {
      leaveStep();
      history.pushState({ step: newStep(), search: true }, '', searchFor(now));
      shown = step();
    } else history.replaceState(history.state, '', searchFor(now));
    jumpedFrom = undefined;
    place = read(location);
    // The field stays in sight while it is typed in.
    scrollTo(0, 0);
  }

  function leaveSearch() {
    field?.blur();
    if (history.state?.search) history.back();
    else app.go('/', { replace: true });
  }

  function onkeydown(e: KeyboardEvent) {
    if (e.isComposing || e.defaultPrevented) return;
    const typing = e.target instanceof Element && e.target.matches('input, textarea, select');
    if (e.key === '/' && field && !typing && !e.ctrlKey && !e.metaKey && !e.altKey) {
      e.preventDefault();
      jumpedFrom = scrollY;
      field.focus();
      field.select();
    } else if (e.key === 'Escape' && (typing || text)) {
      e.preventDefault();
      if (text) return leaveSearch();
      if (document.activeElement === field && jumpedFrom !== undefined) scrollTo(0, jumpedFrom);
      jumpedFrom = undefined;
      (document.activeElement as HTMLElement).blur();
    }
  }

  function onpagehide() {
    leaveStep();
    const deletes = leaving.pending;
    leaving.finish(true);
    try {
      sessionStorage.setItem(PLACES, JSON.stringify(places));
      if (deletes) sessionStorage.setItem(LEFT, '1');
    } catch {}
  }

  const heading = $derived(
    { films: 'Films', search: text, title: '', notifications: 'Notifications', settings: 'Settings' }[place.page],
  );
</script>

<svelte:head>{#if heading}<title>{heading} · Media Core</title>{/if}</svelte:head>
<svelte:document onvisibilitychange={lookIfSeen} {onclick} />
<svelte:window
  {onkeydown}
  {onpopstate}
  {onpagehide}
  onwheel={letGo}
  ontouchmove={letGo}
  ononline={lookIfSeen}
  onpageshow={e => e.persisted && shelf.look()} />

{#if shelf.trouble === 'signin' || shelf.trouble === 'notadmin'}
  <header><b>Media Core</b></header>
  <main><Gate /></main>
{:else}
  <header>
    <form
      role="search"
      onsubmit={e => {
        e.preventDefault();
        search?.openFirst();
      }}>
      <label>
        <svg width="17" height="17" viewBox="0 0 22 22" fill="none" stroke="currentColor" stroke-width="2.6" aria-hidden="true">
          <circle cx="9.5" cy="9.5" r="6.5" />
          <path d="m14.5 14.5 5.5 5.5" />
        </svg>
        <input
          bind:this={field}
          bind:value={typed}
          oninput={ontyped}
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
      <a href="/" aria-current={place.page === 'films' ? 'page' : undefined}>Films</a>
      <a href="/#notifications" aria-current={place.page === 'notifications' ? 'page' : undefined}>
        Notifications{#if desk.news}<sup>{desk.news}</sup>{/if}
      </a>
      <a href="/#settings" aria-current={place.page === 'settings' ? 'page' : undefined}>Settings</a>
    </nav>
  </header>
  <main>
    {#if shelf.trouble}
      <Trouble {shelf} />
    {:else if place.page === 'title'}
      <TitlePage {place} />
    {:else if place.page === 'notifications'}
      <Notifications />
    {:else if place.page === 'settings'}
      <Settings part={place.part} />
    {:else}
      <!-- The wall stays as it is behind a search. -->
      <div hidden={!!text}><Films {shelf} /></div>
      {#if text}<Search bind:this={search} {text} {shelf} />{/if}
    {/if}
  </main>
  <footer><a href={inOld(place)}>Old manager</a></footer>
{/if}
<Notice />

<style>
  header {
    display: flex;
    align-items: center;
    gap: 34px;
    height: 76px;
    font-size: 15px;
  }
  form {
    width: 420px;
    margin-right: auto;
  }
  label {
    display: flex;
    align-items: center;
    gap: 12px;
    height: 42px;
    padding: 0 16px;
    background: var(--s);
    border-radius: 28px;
    color: var(--d);
    cursor: text;
  }
  svg {
    flex: none;
  }
  /* Enough to see where the typing goes, no more. */
  label:focus-within {
    box-shadow: inset 0 0 0 1.5px var(--hot);
    color: var(--hot);
  }
  input {
    color: var(--l);
    flex: 1;
    min-width: 0;
    height: 100%;
    padding: 0;
    outline: 0;
    font-size: 16px;
    appearance: none;
  }
  input::-webkit-search-cancel-button {
    display: none;
  }
  nav {
    display: flex;
    gap: 28px;
  }
  nav a {
    color: var(--d);
    font-weight: 620;
    white-space: nowrap;
  }
  nav a:hover,
  [aria-current] {
    color: var(--hot);
  }
  sup {
    margin-left: 6px;
    padding: 1px 5px;
    background: var(--hot);
    border-radius: 30px;
    color: var(--g);
    font-size: 12px;
    font-weight: 800;
    vertical-align: 2px;
    line-height: 1;
  }
  footer {
    max-width: 1440px;
    margin: auto;
    padding: 0 64px 34px;
    color: var(--d);
    font-size: 14px;
  }
  footer a:hover {
    color: var(--l);
  }
  main {
    min-height: calc(100vh - 150px);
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
    footer {
      padding: 0 24px 24px;
    }
  }
  @media (max-width: 640px) {
    header {
      flex-wrap: wrap;
      gap: 14px 20px;
      height: auto;
      padding-top: 16px;
      padding-bottom: 8px;
    }
    form {
      flex: 1 0 100%;
    }
  }
</style>
