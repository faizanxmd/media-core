
/* ---------- titles ---------- */
function shortHdr(h) {
  h = h || '';
  return /dolby|dv/i.test(h) ? 'Dolby Vision' : /10\+/.test(h) ? 'HDR10+' : /hdr10/i.test(h) ? 'HDR10' : /hlg/i.test(h) ? 'HLG' : h ? 'HDR' : '';
}
function badge(res) {
  const r = String(res || '');
  const q = /4320|8k/i.test(r) ? '8k' : /2160|4k/i.test(r) ? '4k' : /1440/.test(r) ? 'qhd' : /1080/.test(r) ? 'fhd' : /720/.test(r) ? 'hd' : /^(480|576)p$/.test(r) ? 'sd' : '';
  return q ? `<span class="icon" role="img" aria-label="${esc(r)}">${(iconSet || (icon(''), iconSet))['q-' + q] || esc(r)}</span>` : esc(r);
}
function pictureCell(q) {
  if (!q) return '<span class="faint">—</span>';
  return `${badge(q.res)} ${esc(shortHdr(q.hdr))}`;
}
const onServer = t => t.storage?.local_permanent || 0;
const inCloud = t => (t.storage?.torbox_remote || 0) + (t.storage?.managed_sparse_cache || 0);
const isArchived = t => (t.storage?.files || 0) === 0 && !jobsOf(t).some(j => LIVE.includes(j.state));
function attention(t) {
  return !isArchived(t) && (needsMatch(t) || missingOf(t) > 0 || !t.available || jobsOf(t).some(j => j.state === 'failed'));
}
function visibleTitles() {
  const f = view.filter;
  const list = titles.filter(t => !isArchived(t) && (f === 'all' || (f === 'movie' && t.kind === 'movie') || (f === 'show' && t.kind === 'show')
    || (f === 'downloading' && jobsOf(t).some(j => LIVE.includes(j.state))) || (f === 'attention' && attention(t))
    || (f === 'server' && onServer(t)) || (f === 'torbox' && inCloud(t))));
  const by = {
    added: (a, b) => (b.added_at || 0) - (a.added_at || 0),
    name: (a, b) => a.title.localeCompare(b.title),
    size: (a, b) => (b.storage?.bytes || 0) - (a.storage?.bytes || 0),
    year: (a, b) => (b.year || 0) - (a.year || 0),
  }[view.sort] || ((a, b) => a.title.localeCompare(b.title));
  return list.sort((a, b) => by(a, b) || a.title.localeCompare(b.title));
}
// What a title needs or has, and the one action that fits.
function statusOf(t) {
  const js = jobsOf(t), live = js.filter(j => LIVE.includes(j.state));
  if (live.length > 1) return [`${live.length} downloads`, ''];
  if (live.length) return [progressHtml(live[0]), jobControls(live[0]).replace(/<button[^>]*job:cancel[\s\S]*?<\/button>/, '')];
  const failed = js.find(j => j.state === 'failed');
  if (failed) return ['<span class="warning">Download failed</span>', jobControls(failed)];
  if (!t.available) return ['<span class="warning">Unavailable</span>', ''];
  if (needsMatch(t)) return ['<span class="warning">Needs a match</span>', btn('Fix', 'open', 'muted', 'Fix the match for ' + t.title, `data-id="${esc(t.id)}"`)];
  if (missingOf(t)) return [`<span class="warning">${missingOf(t)} missing</span>`, ''];
  const files = t.storage?.files || 0, local = onServer(t);
  if (files && local >= files) return [`<span class="pill on">${icon('downloaded')}On server</span>`, ''];
  if (local) return [`<span class="pill on">${local}/${files} on server</span>`, ''];
  if (inCloud(t)) return ['<span class="pill cloud">Cloud</span>', ''];
  return ['<span class="faint">No copy</span>', ''];
}
function titleRow(t) {
  const [state, action] = statusOf(t);
  const meta = [t.year, t.kind === 'show' ? `${t.episodes || 0} episode${t.episodes === 1 ? '' : 's'}` : '', t.editions > 1 ? `${t.editions} copies` : ''].filter(Boolean).join(' · ');
  return `<div class="entry"><div class="row">
    <button type="button" class="name" data-act="open" data-id="${esc(t.id)}">${poster(t.poster, 'poster', 'w92')}<span><strong>${esc(t.title)}</strong><small>${esc(meta)}</small></span></button>
    <span class="pic">${pictureCell(t.quality)}</span><span class="audio">${esc(t.quality?.audio || '')}</span>
    <span class="size">${t.storage?.bytes ? bytes(t.storage.bytes) : ''}</span>
    <span class="state" data-live="${esc(t.id)}">${state}</span>
    <span class="buttons" data-live-act="${esc(t.id)}">${action}${btn(ARROW, 'open', 'tool', 'Open ' + t.title, `data-id="${esc(t.id)}"`)}</span>
  </div></div>`;
}
function paintTitles() {
  document.title = 'Titles · Media Core';
  if (!libraryLoaded) { setHtml($('main'), `<div class="top"><h1>Titles</h1></div>${'<div class="skel"></div>'.repeat(5)}`); return; }
  const list = visibleTitles();
  const sel = (label, opts, v, act) => `<select aria-label="${label}" data-change="${act}">${opts.map(([k, l]) => `<option value="${k}"${k === v ? ' selected' : ''}>${l}</option>`).join('')}</select>`;
  setHtml($('main'), `<div class="top"><h1>Titles</h1><span class="count">${list.length}</span><div class="tools">${sel('Filter titles', FILTERS, view.filter, 'filter')}${sel('Sort titles', SORTS, view.sort, 'sort')}${btn(icon('add') + 'Add title', 'add', 'primary')}</div></div>`
    + (list.length ? `<div class="row labels"><span class="name">Title</span><span class="pic">Picture</span><span class="audio">Audio</span><span class="size">Size</span><span class="state">Status</span></div>${list.map(titleRow).join('')}`
      : `<p class="empty">${titles.length ? 'No titles in this view.' : 'No titles yet. Use Add title to find one.'}</p>`));
  pics($('main'));
}
// Download progress without repainting the page: only the status cells change.
function paintLive() {
  if (page.name === 'titles' && typeof document.querySelectorAll === 'function') {
    for (const t of titles) {
      const cell = document.querySelector?.(`[data-live="${CSS.escape(t.id)}"]`);
      if (!cell) continue;
      const [state, action] = statusOf(t);
      setHtml(cell, state);
      const acts = document.querySelector(`[data-live-act="${CSS.escape(t.id)}"]`);
      if (acts) setHtml(acts, action + btn(ARROW, 'open', 'tool', 'Open ' + t.title, `data-id="${esc(t.id)}"`));
    }
  }
  if (page.name === 'title') { const s = $('liveSource'); if (s && page.data) setHtml(s, sourceLine(page.data)); }
}

