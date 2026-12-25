<script lang="ts">
  import { useManager } from './manager.svelte.ts';

  // What was just done, and the way back. A question waits here too.
  const { leaving } = useManager();
  const note = $derived(leaving.note);
  function act() {
    const run = note?.act?.run;
    leaving.say(undefined);
    run?.();
  }
  const answer = (el: HTMLElement) => el.focus();
</script>

<div class="notice" role={note?.bad || note?.asks ? 'alert' : 'status'}>
  {#if note}
    <div class={{ bad: note.bad }}>
      <p>{note.text}</p>
      {#if note.asks}<button class="b" {@attach answer} onclick={() => leaving.say(undefined)}>Keep</button>{/if}
      {#if note.act}<button class="b get" onclick={act}>{note.act.label}</button>
      {:else if note.bad}<button class="b" onclick={() => leaving.say(undefined)}>Close</button>{/if}
    </div>
  {/if}
</div>

<style>
  .notice {
    position: fixed;
    inset: auto 0 0;
    z-index: 5;
  }
  .notice > div {
    display: flex;
    align-items: center;
    gap: 10px;
    min-height: 72px;
    padding: 12px max(64px, calc((100% - 1312px) / 2));
    background: var(--s2);
    border-top: 1px solid var(--s3);
  }
  p {
    margin-right: auto;
    font-weight: 640;
  }
  .b {
    flex: none;
  }
  .b:not(.get) {
    background: var(--s3);
  }
  .bad {
    border-color: var(--warn);
  }
  @media (max-width: 1180px) {
    .notice > div {
      padding: 12px 24px;
    }
  }
</style>
