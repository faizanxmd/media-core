<script lang="ts">
  import Films from './Films.svelte';
</script>

<!-- What isn't made yet opens in the manager in use today. -->
<header>
  <a class="search" href="/#search">
    <svg width="20" height="20" viewBox="0 0 22 22" fill="none" stroke="currentColor" stroke-width="2.6" aria-hidden="true">
      <circle cx="9.5" cy="9.5" r="6.5" />
      <path d="m14.5 14.5 5.5 5.5" />
    </svg>
    Search
  </a>
  <nav aria-label="Pages">
    <a href="/new" aria-current="page">Films</a>
    <a href="/#settings/activity">Notifications</a>
    <a href="/#settings">Settings</a>
  </nav>
</header>
<main>
  <Films />
</main>

<style>
  header {
    display: flex;
    align-items: center;
    gap: 34px;
    height: 96px;
  }
  .search {
    display: flex;
    align-items: center;
    gap: 14px;
    width: 520px;
    height: 52px;
    margin-right: auto;
    padding: 0 18px;
    background: var(--s);
    color: var(--d);
    font-size: 19px;
  }
  .search svg {
    color: var(--l);
  }
  nav {
    display: flex;
    gap: 34px;
  }
  nav a {
    color: var(--d);
    font-weight: 620;
  }
  a:hover,
  [aria-current] {
    color: var(--l);
  }
  @media (max-width: 1180px) {
    header,
    nav {
      gap: 20px;
    }
    .search {
      flex: 1;
      width: auto;
    }
  }
  @media (max-width: 640px) {
    header {
      flex-wrap: wrap;
      gap: 14px 20px;
      height: auto;
      padding-top: 16px;
    }
    .search {
      flex: 1 0 100%;
    }
  }
</style>
