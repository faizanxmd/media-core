
/* ---------- release preferences ---------- */
const CRIT = {
  framing: ['Framing', { any: 'Any', original: 'Original', imax: 'Expanded IMAX', open_matte: 'Open matte', ratio: 'Custom ratio' }],
  picture: ['Picture', { any: 'Any', '4k': '4K', '1080p': '1080p', disc: 'Disc quality (remux)' }],
  hdr: ['Dynamic range', { any: 'Any', hdr: 'Any HDR', dv: 'Dolby Vision', hdr10: 'HDR10', sdr: 'SDR' }],
  language: ['Audio language', { any: 'Any', english: 'English', original: 'Original language', other: 'Another language' }],
  audio: ['Audio format', { any: 'Any', lossless: 'Lossless', atmos: 'Atmos' }],
  size: ['Maximum size', { any: 'Unlimited', max: 'Limit in GB' }],
};
const PARAM = { ratio: 'Ratio, e.g. 1.90', other: 'Language, e.g. Spanish', max: 'GB' };
let prefsState = null;
async function openPrefs(key, label) {
  let p;
  try { p = await api('/api/releases/prefs' + (key ? '?key=' + encodeURIComponent(key) : '')); }
  catch (err) { return fail(err); }
  prefsState = { key, p };
  const own = key ? p.title || {} : p.defaults || {};
  const fields = Object.entries(CRIT).map(([k, [name, values]]) => {
    const rule = own[k];
    const def = p.defaults?.[k];
    const inherit = key ? `Default · ${values[def?.value] || values.any}${def?.required ? ' (required)' : ''}` : '';
    const v = rule?.value || (key ? '' : 'any');
    const opts = (key ? [['', inherit]] : []).concat(Object.entries(values)).map(([val, l]) => `<option value="${val}"${val === v ? ' selected' : ''}>${esc(l)}</option>`).join('');
    return `<div class="rule"><label for="pref-${k}">${name}</label>
      <select id="pref-${k}" data-crit="${k}" data-change="prefs:sync">${opts}</select>
      <select id="mode-${k}" aria-label="${name}: preferred or required"><option value="pref">Preferred</option><option value="req"${rule?.required ? ' selected' : ''}>Required</option></select>
      <input class="field" id="param-${k}" aria-label="${name} value" value="${esc(rule?.param || '')}" maxlength="35"></div>`;
  }).join('');
  show(key ? 'Release preferences' : 'Default release preferences', `<form id="rules" autocomplete="off">
    <label class="ask">${esc(label)}<input class="field" id="prefNote" maxlength="240" value="${esc(own.note || '')}" placeholder="Prefer IMAX and require English audio"></label>
    <div class="hint">${btn('Apply to fields', 'prefs:read', 'muted')}<span id="prefStatus" role="status">${p.ai && p.ai_ready ? 'DeepSeek reads only these words.' : 'Read on this server.'} Check the fields before saving.</span></div>
    ${fields}
    <div class="end">${key ? btn('Use global defaults', 'prefs:reset', 'minor') : ''}<button class="primary" type="submit">${key ? 'Save and find matches' : 'Save defaults'}</button></div></form>`, true);
  syncRules();
  $('rules').onsubmit = e => { e.preventDefault(); saveRules(); };
}
function syncRules() {
  for (const k of Object.keys(CRIT)) {
    const v = $('pref-' + k)?.value, param = $('param-' + k), mode = $('mode-' + k);
    if (!param || !mode) continue;
    const need = Object.hasOwn(PARAM, v);
    param.hidden = !need; param.required = need; param.disabled = !need;
    param.placeholder = PARAM[v] || '';
    param.type = v === 'other' ? 'text' : 'number';
    if (param.type === 'number') { param.step = 'any'; param.min = k === 'size' ? 0.1 : 1; param.max = k === 'size' ? 2000 : 3; }
    mode.disabled = !v || v === 'any';
    mode.style.visibility = mode.disabled ? 'hidden' : 'visible';
  }
}
async function readNote() {
  const text = $('prefNote').value.trim();
  if (!text) return;
  $('prefStatus').textContent = 'Reading…';
  try {
    const r = await api('/api/releases/interpret', 'POST', { text });
    let n = 0;
    for (const [k, rule] of Object.entries(r.prefs || {})) {
      if (!CRIT[k] || typeof rule !== 'object') continue;
      $('pref-' + k).value = rule.value;
      $('mode-' + k).value = rule.required ? 'req' : 'pref';
      $('param-' + k).value = rule.param || '';
      n++;
    }
    syncRules();
    const bits = [n ? `Set ${n} field${n === 1 ? '' : 's'}` : 'Nothing to set', r.source === 'ai' ? 'read by DeepSeek' : 'read on this server'];
    $('prefStatus').textContent = [bits.join(', ') + '.', r.notice, r.unsupported?.length ? `Not understood: ${r.unsupported.join('; ')}.` : '', 'Check the fields before saving.'].filter(Boolean).join(' ');
  } catch (err) { $('prefStatus').textContent = err.message === 'signin' ? '' : err.message; }
}
function rulesFromForm() {
  const out = {};
  for (const k of Object.keys(CRIT)) {
    const v = $('pref-' + k).value;
    if (!v || (!prefsState.key && v === 'any')) continue;
    out[k] = { value: v, required: v !== 'any' && $('mode-' + k).value === 'req', param: Object.hasOwn(PARAM, v) ? $('param-' + k).value.trim() : '' };
  }
  const note = $('prefNote').value.trim();
  if (note) out.note = note;
  return out;
}
async function saveRules() {
  const { key, p } = prefsState;
  const rules = rulesFromForm();
  try {
    if (key) await api('/api/releases/prefs', 'POST', { key, title: { ...rules, storage: p.title?.storage || '' } });
    else await api('/api/releases/prefs', 'POST', { defaults: { ...rules, storage: p.defaults?.storage || '' } });
    closeModal();
    toast(key ? 'Preferences saved for this title' : 'Default preferences saved');
    refindAfterPrefs();
  } catch (err) { fail(err); }
}
async function resetRules() {
  try { await api('/api/releases/prefs', 'POST', { key: prefsState.key, title: null }); closeModal(); toast('This title uses the defaults again'); refindAfterPrefs(); }
  catch (err) { fail(err); }
}
// New preferences change the ranking: look again where results are showing.
function refindAfterPrefs() {
  if (page.name === 'title' && page.data?.tmdb && (page.data.kind !== 'show' || page.data.episode)) findReleases(page.data);
  else relCache.clear();
}

