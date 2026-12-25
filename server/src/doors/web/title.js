
/* ---------- a title ---------- */
const titleCache = new Map();
async function v2title(id) {
  if (!titleCache.has(id)) titleCache.set(id, api('/api/v2/title/' + encodeURIComponent(id)).then(r => r.title).catch(e => { titleCache.delete(id); throw e; }));
  return titleCache.get(id);
}
const detailsCache = new Map();
function tmdbDetails(kind, id) {
  if (!id) return Promise.resolve(null);
  const k = kind + ':' + id;
  if (!detailsCache.has(k)) detailsCache.set(k, api(`/api/tmdb/details?kind=${kind}&tmdb=${id}`).catch(() => null));
  return detailsCache.get(k);
}
// Everything the title page shows: the library's title (if any), TMDB's facts, and for a
// series the chosen season and episode.
async function loadTitleData() {
  const p = page;
  let t = null, kind, tmdb;
  if (p.id) {
    t = await v2title(p.id);
    kind = t.kind === 'show' ? 'show' : 'movie'; tmdb = t.tmdb_id || 0;
  } else {
    kind = p.tmdbKind; tmdb = p.tmdb;
    const mine = titles.find(x => x.tmdb_id === tmdb && x.kind === kind);
    if (mine) { history.replaceState(null, '', '#title/' + encodeURIComponent(mine.id) + (p.season ? '/' + p.season + (p.episode ? '/' + p.episode : '') : '')); page = { ...p, id: mine.id, tmdb: 0, tmdbKind: '' }; return loadTitleData(); }
  }
  const details = await tmdbDetails(kind, tmdb);
  const d = { t, kind, tmdb, details, seasons: [], target: null, editions: [], titleId: t?.id || '' };
  if (kind === 'show') {
    const have = new Map();
    for (const s of still(t?.children)) have.set(s.season, s);
    const counts = new Map((details?.seasons || []).map(s => [s.season, s.episodes]));
    const numbers = [...new Set([...have.keys(), ...counts.keys()])].filter(n => n > 0).sort((a, b) => a - b);
    const season = p.season && numbers.includes(p.season) ? p.season : numbers[0] || 1;
    let eps = [];
    if (have.get(season)) eps = still((await v2title(have.get(season).id)).children);
    const total = Math.max(counts.get(season) || 0, ...eps.map(e => e.episode || 0), 0);
    const episode = p.episode && p.episode <= total ? p.episode : 0;
    d.seasons = numbers; d.season = season; d.total = total; d.eps = eps;
    d.episode = episode;
    const ep = eps.find(e => e.episode === episode);
    if (ep) { const full = await v2title(ep.id); d.editions = stillThere(full); d.titleId = ep.id; }
    d.target = { kind: 'show', tmdb, season, episode };
  } else {
    d.editions = stillThere(t);
    d.target = { kind: 'movie', tmdb };
  }
  d.key = tmdb ? `${kind}:${tmdb}` : (t ? 'title:' + t.id.replace(/[^A-Za-z0-9_-]/g, '') : '');
  return d;
}
// A title's copies without those just deleted.
const stillThere = t => (t?.editions || []).filter(e => !e.files?.length || still(e.files).length);
const episodeName = d => d.t.title + (d.episode ? ` S${pad(d.season)}E${pad(d.episode)}` : '');
let titleSeq = 0;
async function paintTitle(soft = false) {
  const me = ++titleSeq;
  if (!soft || !page.data) setHtml($('main'), `<article class="movie">${btn(icon('back') + 'Titles', 'back', 'crumb')}<div class="skel" style="height:150px"></div><div class="skel" style="height:220px"></div></article>`);
  try {
    const d = await loadTitleData();
    if (me !== titleSeq || page.name !== 'title') return;
    page.data = d;
    paintTitlePage(d);
    if (d.kind === 'show' && !d.episode) return;
    if (!d.editions.some(e => e.available) && d.tmdb && !relCache.has(relKey(d))) findReleases(d);
  } catch (err) {
    if (me !== titleSeq || err.message === 'signin') return;
    setHtml($('main'), `<article class="movie">${btn(icon('back') + 'Titles', 'back', 'crumb')}<p class="empty">${esc(err.message)}</p></article>`);
  }
}
const metaOf = d => ({ ...(d.details || {}), ...(d.t?.meta || {}) });
function credits(d) {
  const m = metaOf(d);
  const people = (m.director?.length ? m.director : m.creator || []).slice(0, 2).join(', ');
  return [d.t?.year || m.year, m.runtime ? dur(m.runtime * 60) : '', (m.genres || []).slice(0, 2).join(', '), people].filter(Boolean).join(' · ');
}
// A file's picture shape: measured when known, or the stored frame when it is wider than 16:9.
function aspect(info) {
  const near = (r, x) => Math.abs(r - x) < 0.025;
  const named = r => near(r, 2.35) ? '2.35:1' : r > 2.36 && r < 2.43 ? '2.39:1' : near(r, 1.85) ? '1.85:1' : near(r, 16 / 9) ? '1.78:1' : near(r, 4 / 3) ? '1.33:1' : r.toFixed(2) + ':1';
  if (info?.ar > 0) return named(info.ar);
  if (info?.w && info?.h) { const r = info.w / info.h; return r > 2 ? named(r) : named(r) + ' frame'; }
  return '';
}
const bestFile = e => (e?.files || []).find(f => f.best === 'local_permanent') || (e?.files || [])[0];
const locs = f => f?.locations || [];
const hasLoc = (f, k) => locs(f).some(l => l.kind === k && l.available);
function sourceLine(d) {
  const e = d.editions.find(x => x.available && x.is_default) || d.editions.find(x => x.available) || d.editions[0];
  const f = bestFile(e);
  const t = d.kind === 'show' ? titles.find(x => x.id === d.t?.id) : titles.find(x => x.id === d.titleId);
  const live = t ? jobsOf(t).filter(j => LIVE.includes(j.state)).filter(j => d.kind !== 'show' || (j.season === d.season && j.episode === d.episode)) : [];
  if (live.length) return progressHtml(live[0]) + jobControls(live[0]);
  if (!f) return '';
  if (!hasLoc(f, 'local_permanent') && !hasLoc(f, 'torbox_remote')) return '<span class="pill warn">Unavailable</span>';
  return `<span class="faint">${storedText(f)}</span>`;
}
// How much of a file is on this server. The server decides that by itself.
function storedText(f) {
  if (hasLoc(f, 'local_permanent') || f.cache_coverage >= 0.999) return 'Fully stored at home';
  return f.cache_coverage >= 0.01 ? 'Partly stored at home' : '';
}
function copyLabel(e, f) {
  if (e.label && e.label !== 'Default') return e.label;
  const i = f?.info || {};
  return [i.res, shortHdr(i.hdr)].filter(Boolean).join(' ') || 'Copy';
}
const factsHtml = pairs => `<dl class="facts">${pairs.map(([k, v]) => `<div><dt>${k}</dt><dd>${v}</dd></div>`).join('')}</dl>`;
function paintTitlePage(d) {
  const m = metaOf(d), t = d.t;
  const name = t?.title || m.title || 'Untitled';
  document.title = name + ' · Media Core';
  const where = d.kind === 'show' ? `S${pad(d.season)}E${pad(d.episode)} · ` : '';
  const settings = t ? btn(icon('adjust') + 'Title settings', 'title:settings', 'muted') + btn('Delete', 'title:delete', 'dangerGhost') : '';
  let html = `<article class="movie">${btn(icon('back') + (searchFor && $('q').value.trim() ? 'Search results' : 'Titles'), 'back', 'crumb')}
    <div class="identity">${poster(t?.meta?.poster || m.poster, 'cover', 'w342')}<div class="synopsis"><div class="heading"><h1 tabindex="-1">${esc(name)}</h1>${settings}</div>
    <div class="credits">${esc(credits(d))}</div>${m.overview ? `<p>${esc(m.overview)}</p>` : ''}
    ${needsMatch(t) ? `<p class="warning" style="margin-top:10px">This title isn't matched on TMDB yet. ${btn('Fix match', 'title:match', 'minor')}</p>` : ''}</div></div>`;
  if (d.kind === 'show') html += episodesHtml(d);
  if (d.editions.length) html += copiesHtml(d, where);
  html += d.kind === 'show' && !d.episode ? seasonHtml(d) : releasesHtml(d);
  html += '</article>';
  setHtml($('main'), html);
  pics($('main'));
}
// Episode zero is the season overview. Only individual episodes go to /releases/find.
function showRoute(season, episode = 0) {
  const base = page.id ? 'title/' + encodeURIComponent(page.id) : `tmdb/show/${page.tmdb}`;
  return base + '/' + season + (episode ? '/' + episode : '');
}
function episodesHtml(d) {
  if (!d.seasons.length) return '<p class="empty">Season information is unavailable.</p>';
  const have = new Set(d.eps.map(e => e.episode));
  const options = d.seasons.map(n => `<option value="${n}"${n === d.season ? ' selected' : ''}>Season ${n}</option>`).join('');
  const choice = (n, label, state) => `<button type="button" class="episode${n === d.episode ? ' selected' : state ? ' owned' : ''}" data-act="episode" data-ep="${n}" aria-pressed="${n === d.episode}" aria-label="${n ? 'Episode ' + n + (state ? ', in Titles' : '') : label}">${label}</button>`;
  return `<div class="seasonPicker"><div class="heading"><select aria-label="Season" data-change="season">${options}</select>
    <span class="faint">${have.size} of ${d.total} episodes in Titles</span>
    ${!d.episode && have.size ? btn('Delete season', 'season:delete', 'dangerGhost') : ''}</div>
    <div class="episodes">${choice(0, 'Full season')}${Array.from({length:d.total}, (_, i) => choice(i + 1, i + 1, have.has(i + 1))).join('')}</div></div>`;
}
const seasonPacks = new Map();
function seasonHtml(d) {
  if (!d.seasons.length) return '';
  if (!d.tmdb) return `<section>Match this show to find season packs. ${btn('Fix match', 'title:match', 'minor')}</section>`;
  if (!d.total) return '<p class="empty">No episodes listed for this season yet.</p>';
  const state = seasonPacks.get(relKey(d));
  const head = `<div class="heading"><h2>Season ${d.season} packs</h2>${state?.busy ? '' : btn(state ? 'Search again' : 'Find season packs', 'season:find', state ? 'muted' : 'primary')}</div>`;
  const cards = (state?.packs || []).map(x => `<div class="line"><span><strong>${esc([x.resolution, x.hdr, x.cached ? 'Instant' : 'On request'].filter(Boolean).join(' · '))}</strong>
    <small>${esc(x.title)}</small></span><div class="buttons">${btn('Add season', 'season:add', 'primary', '', `data-hash="${x.hash}"`)}</div></div>`).join('');
  const note = state?.busy || state?.message || (cards ? '' : state ? 'No season packs found. Choose an episode above to see individual releases.' : 'Look for one release covering all episodes, or choose a single episode above.');
  return `<section class="packs">${head}<p role="status" class="faint">${esc(note)}</p>${state?.busy ? '' : cards}</section>`;
}
function updateSeason(d, state) {
  seasonPacks.set(relKey(d), state);
  if (page.name === 'title' && page.data && relKey(page.data) === relKey(d)) paintTitlePage(page.data);
}
async function findSeason(d) {
  updateSeason(d, {busy:'Looking for season packs…'});
  try {
    // Discovery is episode-based. Shared hashes are candidates, never proof of completeness.
    const lookup = (n, season = d.season) => api(`/api/torbox/discover?kind=show&tmdb=${d.tmdb}&season=${season}&episode=${n}`);
    const [first, last] = await Promise.all([lookup(1), d.total > 1 ? lookup(d.total) : null]);
    const hashes = new Set((last || first).releases.map(x => x.hash));
    // Exclude series bundles that discovery also lists for a neighbouring season.
    const index = d.seasons.indexOf(d.season);
    const neighbours = [d.seasons[index - 1], d.seasons[index + 1]].filter(Boolean);
    if (first.releases.some(x => hashes.has(x.hash))) {
      for (const result of await Promise.all(neighbours.map(n => lookup(1, n)))) {
        for (const x of result.releases) hashes.delete(x.hash);
      }
    }
    const packs = first.releases.filter(x => hashes.has(x.hash) && /^[a-f0-9]{40}$/i.test(x.hash)
      && !/complete[ ._-]+series|all[ ._-]+seasons|(?:s|seasons?[ ._-]*)\d+\s*[-–+&]\s*s?\d+/i.test(x.title));
    updateSeason(d, {packs});
  } catch (err) { updateSeason(d, {message:err.message}); }
}
// Puts the whole pack in Titles, to stream like a film.
async function addSeason(d, hash) {
  const state = seasonPacks.get(relKey(d));
  if (!state?.packs?.some(p => p.hash === hash) || state.busy) return;
  const m = metaOf(d);
  updateSeason(d, {...state, busy:'Adding the season…'});
  try {
    await removeAll();
    const g = await api('/api/torbox/grab', 'POST', { hash, mode:'stream', kind:'show', tmdb:d.tmdb, title:d.t?.title || m.title || '', year:d.t?.year || m.year || 0 });
    const message = g.ready ? 'Added to Titles.' : 'TorBox is fetching this season. It appears in Titles when it is ready.';
    updateSeason(d, {...state, message});
    toast(message);
    if (g.ready) await loadLibrary();
  } catch (err) { updateSeason(d, {...state, message:err.message}); }
}
function copyDetailsPanel(e, f, several, canDelete) {
  const i = f?.info || {};
  const pairs = [
    ['Picture', [i.res, i.hdr || (i.res ? 'SDR' : ''), i.vcodec].filter(Boolean).join(' · ') || '—'],
    ['Audio', (i.tracks || []).join(', ') || i.audio || '—'],
    ['Bitrate', i.mbps ? `${i.mbps} Mb/s` : '—'],
    ['Aspect ratio', aspect(i) || '—'],
  ];
  const extras = [several ? btn('Link progress', 'edition:link', 'minor', '', `data-edition="${esc(e.id)}"`) : '', canDelete ? btn('Delete', 'copy:delete', 'dangerGhost', 'Delete this copy', `data-file="${esc(f.id)}"`) : ''].filter(Boolean).join('');
  return `<div class="inspect">${factsHtml(pairs.map(([k, v]) => [k, esc(v)]))}<p class="mono">${esc(f.filename)}</p>${extras ? `<div class="copyBar">${extras}</div>` : ''}</div>`;
}
// Unified copy/copies section: never shows unavailable copies when playable ones exist.
function copiesHtml(d, where = '') {
  const active = d.editions.filter(e => e.available);
  if (!active.length) {
    return `<section id="copies"><div class="copyCard dead"><div class="heading"><h2>${where}Unavailable</h2><span class="pill warn">No playable copy</span></div>
      <p class="faint" style="margin-top:10px">Its files are gone. ${d.kind === 'show' ? btn('Delete episode', 'episode:delete', 'minor') + ' or pick' : 'Delete it, or pick'} a new release below.</p>
      </div></section>`;
  }
  if (active.length === 1) {
    const e = active[0], f = bestFile(e);
    if (!f) return '';
    const i = f.info || {};
    const open = d.openCopy === f.id;
    const imax = /imax/i.test(e.label || '') || /\bimax\b/i.test(f.filename || '');
    const src = /remux/i.test(f.filename || '') ? 'Remux' : /web[-.\s]?dl/i.test(f.filename || '') ? 'WEB-DL' : /blu[-.\s]?ray/i.test(f.filename || '') ? 'Blu-ray' : '';
    const logos = specLogosHtml({ res: i.res, hdr: i.hdr, audio: i.audio, tracks: i.tracks, source: src, imax });
    const mbps = Number(i.mbps || 0);
    const ar = aspect(i) ? aspect(i).replace(/\s*frame$/i, '') : '';
    const stats = [
      mbps ? `<b class="${mbps >= 40 ? 'hi' : ''}">${mbps} Mb/s</b>` : '',
      f.size ? `<b>${bytes(f.size)}</b>` : '',
      ar ? `<span>${esc(ar)}</span>` : '',
    ].filter(Boolean).join('<span class="sep">·</span>');
    return `<section id="copies"><div class="copyCard">
      <div class="copyHead"><div class="copyTitle"><h2>${where}Your copy</h2><span class="source" id="liveSource">${sourceLine(d)}</span></div></div>
      <div class="copySpecs"><div class="pickLogos">${logos || '<span class="faint">Reading file…</span>'}</div>
        <div class="copyStats">${stats}${btn(open ? 'Hide details' : 'Details', 'copy:inspect', 'minor', '', `data-file="${esc(f.id)}"`)}</div></div>
      ${open ? copyDetailsPanel(e, f, false, d.kind === 'show') : ''}</div></section>`;
  }
  const rows = active.map(e => {
    const f = bestFile(e);
    if (!f) return '';
    const i = f.info || {}, open = d.openCopy === f.id;
    const flags = [e.is_default ? 'Preferred' : '', storedText(f)].filter(Boolean);
    const acts = !e.is_default ? btn('Use this', 'edition:default', 'muted', '', `data-edition="${esc(e.id)}"`) : '';
    return `<div class="edition${e.is_default ? ' rec' : ''}"><button type="button" class="compare" data-act="copy:inspect" data-file="${esc(f.id)}" aria-expanded="${open}">
      <span class="version">${ARROW}<span><strong>${esc(copyLabel(e, f))}</strong><small>${esc(flags.join(' · '))}</small></span></span>
      <span>${esc([i.res, shortHdr(i.hdr)].filter(Boolean).join(' ') || '—')}<small>${esc(aspect(i) || '')}</small></span>
      <span>${esc(i.tracks?.[0] || i.audio || '—')}</span>
      <span>${i.mbps ? `${i.mbps} Mb/s` : '—'}</span>
      <span>${f.size ? bytes(f.size) : '—'}</span>
    </button><div class="buttons">${acts}</div>${open ? copyDetailsPanel(e, f, true, true) : ''}</div>`;
  }).join('');
  return `<section id="copies"><div class="heading"><h2>${where}Your copies (${active.length})</h2><span class="source" id="liveSource">${sourceLine(d)}</span></div>
    <div class="comparison"><div class="compare labels2"><span>Copy</span><span>Picture</span><span>Audio</span><span>Bitrate</span><span>Size</span></div>${rows}</div></section>`;
}
