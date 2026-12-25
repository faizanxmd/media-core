
/* ---------- state ---------- */
let titles = [], jobs = [], sys = null, tools = null, waiting = [], devices = [];
let view = { filter: 'all', sort: 'added' };
try { Object.assign(view, JSON.parse(localStorage.getItem('mc_view') || '{}')); } catch {}
let page = { name: 'titles' };
let libraryLoaded = false;

const FILTERS = [['all', 'All titles'], ['movie', 'Films'], ['show', 'Series'], ['downloading', 'Downloading'], ['attention', 'Needs attention']];
if (!FILTERS.some(([id]) => id === view.filter)) view.filter = 'all';
const SORTS = [['added', 'Recently added'], ['name', 'Name A–Z'], ['size', 'Largest first'], ['year', 'Release year']];

/* ---------- routing ---------- */
// #titles, #search, #title/<id> or #tmdb/<kind>/<id> with optional /season[/episode], #settings[/section]
function readHash() {
  const h = decodeURIComponent((typeof location === 'undefined' ? '' : location.hash).slice(1));
  if (h.startsWith('/pair/') || h === 'devices') return { name: 'settings', section: 'devices' };
  if (h === 'downloads' || h === 'system') return { name: 'settings', section: h === 'downloads' ? 'activity' : 'system' };
  if (h.startsWith('settings/')) return { name: 'settings', section: h.slice(9) };
  let m = h.match(/^title\/([^/]+)(?:\/(\d+)(?:\/(\d+))?)?$/);
  if (m) return { name: 'title', id: m[1], season: +m[2] || 0, episode: +m[3] || 0 };
  m = h.match(/^tmdb\/(movie|show)\/(\d+)(?:\/(\d+)(?:\/(\d+))?)?$/);
  if (m) return { name: 'title', tmdbKind: m[1], tmdb: +m[2], season: +m[3] || 0, episode: +m[4] || 0 };
  m = h.match(/^library\/(.+)$/);
  if (m) return { name: 'title', v1: m[1] };
  if (h === 'search') return { name: 'search' };
  if (h === 'settings') return { name: 'settings' };
  return { name: 'titles' };
}
function go(hash) { if (location.hash !== '#' + hash) location.hash = hash; else route(); }
let scrolls = {};
function route() {
  scrolls[page.key || 'titles'] = scrollY;
  page = readHash();
  if (page.name === 'title' && page.v1) {
    const t = titles.find(t => (t.v1_ids || []).includes(page.v1));
    if (t) { history.replaceState(null, '', '#title/' + encodeURIComponent(t.id)); page = { name: 'title', id: t.id }; }
  }
  page.key = page.name === 'title' ? 'title' : page.name;
  closeModal();
  render();
  scrollTo(0, page.name === 'titles' ? scrolls.titles || 0 : 0);
  if (page.name === 'title') requestAnimationFrame(() => document.querySelector('.movie h1')?.focus({ preventScroll: true }));
}

function render() {
  $('settingsBtn').innerHTML = page.name === 'settings' ? icon('back') + (page.section ? 'Settings' : 'Back') : GEAR + 'Settings';
  if (page.name === 'settings') return paintSettings();
  if (page.name === 'search') return paintSearch();
  if (page.name === 'title') return paintTitle();
  return paintTitles();
}

/* ---------- loading ---------- */
async function loadLibrary() {
  titles = still((await api('/api/v2/library')).titles);
  libraryLoaded = true;
  if (page.name === 'titles') paintTitles();
  else if (page.name === 'settings' && page.section === 'storage') paintSettings();
  else if (page.name === 'title') titleCache.clear(), paintTitle(true);
}
// What a title is in the server's own folder, if it is there: its TMDB match, missing episodes.
const hereOf = t => titles.find(x => x.id === t?.id)?.on_server || null;
const needsMatch = t => ['none', 'pending'].includes(hereOf(t)?.match);
const missingOf = t => hereOf(t)?.missing || 0;

async function loadStrip() {
  sys = await api('/api/system');
  paintAttention();
}
async function loadTools() {
  tools = await api('/api/tools').catch(() => null);
  paintAttention();
}
async function pollDevices() {
  const r = await api('/api/devices');
  waiting = r.waiting || []; devices = r.devices || [];
  paintAttention();
}

/* ---------- attention: pairing requests and warnings ---------- */
const KIND = { tv: 'TV', phone: 'Phone', macos: 'Mac', web: 'Browser', cli: 'Command line' };
function warnings() {
  const out = [];
  for (const t of tools?.tools || []) if (!t.installed) out.push(['err', `${t.id} is missing`, t.feature]);
  if (sys?.tmdb_ok === false) out.push(['warn', 'TMDB is off', 'No key, so titles get no artwork or details']);
  const d = sys?.machine?.disk;
  if (d?.total && d.free < 15 * 1024 ** 3) out.push([d.free < 5 * 1024 ** 3 ? 'err' : 'warn', `${bytes(d.free)} free on the server`, 'Disk']);
  if (sys && sys.library_storage_ok === false) out.push(['err', 'The library database is unavailable', 'Changes wait']);
  return out;
}
function paintAttention() {
  const asks = waiting.map(w => `<div class="alert"><span class="dot"></span><span><b>${esc(w.name)}</b> wants to pair <small>· ${esc([KIND[w.kind] || w.kind, w.address].filter(Boolean).join(' · '))} · code ${esc(w.code)}</small></span>
    <span class="go">${btn('Deny', 'pair:deny', 'minor', '', `data-code="${esc(w.code)}" data-name="${esc(w.name)}"`)}${btn('Allow as admin', 'pair:admin', 'muted', '', `data-code="${esc(w.code)}" data-name="${esc(w.name)}"`)}${btn('Allow', 'pair:player', 'primary', '', `data-code="${esc(w.code)}" data-name="${esc(w.name)}"`)}</span></div>`);
  const warns = warnings().map(([c, t, x]) => `<div class="alert ${c}" role="alert"><span class="dot"></span><span>${esc(t)}${x ? ` <small>· ${esc(x)}</small>` : ''}</span></div>`);
  setHtml($('attention'), [...asks, ...warns].join(''));
}
async function answer(code, act, name) {
  try {
    if (act === 'deny') await api('/api/pair/deny', 'POST', { code });
    else await api('/api/pair/approve', 'POST', { code, role: act });
    toast(act === 'deny' ? `${name} denied` : `${name} paired`);
    await pollDevices();
    if (page.name === 'settings') paintSettings();
  } catch (err) { fail(err); }
}
