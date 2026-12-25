<script lang="ts">
  import Fetching from './Fetching.svelte';
  import Finder from './Finder.svelte';
  import { targetKey, type Target } from './finds.svelte.ts';
  import { useManager } from './manager.svelte.ts';
  import { bestFile, framing, hasHash, kept, shortHdr, type Edition, type Whole } from './titles.ts';
  import { bytes } from './words.ts';

  // A film or an episode that is here: what the file is, its other copies, and other releases of it.
  interface Props {
    t: Whole;
    copies: Edition[];
    name: string;
    year?: number;
    target?: Target;
    ondeleted: () => void;
  }
  let { t, copies, name, year, target, ondeleted }: Props = $props();
  const app = useManager();
  const { leaving } = app;

  let open = $state<'' | 'details' | 'releases'>('');
  const toggle = (what: typeof open) => () => (open = open === what ? '' : what);

  const file = $derived(bestFile(copies[0]!));
  const i = $derived(file.info ?? {});
  const UNKNOWN = '';
  const about = $derived<[string, [string, string][]][]>([
    [
      'Picture',
      [
        ['Resolution', i.w && i.h ? `${i.w} × ${i.h}` : (i.res ?? UNKNOWN)],
        ['Visible picture', framing(i)],
        ['HDR', i.hdr || (i.res ? 'None' : UNKNOWN)],
        ['Bitrate', i.mbps ? `${i.mbps} Mbps, sound included` : UNKNOWN],
        ['Frame rate', i.fps ? `${i.fps} fps` : UNKNOWN],
        ['Codec', [i.vcodec, i.vbits && `${i.vbits}-bit`].filter(Boolean).join(', ')],
      ],
    ],
  ]);
  const tracks = $derived(
    (i.tracks?.length ? i.tracks : i.audio ? [i.audio] : []).map((track, n) => {
      const [sound, language] = track.split(' · ');
      return { sound, language, called: i.track_titles?.[n] };
    }),
  );
  let choosing = $state('');
  async function prefer(e: Edition) {
    choosing = e.id;
    try {
      await app.ask('/api/v2/editions/default', { title_id: t.id, edition_id: e.id });
      await app.changed();
    } catch (err) {
      leaving.fail(err);
    }
    choosing = '';
  }
  const summary = (e: Edition) => {
    const f = bestFile(e);
    return [e.label !== 'Default' && e.label, f.info?.res, shortHdr(f.info?.hdr)].filter(Boolean).join(' · ') || f.filename;
  };
</script>

<div class="bar">
  <p>{kept(file)} · {bytes(file.size)}</p>
  <button class="b" aria-expanded={open === 'details'} onclick={toggle('details')}>Details {open === 'details' ? '−' : '＋'}</button>
  {#if target}
    <button class="b" aria-expanded={open === 'releases'} onclick={toggle('releases')}>Other releases {open === 'releases' ? '−' : '＋'}</button>
  {/if}
</div>
{#if target}<Fetching of={targetKey(target)} />{/if}

{#if open === 'details'}
  <section>
    <h2>Details</h2>
    {#each about as [what, facts] (what)}
      <div class="cat">
        <h3>{what}</h3>
        <dl class="grid">
          {#each facts as [k, v] (k)}<div><dt>{k}</dt><dd class={{ unknown: !v }}>{v || 'Unknown'}</dd></div>{/each}
        </dl>
      </div>
    {/each}
    <div class="cat">
      <h3>Sound</h3>
      <ul>
        {#each tracks as track, n (n)}
          <li><b>{track.language ?? 'Unknown language'}</b><span>{track.sound}</span><span>{track.called}</span></li>
        {:else}<li class="unknown">Unknown</li>{/each}
      </ul>
    </div>
    <div class="cat">
      <h3>Subtitles</h3>
      <p class={{ unknown: !i.subs?.length }}>{i.subs?.join(', ') || (i.res ? 'None in the file' : 'Unknown')}</p>
    </div>
    <div class="cat">
      <h3>{copies.length > 1 ? 'Copies' : 'File'}</h3>
      <div>
        {#each copies as e (e.id)}
          {const f = $derived(bestFile(e))}
          <div class="copy">
            {#if copies.length > 1}
              <p><b>{summary(e)}</b><small>{[kept(f), bytes(f.size), f.info?.mbps && `${f.info.mbps} Mbps`].filter(Boolean).join(' · ')}</small></p>
              {#if e === copies[0]}<span class="m">Plays first</span>
              {:else}<button class="b" disabled={!!choosing} onclick={() => prefer(e)}>Play this first</button>{/if}
              <button class="x" onclick={() => leaving.remove({ file_id: f.id }, `This copy of ${name}`)}>Delete copy</button>
            {/if}
            <p class="file">{f.filename}</p>
          </div>
        {/each}
      </div>
    </div>
    <div class="acts end">
      <button class="b" onclick={() => leaving.remove({ id: t.id }, name, ondeleted)}>Delete {copies.length > 1 ? 'all copies' : t.kind === 'episode' ? 'episode' : 'film'}</button>
    </div>
  </section>
{:else if open === 'releases' && target}
  <section>
    <Finder {target} {name} {year} owned={copies} heading="Other releases" ongot={() => (open = '')} isMine={hash => hasHash(copies, hash)} />
  </section>
{/if}

<style>
  .cat {
    display: grid;
    grid-template-columns: 21% 1fr;
    gap: 3%;
    padding: 26px 0;
    border-bottom: 1px solid var(--r);
  }
  .grid {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    gap: 20px 22px;
  }
  dt {
    margin-bottom: 3px;
    color: var(--d);
    font-size: 14px;
  }
  dd,
  .cat > p {
    font-weight: 650;
    overflow-wrap: anywhere;
  }
  .unknown {
    color: var(--d);
    font-weight: 500;
  }
  ul {
    padding: 0;
    list-style: none;
  }
  li {
    display: grid;
    grid-template-columns: 1fr 1.2fr 1.4fr;
    gap: 4px 18px;
    padding: 9px 0;
    border-top: 1px solid var(--r);
  }
  li:first-child {
    padding-top: 0;
    border: 0;
  }
  li b {
    font-weight: 650;
  }
  li span {
    color: var(--d);
    overflow-wrap: anywhere;
  }
  .copy {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 10px;
  }
  .copy + .copy {
    margin-top: 18px;
    padding-top: 18px;
    border-top: 1px solid var(--r);
  }
  .copy p:first-child:not(.file) {
    margin-right: auto;
  }
  .copy b {
    font-weight: 650;
  }
  small {
    display: block;
    color: var(--d);
    font-size: 14px;
  }
  .file {
    flex: 1 0 100%;
    color: var(--d);
    font-size: 15px;
    overflow-wrap: anywhere;
  }
  .end {
    margin-top: 26px;
  }
  @container (max-width: 700px) {
    .cat {
      grid-template-columns: 1fr;
      gap: 14px;
    }
    .grid {
      grid-template-columns: 1fr 1fr;
    }
    li {
      grid-template-columns: 1fr 1fr;
    }
  }
</style>
