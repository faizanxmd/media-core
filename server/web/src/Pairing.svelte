<script lang="ts">
  import { KIND, type Waiting } from './desk.svelte.ts';
  import { useManager } from './manager.svelte.ts';

  // Devices that ask to come in.
  const app = useManager();
  const { desk, leaving } = app;
  let busy = $state('');

  async function answer(w: Waiting, role?: 'admin' | 'player') {
    busy = w.code;
    try {
      if (role) await app.ask('/api/pair/approve', { code: w.code, role });
      else await app.ask('/api/pair/deny', { code: w.code });
      leaving.say({ text: role ? `${w.name} can use Media Core${role === 'admin' ? ' as admin' : ''} now` : `${w.name} was refused` });
      await desk.lookDevices();
    } catch (e) {
      leaving.fail(e);
    }
    busy = '';
  }
</script>

{#each desk.waiting as w (w.code)}
  <div class="hot">
    <p class="code">{w.code}</p>
    <div>
      <h2>{w.name} wants to join</h2>
      <p>{[KIND[w.kind] ?? w.kind, w.address].filter(Boolean).join(', ')}. It should show the same code.</p>
    </div>
    <div class="acts">
      <button class="x" disabled={!!busy} onclick={() => answer(w)}>Refuse</button>
      <button class="b" disabled={!!busy} onclick={() => answer(w, 'admin')}>Allow as admin</button>
      <button class="b get" disabled={!!busy} onclick={() => answer(w, 'player')}>Allow</button>
    </div>
  </div>
{/each}

<style>
  .hot {
    display: grid;
    grid-template-columns: auto 1fr auto;
    gap: 14px 26px;
    align-items: center;
    margin: 12px 0;
    padding: 22px 26px;
    background: var(--l);
    color: var(--g);
  }
  h2 {
    font-size: 27px;
  }
  div > p {
    margin-top: 5px;
    color: color-mix(in srgb, var(--g) 78%, var(--l));
    font-size: 16px;
  }
  .hot > .code {
    margin: 0;
    color: var(--g);
    font-size: 44px;
  }
  .b {
    background: none;
    box-shadow: inset 0 0 0 1.5px color-mix(in srgb, var(--g) 45%, var(--l));
    color: var(--g);
  }
  .b.get {
    background: var(--g);
    box-shadow: none;
    color: var(--l);
  }
  .x,
  .x:hover:enabled {
    color: color-mix(in srgb, var(--g) 78%, var(--l));
  }
  button:focus-visible {
    outline-color: var(--g);
  }
  @container (max-width: 900px) {
    .hot {
      grid-template-columns: 1fr;
      padding: 18px 16px;
    }
  }
</style>