/* ---------- search: titles here and on TMDB ---------- */
const searchCache = new Map();
let searchSeq = 0, searchHits = null, searchFor = '', searchAbort = null;
function paintSearch() {
  const text = $('q').value.trim();
  document.title = 'Search · Media Core';
  const local = text ? titles.filter(t => norm(`${t.title} ${t.year || ''}`).includes(norm(text))).slice(0, 8) : [];
  const hits = searchFor === text ? searchHits : null;
  const tmdbRows = hits?.list?.filter(h => !local.some(t => t.tmdb_id === h.tmdb && t.kind === h.kind)).map(h => {
    const mine = titles.find(t => t.tmdb_id === h.tmdb && t.kind === h.kind);
    return `<div class="hit"><button type="button" class="name" data-act="${mine ? 'open' : 'tmdb'}" data-id="${esc(mine?.id || '')}" data-kind="${h.kind}" data-tmdb="${h.tmdb}">${poster(h.poster, 'poster', 'w92')}<span><strong>${esc(h.title)}</strong><small>${esc([h.year, h.kind === 'show' ? 'Series' : 'Film'].filter(Boolean).join(' · '))}${h.overview ? ' · ' + esc(cap(h.overview, 110)) : ''}</small></span></button>
      ${mine ? btn(icon('watched') + 'In Titles' + ARROW, 'open', 'minor known', '', `data-id="${esc(mine.id)}"`) : btn('Find releases' + ARROW, 'tmdb', 'muted', '', `data-kind="${h.kind}" data-tmdb="${h.tmdb}"`)}</div>`;
  }).join('') || '';
  const status = !hits ? '<p class="faint">Searching…</p><div class="skel"></div><div class="skel"></div>'
    : hits.error ? `<p class="faint">${esc(hits.error)}</p>`
    : tmdbRows ? `${tmdbRows}${hits.pending ? '<p class="faint">Checking AI matches…</p>' : ''}`
    : hits.pending ? '<p class="faint">Understanding your search…</p><div class="skel"></div><div class="skel"></div>'
    : local.length ? '' : '<p class="faint">No matching title.</p>';
  setHtml($('main'), `<div class="lookup">${btn(icon('back') + 'Titles', 'home', 'crumb')}
    <h1>${text ? 'Search results' : 'Add a title'}</h1>
    ${!text ? '<p class="faint">Search for a film or series.</p>' : ''}
    ${local.length ? `${local.map(t => `<div class="hit"><button type="button" class="name" data-act="open" data-id="${esc(t.id)}">${poster(t.poster, 'poster', 'w92')}<span><strong>${esc(t.title)}</strong><small>${esc([t.year, t.kind === 'show' ? 'Series' : 'Film'].filter(Boolean).join(' · '))}</small></span></button>${btn('In Titles' + ARROW, 'open', 'muted', '', `data-id="${esc(t.id)}"`)}</div>`).join('')}` : ''}
    ${text ? status : ''}
  </div>`);
  pics($('main'));
  if (text && searchFor !== text) runSearch(text);
}
function mergeHits(primary, secondary) {
  const seen = new Set(), out = [];
  for (const h of [...primary, ...secondary]) {
    const k = `${h.kind}:${h.tmdb}`;
    if (seen.has(k)) continue;
    seen.add(k);
    out.push(h);
    if (out.length >= 16) break;
  }
  return out;
}
async function runSearch(text) {
  const me = ++searchSeq;
  if (searchAbort) searchAbort.abort();
  searchAbort = typeof AbortController === 'function' ? new AbortController() : null;
  const signal = searchAbort?.signal;
  searchFor = text; searchHits = null;
  // A pasted link is no title, and may be private: it isn't sent anywhere.
  if (/^(https?:|magnet:)/i.test(text)) { searchHits = { list: [] }; if (page.name === 'search') paintSearch(); return; }
  const cached = searchCache.get(text);
  if (cached) { searchHits = cached; if (page.name === 'search') paintSearch(); return; }
  const q = encodeURIComponent(text);
  const lookup = kind => api(`/api/tmdb/search?kind=${kind}&q=${q}`, 'GET', null, { signal }).catch(() => null);
  const exact = r => norm(r.title) === norm(text) ? 0 : norm(r.title).startsWith(norm(text)) ? 1 : 2;
  let multiRes = null, smartRes = null, multiDone = false, smartDone = text.length < 3;
  const update = () => {
    if (me !== searchSeq) return;
    const pending = !multiDone || !smartDone;
    const multiList = [...(multiRes?.results || [])].sort((a, b) => exact(a) - exact(b));
    const list = mergeHits(smartRes?.results || [], multiList);
    if (!pending && !multiRes && !smartRes) {
      searchHits = { error: "TMDB couldn't be searched: Search unavailable" };
    } else {
      searchHits = { list, pending };
      if (!pending && list.length) {
        if (searchCache.size >= 50) searchCache.delete(searchCache.keys().next().value);
        searchCache.set(text, searchHits);
      }
    }
    if (page.name === 'search') paintSearch();
  };
  const jobs = [lookup('multi').then(r => { multiRes = r; multiDone = true; update(); })];
  if (!smartDone) jobs.push(lookup('smart').then(r => { smartRes = r; smartDone = true; update(); }));
  await Promise.all(jobs);
}
let searchTimer = null;
$('q').oninput = () => {
  clearTimeout(searchTimer);
  const text = $('q').value.trim();
  if (!text && searchAbort) { searchAbort.abort(); searchAbort = null; }
  searchTimer = setTimeout(() => { if (page.name !== 'search') go('search'); else paintSearch(); }, text && !searchCache.has(text) ? 200 : 0);
};
$('q').onkeydown = e => {
  if (e.key === 'Escape') { $('q').value = ''; $('q').blur(); if (page.name === 'search') go('titles'); }
  if (e.key === 'Enter') { if (searchFor !== $('q').value.trim()) { e.preventDefault(); clearTimeout(searchTimer); if (page.name !== 'search') go('search'); else paintSearch(); return; } const first = document.querySelector('#main .hit .name'); if (first) { e.preventDefault(); first.click(); } }
};
