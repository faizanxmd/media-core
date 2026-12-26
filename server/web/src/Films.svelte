<script lang="ts">
  import { titlePage } from './library.ts';
  import Poster from './Poster.svelte';
  import type { Shelf } from './shelf.svelte.ts';

  let { shelf }: { shelf: Shelf } = $props();

  /** Two rows on a laptop. */
  const PLACES = 12;
</script>

<h1 class="hid" tabindex="-1">Films</h1>
{#if shelf.films?.length}
  <ul class="wall">
    {#each shelf.films as film (film.id)}
      <li>
        <a href={titlePage(film.id)} title={film.title}>
          {#key film.poster}<Poster {film} key={shelf.key} />{/key}
        </a>
      </li>
    {/each}
  </ul>
{:else if shelf.films}
  <h2>No films</h2>
{:else}
  <p class="hid" role="status">Loading films</p>
  <div class="wall waiting" aria-hidden="true">
    {#each { length: PLACES }}<i></i>{/each}
  </div>
{/if}

<style>
  a {
    display: block;
  }
  a:hover,
  a:focus-visible {
    outline: 4px solid var(--hot);
    outline-offset: 3px;
  }
  h2 {
    padding: 20px 0;
  }
</style>
