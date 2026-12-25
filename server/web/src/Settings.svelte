<script lang="ts">
  import Connections from './settings/Connections.svelte';
  import Devices from './settings/Devices.svelte';
  import Releases from './settings/Releases.svelte';
  import Storage from './settings/Storage.svelte';
  import System from './settings/System.svelte';
  import { PARTS, type Part } from './where.ts';

  let { part }: { part: Part } = $props();
  const NAMES = { releases: 'Releases', storage: 'Storage', devices: 'Devices', connections: 'Connections', system: 'System' };
  const PAGES = { releases: Releases, storage: Storage, devices: Devices, connections: Connections, system: System };
  const Page = $derived(PAGES[part]);
</script>

<div class="page">
  <h1 tabindex="-1">Settings</h1>
  <nav aria-label="Parts of Settings">
    {#each PARTS as p (p)}<a href="/#settings/{p}" aria-current={p === part ? 'page' : undefined}>{NAMES[p]}</a>{/each}
  </nav>
  <Page />
</div>

<style>
  nav {
    display: flex;
    flex-wrap: wrap;
    gap: 6px 28px;
    margin: 4px 0 20px;
  }
  a {
    color: color-mix(in srgb, var(--l) 48%, var(--g));
    font-size: clamp(20px, 2.3cqw, 28px);
    font-weight: 835;
    font-stretch: 88%;
    letter-spacing: -0.035em;
  }
  a:hover {
    color: var(--d);
  }
  [aria-current] {
    color: var(--l);
  }
</style>
