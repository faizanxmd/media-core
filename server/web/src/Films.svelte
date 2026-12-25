<script lang="ts">
  import { onMount } from 'svelte';
  import { askLibrary, savedKey, shelf, titlePage, type Title, type Trouble } from './library.ts';
  import Poster from './Poster.svelte';

  const LOOK_AGAIN = 30_000;
  /** Two rows on a laptop. */
  const PLACES = 12;

  const key = savedKey();
  let films = $state.raw<Title[]>();
  let trouble = $state<Trouble>();
  let asking = $state(false);

  async function look() {
    if (asking) return;
    asking = true;
    const said = await askLibrary(key);
    asking = false;
    if ('titles' in said) {
      films = shelf(said.titles);
      trouble = undefined;
      return;
    }
    // Posters already here stay while the server is away, but not once this browser may not see them.
    const mayNot = said.trouble === 'signin' || said.trouble === 'notadmin';
    if (mayNot) films = undefined;
    if (!films) trouble = said.trouble;
  }

  const lookIfSeen = () => {
    if (!document.hidden) look();
  };
  onMount(() => {
    look();
    const again = setInterval(lookIfSeen, LOOK_AGAIN);
    return () => clearInterval(again);
  });
</script>

<!-- Coming back from a title's page may find the shelf changed. -->
<svelte:document onvisibilitychange={lookIfSeen} />
<svelte:window onpageshow={e => e.persisted && look()} ononline={lookIfSeen} />

<h1 class="hid">Films</h1>
{#if films?.length}
  <ul class="wall">
    {#each films as film (film.id)}
      <li>
        <a href={titlePage(film.id)} title={film.title}>
          {#key film.poster}<Poster {film} {key} />{/key}
        </a>
      </li>
    {/each}
  </ul>
{:else if films}
  <h2>No films</h2>
{:else if trouble}
  <div class="trouble" role="alert">
    {#if trouble === 'signin'}
      <h2>This browser isn’t paired</h2>
      <a class="b" href="/">Sign in</a>
    {:else if trouble === 'notadmin'}
      <h2>Only an admin can manage films</h2>
    {:else}
      <h2>{trouble === 'offline' ? 'Can’t reach the server' : 'The server couldn’t open the library'}</h2>
      <button class="b" onclick={look} aria-disabled={asking}>{asking ? 'Trying…' : 'Try again'}</button>
    {/if}
  </div>
{:else}
  <p class="hid" role="status">Loading films</p>
  <div class="wall waiting" aria-hidden="true">
    {#each { length: PLACES }}<i></i>{/each}
  </div>
{/if}

<style>
  .wall {
    display: grid;
    grid-template-columns: repeat(6, 1fr);
    gap: 20px;
    padding: 20px 0 64px;
    list-style: none;
  }
  a:not(.b) {
    display: block;
  }
  .wall a:hover,
  .wall a:focus-visible {
    outline: 4px solid var(--l);
    outline-offset: 3px;
  }
  /* A quick answer shows no empty places first. */
  .waiting {
    animation: appear 0.3s 0.25s both;
  }
  .waiting i {
    aspect-ratio: 2/3;
    background: var(--s);
  }
  @keyframes appear {
    from {
      opacity: 0;
    }
  }
  h2 {
    padding: 20px 0;
  }
  .trouble .b {
    margin-top: 6px;
  }
  .b[aria-disabled='true'] {
    opacity: 0.6;
  }
  @media (max-width: 1180px) {
    .wall {
      grid-template-columns: repeat(4, 1fr);
      gap: 14px;
      padding-top: 8px;
    }
  }
  @media (max-width: 640px) {
    .wall {
      grid-template-columns: repeat(3, 1fr);
      gap: 10px;
    }
  }
</style>
