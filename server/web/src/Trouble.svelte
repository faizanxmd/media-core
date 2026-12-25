<script lang="ts">
  import type { Shelf } from './shelf.svelte.ts';

  let { shelf }: { shelf: Shelf } = $props();
</script>

<!-- The library can't be shown at all. -->
<div class="trouble" role="alert">
  <h2>{shelf.trouble === 'offline' ? 'Can’t reach the server' : 'The server couldn’t open the library'}</h2>
  <button class="b get" onclick={() => shelf.look()} aria-disabled={shelf.asking}>{shelf.asking ? 'Trying…' : 'Try again'}</button>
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
