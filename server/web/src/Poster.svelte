<script lang="ts">
  import type { Attachment } from 'svelte/attachments';
  import { posterUrl, withKey, type Title } from './library.ts';

  interface Props {
    film: Pick<Title, 'title' | 'year' | 'poster'>;
    key: string;
    /** The name stands under the poster already. */
    captioned?: boolean;
    sizes?: string;
    /** An episode's picture: 16:9, not a poster. */
    wide?: boolean;
  }
  let {
    film,
    key,
    captioned = false,
    sizes = '(max-width: 640px) 31vw, (max-width: 1180px) 23vw, 202px',
    wide = false,
  }: Props = $props();
  const small = $derived(wide ? 300 : 342);

  // Drawn anew for each picture (`{#key}` where it is used), so how it starts is all it needs to know.
  // svelte-ignore state_referenced_locally
  let picture = $state<'coming' | 'here' | 'missing'>(film.poster ? 'coming' : 'missing');

  const onload = () => {
    picture = 'here';
  };
  const onerror = () => (picture = 'missing');

  /** An `<img>` can't send a key along, so a browser with one fetches the picture itself, once near. */
  const fetched =
    (poster: string): Attachment<HTMLImageElement> =>
    img => {
      const left = new AbortController();
      let url = '';
      const near = new IntersectionObserver(
        async seen => {
          if (!seen.some(s => s.isIntersecting)) return;
          near.disconnect();
          try {
            const res = await fetch(posterUrl(poster, 500), { headers: withKey(key), signal: left.signal });
            if (!res.ok) throw new Error();
            const bytes = await res.blob();
            if (left.signal.aborted) return;
            img.src = url = URL.createObjectURL(bytes);
          } catch {
            if (!left.signal.aborted) picture = 'missing';
          }
        },
        { rootMargin: '400px' },
      );
      near.observe(img);
      return () => {
        left.abort();
        near.disconnect();
        URL.revokeObjectURL(url);
      };
    };
</script>

<span class={['poster', { wide }]}>
  {#if !captioned}
    <span class={picture === 'missing' ? 'name' : 'hid'}><b>{film.title}</b> {film.year || ''}</span>
  {/if}
  {#if film.poster && picture !== 'missing'}
    {#if key}
      <img class={picture} alt="" {onload} {onerror} {@attach fetched(film.poster)} />
    {:else}
      <img
        class={picture}
        alt=""
        loading="lazy"
        {sizes}
        srcset="{posterUrl(film.poster, small)} {small}w, {posterUrl(film.poster, 500)} 500w"
        src={posterUrl(film.poster, small)}
        {onload}
        {onerror} />
    {/if}
  {/if}
</span>

<style>
  .poster {
    border-radius: 10px;
    display: block;
    position: relative;
    aspect-ratio: 2/3;
    background: var(--s);
    overflow: hidden;
    container-type: inline-size;
  }
  .wide {
    aspect-ratio: 16/9;
  }
  img {
    display: block;
    width: 100%;
    height: 100%;
    object-fit: cover;
    transition: opacity 0.2s;
  }
  .coming {
    opacity: 0;
  }
  /* No picture: the name stands where a poster has it. */
  .name {
    position: absolute;
    inset: auto 0 0;
    max-height: 100%;
    padding: 9cqi;
    overflow: hidden;
    color: var(--d);
    font-size: max(12px, 8cqi);
  }
  .name b {
    display: block;
    margin-bottom: 0.3em;
    color: var(--l);
    font-size: max(15px, 11cqi);
    font-weight: 820;
    letter-spacing: -0.03em;
    line-height: 1;
    overflow-wrap: anywhere;
    hyphens: auto;
  }
  @media (prefers-reduced-motion: reduce) {
    img {
      transition: none;
    }
  }
</style>
