<script lang="ts">
  import { onMount } from 'svelte';
  import { why } from './api.ts';
  import { useManager } from './manager.svelte.ts';

  // Before the films: the first setup, or letting this browser in.
  const app = useManager();
  const { shelf } = app;
  const POLL = 2000;
  const ASKED = 'web-manager-pairing';

  type Step = 'looking' | 'setup' | 'player' | 'wait' | 'over' | 'refused' | 'key' | 'failed';
  let step = $state<Step>('looking');
  let code = $state('');
  let error = $state('');
  let busy = $state(false);
  let timer: ReturnType<typeof setTimeout> | undefined;

  onMount(() => {
    begin();
    return () => clearTimeout(timer);
  });

  async function begin() {
    // It is let in already, but only to watch.
    if (shelf.trouble === 'notadmin') return (step = 'player');
    try {
      const { claimed } = await app.ask<{ claimed: boolean }>('/api/setup/state');
      if (!claimed) return (step = 'setup');
    } catch {}
    // A reload goes on with the same code.
    const before = remembered();
    if (before) {
      code = before.code;
      step = 'wait';
      return poll(before.poll);
    }
    newCode();
  }
  function remembered(): { code: string; poll: string } | undefined {
    try {
      return JSON.parse(sessionStorage.getItem(ASKED) ?? 'null') ?? undefined;
    } catch {}
  }
  function remember(asked?: { code: string; poll: string }) {
    try {
      if (asked) sessionStorage.setItem(ASKED, JSON.stringify(asked));
      else sessionStorage.removeItem(ASKED);
    } catch {}
  }

  async function newCode() {
    clearTimeout(timer);
    error = '';
    try {
      const r = await app.ask<{ code: string; poll: string }>('/api/v1/pair/start', { kind: 'web', name: 'Web Manager' });
      code = r.code;
      remember({ code: r.code, poll: r.poll });
      step = 'wait';
      poll(r.poll);
    } catch (e) {
      error = why(e);
      step = 'failed';
    }
  }
  function poll(secret: string) {
    clearTimeout(timer);
    timer = setTimeout(async () => {
      let state = 'pending';
      try {
        ({ state } = await app.ask<{ state: string }>('/api/v1/pair/poll', { poll: secret }));
      } catch (e) {
        if ((e as { status?: number }).status === 404) state = 'expired';
      }
      if (step !== 'wait' && step !== 'key') return;
      if (state === 'pending') return poll(secret);
      remember();
      if (state === 'approved') return enter();
      step = state === 'denied' ? 'refused' : 'over';
    }, POLL);
  }

  /** In with the cookie the server just gave, or with a key. */
  async function enter(key = '') {
    clearTimeout(timer);
    const was = shelf.key;
    shelf.key = key;
    await shelf.look(true);
    if (shelf.trouble === 'signin' && key) {
      shelf.key = was;
      error = 'That key isn’t one of this server’s';
      return;
    }
    if (shelf.trouble === 'notadmin') {
      // With a wrong key the server goes by the cookie, so all that is known is that this isn't enough.
      if (key) error = 'That key can’t manage films';
      else step = 'player';
      return;
    }
    try {
      if (key) localStorage.setItem('mc_token', key);
      else localStorage.removeItem('mc_token');
    } catch {}
    remember();
  }

  async function onkey(e: SubmitEvent & { currentTarget: HTMLFormElement }) {
    e.preventDefault();
    const key = String(new FormData(e.currentTarget).get('key')).trim();
    if (!key || busy) return;
    busy = true;
    error = '';
    await enter(key);
    busy = false;
  }
  async function claim(e: SubmitEvent & { currentTarget: HTMLFormElement }) {
    e.preventDefault();
    const said = new FormData(e.currentTarget);
    busy = true;
    error = '';
    try {
      await app.ask('/api/setup/claim', { code: String(said.get('code')).trim(), name: String(said.get('name')).trim() || 'Laptop' });
      await enter();
    } catch (err) {
      error = why(err);
    }
    busy = false;
  }
</script>

<svelte:head><title>Sign in · Media Core</title></svelte:head>
<div class="gate">
  {#if step === 'setup'}
    <h1>Set up Media Core</h1>
    <p>Start the server with --setup-code and it prints a code.</p>
    <form onsubmit={claim} autocomplete="off">
      <label>Setup code<input name="code" required spellcheck="false" /></label>
      <label>Name for this browser<input name="name" value="Laptop" maxlength="40" /></label>
      {#if error}<p class="alert" role="alert">{error}</p>{/if}
      <div class="acts"><button class="b get" disabled={busy}>Continue</button></div>
    </form>
  {:else if step === 'key'}
    <h1>Sign in</h1>
    <form onsubmit={onkey}>
      <label>Device key<input name="key" type="password" required autocomplete="off" /></label>
      {#if error}<p class="alert" role="alert">{error}</p>{/if}
      <div class="acts">
        <button class="b get" disabled={busy}>Sign in</button>
        <button type="button" class="x" onclick={() => ((error = ''), code ? (step = 'wait') : newCode())}>Use a code</button>
      </div>
    </form>
  {:else if step === 'wait'}
    <h1>Let this browser in</h1>
    <p class="code">{code}</p>
    <p>On a device that is already in as admin, open Notifications and choose “Allow as admin” for this code.</p>
    <div class="acts">
      <span class="m" role="status">Waiting…</span>
      <button class="x" onclick={() => (step = 'key')}>Use a key instead</button>
    </div>
  {:else if step !== 'looking'}
    <h1>
      {{ player: 'Only an admin can manage films', over: 'That code ran out', refused: 'This browser was refused', failed: 'No code yet' }[step]}
    </h1>
    <p>
      {{ player: 'This browser is in, but only to watch.', over: 'Codes last ten minutes.', refused: 'Someone chose Refuse on another device.', failed: error }[step]}
    </p>
    <div class="acts">
      <button class="b get" onclick={newCode}>Get a new code</button>
      <button class="x" onclick={() => ((error = ''), (step = 'key'))}>Use a key instead</button>
    </div>
  {/if}
</div>

<style>
  .gate {
    max-width: 680px;
    padding: 5vh 0 80px;
  }
  h1 {
    margin-bottom: 26px;
    font-size: clamp(40px, 5.6cqw, 72px);
  }
  p {
    max-width: 48ch;
    color: var(--d);
  }
  .code {
    margin: 0 0 20px;
    color: var(--l);
    font-size: clamp(48px, 11cqw, 110px);
    letter-spacing: 0.01em;
  }
  form {
    display: grid;
    gap: 18px;
    margin-top: 24px;
  }
  label {
    color: var(--d);
    font-size: 15px;
  }
  input {
    display: block;
    width: 100%;
    margin-top: 6px;
    padding: 14px;
    background: var(--s2);
    border-bottom: 1px solid var(--d);
    font-size: 18px;
  }
  .acts {
    margin-top: 22px;
  }
  .alert {
    color: var(--warn);
  }
</style>
