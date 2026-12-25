<script lang="ts">
  import type { Shelf } from './shelf.svelte.ts';

  let { shelf }: { shelf: Shelf } = $props();
</script>

<!-- The library can't be shown at all. -->
<div class="trouble" role="alert">
  {#if shelf.trouble === 'signin'}
    <h2>This browser isn’t paired</h2>
    <a class="b" href="/">Sign in</a>
  {:else if shelf.trouble === 'notadmin'}
    <h2>Only an admin can manage films</h2>
  {:else}
    <h2>{shelf.trouble === 'offline' ? 'Can’t reach the server' : 'The server couldn’t open the library'}</h2>
    <button class="b" onclick={shelf.look} aria-disabled={shelf.asking}>{shelf.asking ? 'Trying…' : 'Try again'}</button>
  {/if}
</div>

<style>
  h2 {
    padding: 20px 0;
  }
  .b {
    margin-top: 6px;
  }
  .b[aria-disabled='true'] {
    opacity: 0.6;
  }
</style>
