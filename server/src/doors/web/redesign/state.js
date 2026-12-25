// What is on screen and what the owner chose, the rules a release can meet, and drawing a page.
let page = ['films'];
const titleById = i => TITLES.find(f => f.id == i),
  byId = i => document.getElementById(i),
  esc = s => String(s).replace(/[&<"]/g, c => ({ '&': '&amp;', '<': '&lt;', '"': '&quot;' })[c]),
  gb = g => Math.round(g) + ' GB';
let undo, ut;
const KINDS = { disc: 'Untouched disc', comp: 'Compressed disc', web: 'From streaming', enc: 'Encore cut', hd: '1080p or less' };
const los = r => /TrueHD|DTS-HD|DTS:X/.test(r.a) || (r.a == 'Atmos' && r.k == 'disc'),
  RULES = {
    uhd: ['4K', r => r.k != 'hd'],
    dv: ['Dolby Vision', r => r.h == 'Dolby Vision'],
    at: ['Atmos', r => r.a == 'Atmos'],
    en: ['English', r => r.e],
    im: ['IMAX', r => r.i],
    hd1: ['1080p', r => r.k == 'hd'],
    disc: ['Untouched disc', r => r.k == 'disc'],
    hdr: ['HDR', r => r.h],
    h10: ['HDR10', r => r.h == 'HDR'],
    sdr: ['No HDR', r => !r.h],
    los: ['Lossless', los],
    ol: [
      'Original language',
      r => {
        const g = titleById(page[1])?.lg;
        return r.l.includes(g) || (!r.l.length && g == 'English');
      },
    ],
    og: ['Original shape', r => !r.i && !r.o],
    om: ['Open matte', r => r.o],
  };
const MAP = {
  Picture: { '4K': 'uhd', '1080p': 'hd1', 'Untouched disc': 'disc' },
  HDR: { 'Any HDR': 'hdr', 'Dolby Vision': 'dv', HDR10: 'h10', 'No HDR': 'sdr' },
  Sound: { Lossless: 'los', Atmos: 'at' },
  Language: { English: 'en', 'Original language': 'ol' },
  Shape: { Original: 'og', IMAX: 'im', 'Open matte': 'om' },
};
let crit = { Picture: '4K', HDR: 'Any', Sound: 'Any', Language: 'English', Shape: 'Any', 'Largest size': 'Any' },
  must = { Picture: 1, Language: 1 },
  base,
  pref,
  rules = {};
function setBase() {
  base = { max: 0 };
  pref = [];
  for (const g in MAP) {
    const k = MAP[g][crit[g]];
    if (k) must[g] ? (base[k] = 1) : pref.push(RULES[k][1]);
  }
  const z = parseInt(crit['Largest size']);
  if (z) must['Largest size'] ? (base.max = z) : pref.push(r => r.g < z);
}
setBase();
let rule = { ...base },
  name = '',
  sel = {},
  open = '',
  det = false,
  wrong = false,
  dest = 'tb',
  season = 1,
  ep = 0,
  eps = { 1: [1, 2, 3, 4, 5, 6, 7, 8, 9] },
  notes = { pair: 1 },
  devs = [
    ['Living-room TV', ''],
    ['Phone', 'Admin'],
    ['MacBook', 'Admin'],
    ['This browser', 'Admin'],
  ],
  ai = true,
  play = -1,
  key = '';
const sig = o => JSON.stringify([Object.keys(RULES).filter(k => o[k]), o.max || 0]);
const facts = r => [r.k == 'hd' ? '' : '4K', r.h, r.a, r.i ? 'IMAX' : ''].filter(Boolean).join(', ');
const where = c =>
  c.bad
    ? `Stopped at ${Math.floor(c.up)}%`
    : c.up != null
      ? `${c.paused ? 'Paused at' : 'Saving to the server,'} ${Math.floor(c.up)}%`
      : c.wait
        ? 'TorBox is fetching it'
        : '';
const card = f =>
  `<button class="f" data-film="${f.id}"><i><img src="${f.p}" alt=""></i><b>${esc(f.t)}</b><span>${f.y}${f.show ? ', series' : ''}</span></button>`;
const button = (l, d, c = 'b q') => `<button class="${c}" ${d}>${l}</button>`;
function draw() {
  const q0 = byId('ask'),
    qv = q0?.value,
    qf = document.activeElement == q0 && q0;
  const [w, a] = page,
    m = byId('m'),
    act = document.activeElement?.dataset,
    key =
      act &&
      Object.keys(act)
        .map(k => `[data-${k}="${CSS.escape(act[k])}"]`)
        .join('');
  document.documentElement.style.setProperty('--g', w == 'film' ? titleById(a).c : '#0f0e0d');
  document.querySelectorAll('header [data-go]').forEach(b => b.classList.toggle('on', b.dataset.go == w));
  const n = (notes.pair ? 1 : 0) + Object.values(own).filter(o => o.c?.some(c => c.bad)).length;
  byId('nn').textContent = n;
  byId('nn').hidden = !n;
  if (w != 'search' && document.activeElement != byId('q')) byId('q').value = '';
  ({ films, search, film: () => film(titleById(a)), notes: notesPage, settings })[w](m, a);
  if (qv && byId('ask')) byId('ask').value = qv;
  if (qf && byId('ask')) byId('ask').focus({ preventScroll: true });
  byId('u').hidden = !undo;
  if (undo) byId('u').innerHTML = `${esc(undo.t)}${button('Undo', 'data-undo="1"', '')}`;
  if (key && act && document.activeElement == document.body)
    try {
      document.querySelector(key)?.focus({ preventScroll: true });
    } catch {}
}