/* ---------- settings ---------- */
let prefsInfo = null, settingsReturn = 'titles';
const settingsGroups = [
  ['Library', [
    ['activity', 'Activity', 'Now playing and downloads'],
    ['releases', 'Release preferences', 'Quality, language and where to save releases'],
    ['storage', 'Storage and library', 'Server copies, cache and library scans'],
  ]],
  ['Manager', [
    ['appearance', 'Appearance', 'Accent colour'],
    ['devices', 'Devices', 'Pairing requests and access'],
    ['connections', 'Connections', 'Services and search settings'],
  ]],
  ['System', [
    ['playback', 'Playback health', 'Session timelines, stalls and diagnostics'],
    ['system', 'Engine', 'Version, resources, recent problems and thumbnails'],
  ]],
];
async function paintSettings() {
  document.title = 'Settings · Media Core';
  const palette = paletteData();
  const choice = currentAccent();
  const sw = Object.entries(palette).map(([k, v]) => `<button type="button" data-act="accent" data-accent="${esc(k)}" aria-pressed="${k === choice}" aria-label="${esc(k)}" title="${esc(k)}"><i style="background:#${esc(v.accent)}"></i></button>`).join('');
  const d = sys?.machine?.disk || {}, mem = sys?.machine?.memory || {};
  const memUsed = (mem.total || 0) - (mem.available || 0);
  const store = prefsInfo?.defaults?.storage || 'stream';
  const conn = (name, ok, what, extra = '') => line(`<strong>${name}</strong><small>${what}</small>`, `<span class="${ok ? 'good' : 'faint'}">${ok ? 'Connected' : 'Not set up'}</span>${extra}`);
  const up = sys?.uptime || 0, u = sys?.update || {};
  const section = page.section;
  const entry = settingsGroups.flatMap(([, items]) => items).find(([id]) => id === section);
  if (!entry) {
    const groups = settingsGroups.map(([heading, items]) => `<section><h2>${heading}</h2><div class="settingsGroup">${items.map(([id, title, desc]) =>
      `<a class="settingsLink" href="#settings/${id}"><span><strong>${title}</strong><small>${desc}</small></span>${ARROW}</a>`).join('')}</div></section>`).join('');
    setHtml($('main'), `<div class="prefs settingsHome"><div class="top"><h1>Settings</h1></div><nav class="settingsOverview" aria-label="Settings">${groups}</nav></div>`);
    return;
  }
  const serverCount = titles.filter(onServer).length;
  const content = {
    activity: `
      <div id="playing"></div><div id="jobs"></div>`,
    releases: `
      ${line('Release preferences<small>Used for every title without its own</small>', btn(icon('adjust') + 'Edit defaults', 'prefs:defaults', 'muted'))}
      ${line('When adding a release', `<select aria-label="When adding a release" data-change="storage"><option value="stream"${store === 'stream' ? ' selected' : ''}>Stream from TorBox</option><option value="server"${store === 'server' ? ' selected' : ''}>Save to server</option></select>`)}`,
    appearance: `
      ${line('Accent', `<div class="swatches">${sw}</div>`)}`,
    devices: `
      <div id="devs"></div>`,
    connections: `
      ${conn('TorBox', sys?.torbox_ok, 'Releases, streaming and cloud copies')}
      ${conn('DeepSeek', sys?.deepseek_ok, 'Recognizes titles and reads release preferences')}
      ${conn('TMDB', sys?.tmdb_ok, 'Matches titles and fetches artwork')}
      <p class="faint" style="margin-top:8px">Keys are set on the server, never in the browser.</p>
      ${line(`Use DeepSeek for search and preferences<small>Title searches, written preferences and the names of TorBox files are sent to DeepSeek.</small>`, `<label class="switch"><input type="checkbox" data-change="ai"${sys?.deepseek_ok && prefsInfo?.ai !== false ? ' checked' : ''}${sys?.deepseek_ok ? '' : ' disabled'}> ${sys?.deepseek_ok ? 'Use' : 'Not set up'}</label>`)}`,
    storage: `
      <div class="gauges"><div class="gauge"><small>Disk</small><b>${bytes(d.free)}</b> <span class="faint">free of ${bytes(d.total)}</span></div></div>
      ${line(`Server copies<small>${serverCount} ${serverCount === 1 ? 'title' : 'titles'}</small>`, btn('View titles', 'view:server', 'muted'))}
      <div id="cacheLine"></div>
      ${line('Library<small>Look for new or removed files, and refresh details from TMDB</small>', `<span class="buttons">${btn('Rescan', 'lib:rescan', 'muted')}${btn('Refresh TMDB', 'lib:tmdb', 'muted')}</span>`)}`,
    playback: `
      <div class="line"><span>Playback health</span><span class="buttons"><label class="switch"><input type="checkbox" id="keepHealth"> Keep</label>${btn('Delete', 'health:delete', 'minor')}</span></div><div id="health"></div>
      <div class="line"><span>Playback attempts<small>Playback health keeps app and server details with item IDs locally for up to 7 days</small></span></div><div id="attempts"></div>`,
    system: `
      <div class="gauges"><div class="gauge"><small>Memory</small><b>${bytes(memUsed)}</b> <span class="faint">of ${bytes(mem.total)}</span></div><div class="gauge"><small>CPU</small><b>${Math.round(sys?.machine?.cpu || 0)}%</b></div></div>
      ${line(`Media Core engine v${esc(sys?.version || '')}<small>Up ${up >= 86400 ? Math.floor(up / 86400) + 'd ' + Math.floor(up % 86400 / 3600) + 'h' : dur(up)}</small>`, u.available ? `<a href="https://github.com/faizanxmd/media-core/releases/latest" target="_blank" rel="noopener">${esc(u.latest)} available</a>` : '<span class="faint">Up to date</span>')}
      <div class="line"><span>Recent problems</span>${btn('Clear', 'problems:clear', 'minor', '', 'id="btnProblemsClear"')}</div><div id="problems"></div>
      <div class="line"><span>Scrub thumbnails<small>Background strip jobs and resumable checkpoints (yields immediately to playback)</small></span></div><div id="thumbJobs"></div>`,
  };
  document.title = entry[1] + ' · Settings · Media Core';
  setHtml($('main'), `<div class="prefs"><a class="crumb" href="#settings">${icon('back')} Settings</a><h1>${entry[1]}</h1><div class="sectionBody">${content[section]}</div></div>`);
  if (section === 'playback') $('keepHealth').onchange = async () => { try { await api('/api/v2/journal/settings', 'POST', { diagnostics: $('keepHealth').checked }); } catch (err) { fail(err); } };
  paintJobs();
  paintDevices();
  loadSettingsData().catch(fail);
}
async function loadSettingsData() {
  const current = page, section = current.section;
  const [pl, ev, dg, cache, pr] = await Promise.all([
    section === 'activity' && api('/api/playing'),
    section === 'system' && api('/api/v2/journal/problems'),
    ['system', 'playback'].includes(section) && api('/api/v2/journal/plays').catch(() => null),
    section === 'storage' && api('/api/v2/cache').catch(() => null),
    ['connections', 'releases'].includes(section) && api('/api/releases/prefs'),
  ]);
  if (page !== current) return;
  // The defaults drawn above came from the last read: draw again once if they changed.
  if (pr && (pr.defaults?.storage !== prefsInfo?.defaults?.storage || pr.ai !== prefsInfo?.ai)) { prefsInfo = pr; paintSettings(); return; }
  const plays = pl?.playing || [];
  setHtml($('playing'), plays.map(p => line(`<strong>${esc(p.show ? `${p.show} · S${pad(p.season)}E${pad(p.episode)}` : p.title)}</strong><small>${esc(p.device || '')}</small>`, `<span class="x">${p.pos != null ? clock(p.pos) + (p.dur ? ' / ' + clock(p.dur) : '') : ''}</span>`)).join(''));
  const evs = (ev?.problems || []).slice().sort((a, b) => b.at - a.at);
  $('btnProblemsClear')?.classList.toggle('hide', !evs.length);
  setHtml($('problems'), evs.length ? evs.slice(0, 20).map(e => line(`<span class="${/err|fail/i.test(e.kind) ? 'err' : ''}">${esc(e.message)}</span>`, `<span class="x">${when(e.at)}</span>`)).join('') : '<p class="faint">None</p>');
  if (section === 'playback') paintAttempts(dg);
  if (section === 'system') paintThumbJobs(dg?.thumbs);
  if (cache) setHtml($('cacheLine'), line(`Cloud cache<small>Parts of TorBox files kept here for smooth playback</small>`, `<span class="x">${cache.enabled ? `${bytes(cache.disk_usage)} of ${bytes(cache.max_bytes)}` : 'Off'}</span>`));
  if (section === 'playback') await paintHealth();
}
function paintDevices() {
  const el = $('devs');
  if (!el) return;
  setHtml(el, (waiting.map(w => line(`<strong>${esc(w.name)} wants to pair</strong><small>${esc([KIND[w.kind] || w.kind, w.address].filter(Boolean).join(' · '))} · code ${esc(w.code)}</small>`,
    `<span class="buttons">${btn('Deny', 'pair:deny', 'minor', '', `data-code="${esc(w.code)}" data-name="${esc(w.name)}"`)}${btn('Allow as admin', 'pair:admin', 'muted', '', `data-code="${esc(w.code)}" data-name="${esc(w.name)}"`)}${btn('Allow', 'pair:player', 'primary', '', `data-code="${esc(w.code)}" data-name="${esc(w.name)}"`)}</span>`)).join(''))
    + (devices.length ? devices.map(d => line(`<strong>${esc(d.name)}</strong><small>${esc([KIND[d.kind] || d.kind, d.role === 'admin' ? 'Admin' : '', d.seen ? 'Seen ' + ago(d.seen).toLowerCase() : ''].filter(Boolean).join(' · '))}</small>`,
      btn('Remove', 'device:revoke', 'minor', '', `data-device="${esc(d.id)}" data-name="${esc(d.name)}"`))).join('') : '<p class="faint">No paired devices.</p>'));
}
