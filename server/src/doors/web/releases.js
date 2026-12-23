
/* ---------- releases ---------- */
const relCache = new Map();
const relKey = d => d.target ? JSON.stringify(d.target) : '';
let addMode = {};
function releaseInspectHtml(x) {
  const f = x.facts || {};
  const facts = [
    ['Picture', [f.w && f.h ? `${f.w} × ${f.h}` : f.res, f.vcodec].filter(Boolean).join(' · ') || '—'],
    ['Dynamic range', f.hdr || (f.probed ? 'SDR' : '—')],
    ['Frame rate', f.fps ? `${+f.fps.toFixed(3)} fps` : '—'],
    ['Audio', (f.tracks || []).join(', ') || f.audio || '—'],
    ['Languages', (f.languages || []).join(', ') || '—'],
    ['Source', f.source || '—'],
    ['Seeders', String(x.seeders || 0)],
    ['Read from', f.probed ? 'Verified file header' : 'Release name'],
  ];
  const checks = (x.checks || []).map(c => `<div><b>${c.required ? 'Required' : 'Preferred'} · ${esc(c.label)}</b><span class="state-${c.state}">${esc({ confirmed: 'Confirmed', labelled: 'By label', unmet: 'Not met', unknown: 'Not confirmed' }[c.state] || c.state)}${c.note ? ' · ' + esc(c.note) : ''}</span></div>`).join('');
  const spot = f.spot ? `<p><strong>Spot check</strong> · One frame at ${clock(f.spot.at * 1000)} measured ${f.spot.ratio.toFixed(2)}:1. Other scenes may differ.</p>` : '';
  return `<div class="inspect">${factsHtml(facts.map(([k, v]) => [k, esc(v)]))}${checks ? `<div class="checks">${checks}</div>` : ''}${spot}<p class="mono">${esc(x.title)}</p></div>`;
}
function mediaSvg(key, cls, label, suffix = '') {
  const raw = (iconSet || (icon(''), iconSet))[key];
  if (!raw) return `<span class="mbadge">${esc(label)}</span>`;
  return `<span class="mlogo ${cls}" role="img" aria-label="${esc(label)}" title="${esc(label)}">${raw}${suffix ? `<span class="sub">${esc(suffix)}</span>` : ''}</span>`;
}
function specLogosHtml({ res, hdr, audio, tracks, source, imax, languages, dub }) {
  const out = [];
  const r = String(res || '');
  if (r) out.push(`<span class="mlogo res">${badge(r)}</span>`);
  const h = String(hdr || '');
  if (/vision|\bdv\b/i.test(h)) out.push(mediaSvg('m-dv', 'dv', 'Dolby Vision'));
  else if (/hdr10\+/i.test(h)) out.push(mediaSvg('m-hdr10p', 'hdr10p', 'HDR10+'));
  else if (/hdr10/i.test(h)) out.push(mediaSvg('m-hdr10', 'hdr10', 'HDR10'));
  else if (/hdr/i.test(h)) out.push('<span class="mbadge">HDR</span>');
  if (imax) out.push(mediaSvg('m-imax', 'imax', 'IMAX'));
  const a = String((tracks && tracks[0]) || audio || '');
  if (/atmos/i.test(a)) {
    const kind = /truehd/i.test(a) ? 'TrueHD' : /dd\+|eac3/i.test(a) ? 'DD+' : '';
    out.push(mediaSvg('m-atmos', 'atmos', kind ? `Dolby Atmos (${kind})` : 'Dolby Atmos', kind));
  } else if (/truehd/i.test(a)) {
    out.push(mediaSvg('m-truehd', 'truehd', 'Dolby TrueHD'));
  } else if (/dts[:\s-]*x/i.test(a)) {
    out.push(mediaSvg('m-dts', 'dts', 'DTS:X', ':X'));
  } else if (/dts[-\s]*hd/i.test(a)) {
    out.push(mediaSvg('m-dtshdma', 'dtshdma', 'DTS-HD Master Audio'));
  } else if (/\bdts\b/i.test(a)) {
    out.push(mediaSvg('m-dts', 'dts', 'DTS'));
  } else if (/dd\+|eac3/i.test(a)) {
    out.push(mediaSvg('m-ddp', 'ddp', 'Dolby Digital Plus'));
  } else if (/\bdd\b|ac3/i.test(a)) {
    out.push(mediaSvg('m-ddp', 'ddp', 'Dolby Digital'));
  } else if (/pcm|lpcm/i.test(a)) {
    out.push('<span class="mbadge">PCM</span>');
  } else if (a) {
    out.push(`<span class="mbadge">${esc(cap(a.split('·')[0].trim(), 16))}</span>`);
  }
  const src = String(source || '');
  if (/blu[-.\s]?ray/i.test(src)) out.push(mediaSvg('m-bluray', 'bluray', 'Blu-ray'));
  else if (src) out.push(`<span class="mbadge${/remux/i.test(src) ? ' remux' : ''}">${esc(src)}</span>`);
  const langs = (languages || []).filter(Boolean);
  if (dub || (langs.length && !langs.some(l => /^en/i.test(l)))) {
    out.push(`<span class="mbadge lang">${esc(langs.slice(0, 2).join('/') || 'Dub')}</span>`);
  }
  return out.join('');
}
function releaseActionsHtml(d, x, isRec, mine) {
  if (mine) return '';
  const data = `data-hash="${esc(x.hash)}"`;
  if (x.excluded) return btn('Add anyway', 'release:add', 'minor', '', data);
  if (d.editions.some(e => e.available)) return btn('Switch', 'release:switch', isRec ? 'primary' : 'muted', '', data) + btn('+ Copy', 'release:add', 'minor', '', data);
  return btn('Add', 'release:add', isRec ? 'primary' : 'muted', '', data);
}
function pickCardHtml(d, x, isRec) {
  const f = x.facts || {}, r = relCache.get(relKey(d));
  const open = r?.open === x.hash;
  const mine = owned(d, x.hash);
  const imax = Boolean(x.imax) || (x.checks || []).some(c => c.key === 'framing' && c.state !== 'unmet' && /imax/i.test(c.label)) || /\bimax\b/i.test(x.title);
  const role = x.pick || (isRec ? 'Best overall' : 'Option');
  const warn = x.warn || (!x.cached ? 'Not instant' : f.dub ? 'Dubbed' : '');
  const eye = [
    `<span class="role">${esc(role)}</span>`,
    mine ? '<span class="owned">Your copy</span>' : '',
    warn ? `<span class="warnText">${esc(warn)}</span>` : '',
  ].filter(Boolean).join('<span>·</span>');
  const logos = specLogosHtml({
    res: f.res || x.resolution,
    hdr: f.hdr,
    audio: f.audio,
    tracks: f.tracks,
    source: f.source,
    imax,
    languages: f.languages,
    dub: f.dub,
  });
  const mbps = Number(f.mbps || 0);
  const size = x.size_text || (x.size_bytes ? bytes(x.size_bytes) : '—');
  const statsHtml = `<div class="pickStats">${mbps ? `<span class="rate${mbps >= 40 ? ' hi' : ''}" title="${f.probed ? 'Verified bitrate' : 'Estimated bitrate'}">${f.probed ? '<i class="dot"></i>' : ''}${mbps} <small>Mb/s</small></span><span class="sep">·</span>` : ''}<span class="sz">${esc(size)}</span></div>`;
  const acts = releaseActionsHtml(d, x, isRec, mine);
  return `<div class="pickCard${isRec ? ' rec' : ''}"><div class="pickTop"><div class="pickHead">
    <div class="pickEyebrow">${eye}</div>
    <div class="pickLogos">${logos || `<strong>${esc(x.label || x.resolution || 'Release')}</strong>`}</div>
    <div class="pickFoot">${x.summary ? `<p class="pickSummary">${esc(x.summary)}</p>` : ''}${btn(open ? 'Hide' : 'Details', 'release:inspect', 'minor', '', `data-hash="${esc(x.hash)}"`)}</div>
  </div><div class="pickRight">${statsHtml}${acts ? `<div class="buttons">${acts}</div>` : ''}</div></div>${open ? releaseInspectHtml(x) : ''}</div>`;
}
function releasesHtml(d) {
  const where = d.kind === 'show' ? `S${pad(d.season)}E${pad(d.episode)} · ` : '';
  if (!d.tmdb) return `<section><div class="heading"><h2>${where}Releases</h2></div><p class="faint" style="margin-top:12px">Match this title on TMDB to look up releases.${d.t ? ' ' + btn('Fix match', 'title:match', 'minor') : ''}</p></section>`;
  const r = relCache.get(relKey(d));
  const mode = addMode[d.key] || r?.prefs?.storage || 'stream';
  const findBtn = !r ? btn('Find releases', 'releases:find', 'primary') : !r.busy ? btn(icon('refresh'), 'releases:find', 'tool', 'Look again') : '';
  const verifying = r?.verifying ? '<span class="verifying">Verifying top files…</span>' : '';
  const head = `<section><div class="heading"><h2>${where}${d.editions.some(e => e.available) ? 'Releases' : 'Available releases'}</h2>${verifying}
    <div class="releaseActions">${btn(icon('adjust') + 'Preferences', 'prefs:title', 'muted')}<select aria-label="Storage for new releases" data-change="mode"><option value="stream"${mode === 'stream' ? ' selected' : ''}>Stream from TorBox</option><option value="server"${mode === 'server' ? ' selected' : ''}>Save to server</option></select>${findBtn}</div></div>`;
  if (!r) return head + '</section>';
  const askVal = r.ask || '';
  const askBar = `<form class="askBar" data-submit="releases:ask"><input class="field" id="relAsk" type="search" value="${esc(askVal)}" placeholder="Ask DeepSeek… e.g. under 25 GB, English Atmos, or IMAX only" autocomplete="off">
    <button type="submit" class="muted"${r.busy ? ' disabled' : ''}>Ask</button>${askVal ? btn('Clear', 'releases:clearAsk', 'minor') : ''}</form>`;
  if (r.busy) return head + askBar + '<p class="faint" style="margin:12px 0">DeepSeek is analyzing available releases…</p><div class="skel"></div><div class="skel"></div></section>';
  if (r.error) return head + askBar + `<div class="reason noMatch"><div class="recHead">${icon('info')}<strong>${esc(r.error)}</strong></div></div></section>`;
  const list = r.releases || [];
  const rec = r.recommended != null ? list[r.recommended] : null;
  const box = rec
    ? `<div class="reason"><div class="recHead">${icon('info')}<strong>${esc(rec.label || rec.resolution || 'Release')}</strong><span>Recommended</span></div><p>${esc(cap(r.reason))}</p></div>`
    : r.keep_current
      ? `<div class="reason"><div class="recHead">${icon('info')}<strong>Keep your current copy</strong><span>Best match</span></div><p>${esc(cap(r.reason))}</p></div>`
      : `<div class="reason noMatch"><div class="recHead">${icon('info')}<strong>No release meets all requirements</strong></div><p>${esc(cap(r.reason))} ${btn('Edit preferences', 'prefs:title', 'minor')}</p></div>`;
  const main = list.filter(x => !x.excluded), outside = list.filter(x => x.excluded);
  const picks = main.filter(x => x.pick || x === rec);
  const useCards = Boolean(r.ai_analyzed && picks.length);
  const rest = useCards ? main.filter(x => !picks.includes(x)) : main;
  const picksHtml = useCards ? `<div class="picks">${picks.map(x => pickCardHtml(d, x, x === rec)).join('')}</div>` : '';
  const tableHtml = rows => `<div class="comparison"><div class="compare labels2"><span>Release</span><span>Picture</span><span>Audio</span><span>Bitrate</span><span>Size</span></div>${rows.map(x => releaseRow(d, x, x === rec)).join('')}</div>`;
  const allHtml = useCards
    ? (rest.length ? (r.showAll ? `<div class="outside"><p class="faint">All other releases (${rest.length}).</p>${tableHtml(rest)}</div>`
      : `<p class="faint outside">${btn(`Show all ${main.length} releases`, 'releases:all', 'minor')}</p>`) : '')
    : (main.length ? tableHtml(main) : '');
  const more = outside.length ? (r.showOutside
    ? `<div class="outside"><p class="faint">Outside your requirements. You can still add one by hand.</p>${outside.map(x => releaseRow(d, x, false)).join('')}</div>`
    : `<p class="faint outside">${btn(`Show ${outside.length} outside requirements`, 'releases:outside', 'minor')}</p>`) : '';
  const note = r.probed ? `<p class="faint" style="margin-top:10px">Verified ${r.probed} file header${r.probed === 1 ? '' : 's'}.</p>` : '';
  return head + askBar + box + picksHtml + allHtml + more + note + '</section>';
}
const owned = (d, hash) => d.editions.some(e => (e.files || []).some(f => String(f.identity_key || '').toLowerCase().startsWith('torbox:' + hash) || locs(f).some(l => String(l.infohash || '').toLowerCase() === hash)));
function releaseRow(d, x, isRec) {
  const f = x.facts || {}, r = relCache.get(relKey(d));
  const open = r?.open === x.hash;
  const mine = owned(d, x.hash);
  const imax = Boolean(x.imax) || (x.checks || []).some(c => c.key === 'framing' && c.state !== 'unmet' && /imax/i.test(c.label)) || /\bimax\b/i.test(x.title);
  const badges = [
    isRec ? '<span class="tag pref">Recommended</span>' : '',
    mine ? '<span class="tag ok">Your copy</span>' : '',
    x.cached ? '<span class="tag ok">Instant</span>' : '<span class="tag">Needs download</span>',
    f.probed ? '<span class="tag">Verified</span>' : '',
    imax ? '<span class="tag pref">IMAX</span>' : '',
    x.warn ? `<span class="tag warn">${esc(x.warn)}</span>` : (f.dub ? '<span class="tag warn">Dubbed</span>' : ''),
  ].filter(Boolean).join('');
  const frame = f.spot ? `${f.spot.ratio.toFixed(2)}:1 in one frame` : f.w && f.h ? `${(f.w / f.h).toFixed(2)}:1 frame` : '';
  const audio = (f.tracks || [])[0] || [f.audio, (f.languages || []).join(', ')].filter(Boolean).join(' · ') || '<span class="faint">Not read</span>';
  const rate = f.mbps ? `${f.mbps} Mb/s${f.mbps_from === 'size' ? ' est.' : ''}` : '—';
  const actions = releaseActionsHtml(d, x, isRec, mine);
  return `<div class="edition${isRec ? ' rec' : ''}"><button type="button" class="compare" data-act="release:inspect" data-hash="${esc(x.hash)}" aria-expanded="${open}">
      <span class="version">${ARROW}<span><strong>${esc(x.label || x.resolution || 'Release')}</strong><div class="tags">${badges}</div></span></span>
      <span>${esc(f.res || x.resolution || '—')} ${esc(shortHdr(f.hdr))}<small>${esc(frame)}</small></span>
      <span>${audio}</span><span>${esc(rate)}</span><span>${esc(x.size_text || (x.size_bytes ? bytes(x.size_bytes) : '—'))}</span>
    </button><div class="buttons">${actions}</div>${open ? releaseInspectHtml(x) : ''}</div>`;
}
async function findReleases(d, opts = {}) {
  const k = relKey(d);
  // Keep independent lookups alive when moving between episodes.
  const me = Symbol();
  const note = opts.note !== undefined ? opts.note.trim() : (relCache.get(k)?.ask || '');
  const prev = relCache.get(k);
  relCache.set(k, { ...(prev && !prev.error ? prev : {}), busy: true, verifying: false, ask: note, request: me });
  paintTitlePage(d);
  const curEd = d.editions.find(x => x.available && x.is_default) || d.editions.find(x => x.available);
  const curFile = bestFile(curEd);
  const curHash = curFile ? (locs(curFile).find(l => l.infohash)?.infohash || (String(curFile.identity_key || '').startsWith('torbox:') ? String(curFile.identity_key).split(':')[1] : '')) : '';
  const current = curFile ? {
    hash: curHash || '',
    label: curEd?.label || '',
    filename: curFile.filename || '',
    res: curFile.info?.res || '',
    hdr: curFile.info?.hdr || '',
    tracks: curFile.info?.tracks || [],
    audio: curFile.info?.audio || '',
    mbps: curFile.info?.mbps || 0,
    size_bytes: curFile.size || 0,
  } : null;
  const base = { ...d.target, key: d.key, ...(current ? { current } : {}), ...(note ? { note } : {}) };
  try {
    const r = await api('/api/releases/find', 'POST', { ...base, probe: false });
    if (relCache.get(k)?.request !== me) return;
    r.request = me;
    r.reason = cap(r.reason);
    r.ask = note;
    r.verifying = Boolean(r.needs_probe && !opts.skipProbe);
    relCache.set(k, r);
    if (page.name === 'title' && page.data && relKey(page.data) === k) paintTitlePage(page.data);
    if (r.verifying) {
      api('/api/releases/find', 'POST', { ...base, probe: true }).then(v => {
        if (relCache.get(k)?.request !== me) return;
        const cur = relCache.get(k) || {};
        v.reason = cap(v.reason);
        v.ask = note;
        v.verifying = false;
        v.open = cur.open;
        v.showAll = cur.showAll;
        v.showOutside = cur.showOutside;
        relCache.set(k, v);
        if (page.name === 'title' && page.data && relKey(page.data) === k) paintTitlePage(page.data);
      }).catch(() => {
        if (relCache.get(k)?.request !== me) return;
        const cur = relCache.get(k);
        if (cur) { cur.verifying = false; if (page.name === 'title' && page.data && relKey(page.data) === k) paintTitlePage(page.data); }
      });
    }
  } catch (err) {
    if (relCache.get(k)?.request !== me || err.message === 'signin') return;
    relCache.set(k, { error: err.message, ask: note });
    if (page.name === 'title' && page.data && relKey(page.data) === k) paintTitlePage(page.data);
  }
}
async function addRelease(d, hash, makePreferred) {
  const r = relCache.get(relKey(d)), x = r?.releases?.find(y => y.hash === hash);
  if (!x) return;
  const m = metaOf(d);
  const mode = addMode[d.key] || r?.prefs?.storage || 'stream';
  const body = { hash: x.hash, filename: x.filename, mode, kind: d.kind, title: d.t?.title || m.title || '', year: d.t?.year || m.year || 0, tmdb: d.tmdb };
  if (d.kind === 'show') { body.season = d.season; body.episode = d.episode; }
  try {
    // Grab can fall back to the largest video. Never queue that fallback as a specific episode.
    const episodeDownload = d.kind === 'show' && mode === 'server';
    const g = await api('/api/torbox/grab', 'POST', episodeDownload ? {...body, mode:'stream'} : body);
    if (!g.ready) { toast('TorBox is fetching this release. It appears in Titles when it is ready.'); return; }
    if (episodeDownload) {
      const {torrents} = await api('/api/torbox');
      const torrent = torrents.find(t => t.id === g.torrent_id);
      if (!torrent?.ready) throw Error('The episode is not ready in TorBox yet.');
      const [[, file]] = seasonFiles(torrent, d, d.episode);
      const {job} = await api('/api/torbox/download', 'POST', {...body, torrent_id:torrent.id, file_id:file.id});
      track(job);
      if (file.id !== g.file_id) makePreferred = false;
    } else if (g.job) track(g.job);
    if (makePreferred && g.title_id && g.edition_id) await api('/api/v2/editions/default', 'POST', { title_id: g.title_id, edition_id: g.edition_id });
    toast(makePreferred ? 'Preferred release changed. The previous copy stays.' : mode === 'server' ? 'Added. Saving to the server.' : 'Added to Titles.');
    titleCache.clear();
    await loadLibrary();
    loadJobs().catch(() => {});
  } catch (err) { fail(err); }
}
