<script lang="ts">
  import { onMount } from 'svelte';
  import { why } from '../api.ts';
  import { useManager } from '../manager.svelte.ts';
  import { choice, criterion, PARAM, rulesOf, whole, type Prefs, type Rule, type Said } from '../prefs.ts';

  // What every release should be, unless a title has its own wishes.
  const app = useManager();
  let criteria = $state.raw<Said['criteria']>([]);
  let rules = $state<Record<string, Rule>>({});
  let note = $state('');
  let written = $state('');
  let fresh = $state<string[]>([]);
  let said = $state('');
  let trouble = $state('');
  let busy = $state(false);

  async function read() {
    trouble = '';
    try {
      take(await app.ask<Said>('/api/releases/prefs'));
    } catch (e) {
      trouble = why(e);
    }
  }
  onMount(read);
  function take(p: Said) {
    criteria = p.criteria;
    rules = rulesOf(p.defaults);
    note = written = typeof p.defaults.note === 'string' ? p.defaults.note : '';
  }

  /** What was saved last, for Undo. */
  let before: { rules: Record<string, Rule>; note: string } | undefined;
  let saving = Promise.resolve();
  function save() {
    // A choice that needs a word or number waits for it.
    if (!whole(rules)) return;
    const defaults: Prefs = { ...$state.snapshot(rules) };
    if (note) defaults.note = note as never;
    saving = saving.then(async () => {
      try {
        await app.ask('/api/releases/prefs', { defaults });
        app.finds.forget();
      } catch (e) {
        app.leaving.fail(e);
        await read();
      }
    });
    return saving;
  }

  function choose(key: string, value: string) {
    if (value === 'any') delete rules[key];
    else rules[key] = { value, required: rules[key]?.required ?? false, param: '' };
    settle();
  }
  function need(key: string, level: 0 | 1 | 2) {
    if (!level) delete rules[key];
    else rules[key] = { ...(rules[key] ?? { value: criteria.find(c => c.key === key)!.values[0]!, param: '' }), required: level === 2 };
    settle();
  }
  function settle() {
    fresh = [];
    said = '';
    save();
  }

  async function tell(e: SubmitEvent) {
    e.preventDefault();
    const text = written.trim();
    if (busy || text === note) return;
    busy = true;
    said = '';
    try {
      const was = { rules: $state.snapshot(rules), note };
      if (text) {
        const r = await app.ask<{ prefs: Prefs; unsupported?: string[]; notice?: string }>('/api/releases/interpret', { text });
        const got = rulesOf(r.prefs);
        fresh = Object.keys(got);
        Object.assign(rules, got);
        said = [
          fresh.length ? `Set ${fresh.map(k => criterion(k).toLowerCase()).join(', ')}` : 'No rule found in that',
          r.unsupported?.length && `Not understood: ${r.unsupported.join(', ')}`,
          r.notice,
        ]
          .filter(Boolean)
          .join('. ');
      }
      note = text;
      before = was;
      await save();
    } catch (err) {
      app.leaving.fail(err);
    }
    busy = false;
  }
  function undo() {
    if (!before) return;
    ({ rules, note } = before);
    written = note;
    before = undefined;
    settle();
  }
  const LEVELS = ['Any', 'Preferred', 'Required'] as const;
</script>

{#if trouble}
  <div class="hint" role="alert"><p>{trouble}</p><button class="b" onclick={read}>Try again</button></div>
{:else if criteria.length}
  <form onsubmit={tell}>
    <div class="ask">
      <input bind:value={written} aria-label="Say what you want in every release" placeholder="Prefer IMAX, English is a must, under 50 GB…" maxlength="240" autocomplete="off" />
      <button aria-label="Set" disabled={busy}>→</button>
    </div>
  </form>
  <div role="status">
    {#if said}<div class="line"><p class="m">{said}</p><button class="b" onclick={undo}>Undo</button></div>{/if}
  </div>
  {#each criteria as { key, values } (key)}
    {const rule = $derived(rules[key])}
    {const level = $derived(!rule ? 0 : rule.required ? 2 : 1)}
    <div class={['crit', { new: fresh.includes(key) }]}>
      <label for="c-{key}">{criterion(key)}</label>
      <div class="value">
        <select id="c-{key}" value={rule?.value ?? 'any'} class={{ any: !rule }} onchange={e => choose(key, e.currentTarget.value)}>
          <option value="any">Any</option>
          {#each values as v (v)}<option value={v}>{choice(key, v)}</option>{/each}
        </select>
        {#if rule && rule.value in PARAM}
          <input
            aria-label="{criterion(key)}, {choice(key, rule.value)}"
            placeholder={PARAM[rule.value]}
            value={rule.param}
            maxlength="35"
            inputmode={rule.value === 'other' ? 'text' : 'decimal'}
            onchange={e => ((rule.param = e.currentTarget.value.trim()), settle())} />
          {#if rule.value === 'max'}<span class="m">GB</span>{/if}
        {/if}
      </div>
      <div class="seg" role="group" aria-label="{criterion(key)}: how much it matters">
        {#each LEVELS as l, n (l)}<button aria-pressed={level === n} onclick={() => need(key, n as 0 | 1 | 2)}>{l}</button>{/each}
      </div>
    </div>
  {/each}
{/if}

<style>
  form {
    margin-bottom: 10px;
  }
  .crit {
    display: grid;
    grid-template-columns: 22% minmax(0, 1fr) auto;
    gap: 14px;
    align-items: center;
    min-height: 70px;
    border-top: 1px solid var(--r);
  }
  .crit:first-of-type {
    border: 0;
  }
  label {
    font-weight: 640;
  }
  .new label::after {
    content: '';
    display: inline-block;
    width: 8px;
    height: 8px;
    margin-left: 9px;
    border-radius: 50%;
    background: var(--hot);
    vertical-align: 2px;
  }
  .value {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .value input {
    width: 110px;
    height: 46px;
    padding: 0 12px;
    background: var(--s2);
    font-size: 16px;
  }
  select {
    width: 100%;
    max-width: 300px;
    height: 46px;
    padding: 0 36px 0 14px;
    background: var(--s2)
      url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 10 6'%3E%3Cpath d='M1 1l4 4 4-4' fill='none' stroke='%23a6abb9' stroke-width='1.6'/%3E%3C/svg%3E")
      no-repeat right 14px center/10px;
    font-size: 16px;
    font-weight: 650;
    appearance: none;
    cursor: pointer;
  }
  option {
    background: var(--s);
  }
  .any {
    color: var(--d);
  }
  .seg {
    border-radius: 12px;
    display: flex;
    background: var(--s2);
  }
  .seg button {
    height: 46px;
    padding: 0 15px;
    color: var(--d);
    font-size: 15px;
    text-align: center;
  }
  .seg button:hover {
    color: var(--l);
  }
  .seg button[aria-pressed='true'] {
    background: #423346;
    color: #f1c6e4;
  }
  @container (max-width: 760px) {
    .crit {
      grid-template-columns: 1fr minmax(0, 1.6fr);
      padding: 14px 0;
    }
    .seg {
      grid-column: 1/-1;
    }
    .seg button {
      flex: 1;
    }
  }
</style>
