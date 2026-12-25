
/* ---------- delete ---------- */
// What was deleted here, by id. Nothing is sent until there is no more Undo.
const deleting = new Map();
const still = list => (list || []).filter(x => !deleting.has(x.id));
// `what` is {id} of a title, season or episode, or {file_id} of one copy. It goes everywhere:
// TorBox, this server and Titles.
async function remove(what, name) {
  try {
    const { also = [] } = await api('/api/library/delete?' + Object.entries(what).map(([k, v]) => k + '=' + encodeURIComponent(v)).join(''));
    if (!also.length) return removeSoon(what, name);
    confirmDo('Delete', `${name} came as one download with ${also.join(', ')}. Deleting it deletes that too.`, () => removeSoon({ ...what, also: true }, name));
  } catch (err) { fail(err); }
}
function removeSoon(what, name) {
  const id = what.id || what.file_id;
  if (deleting.has(id)) return;
  const timer = setTimeout(() => removeNow(id), OFFER_MS);
  deleting.set(id, { what, timer });
  toast('Deleted ' + name, { action: 'Undo', onAction: () => {
    if (deleting.get(id)?.timer !== timer) return;
    clearTimeout(timer);
    deleting.delete(id);
    loadLibrary().catch(fail);
  } });
  if (page.name === 'title' && page.data?.t?.id === id) go('titles');
  titles = still(titles);
  render();
}
async function removeNow(id, keepalive = false) {
  const it = deleting.get(id);
  if (!it?.timer) return;
  clearTimeout(it.timer);
  it.timer = 0;
  try { await api('/api/library/delete', 'POST', it.what, { keepalive }); }
  catch (err) { fail(err); }
  deleting.delete(id);
  titleCache.clear();
  await loadLibrary().catch(fail);
  loadStrip().catch(() => {});
}
// Before something is added: it may be what was just deleted.
function removeAll(keepalive) { return Promise.all([...deleting.keys()].map(id => removeNow(id, keepalive))); }
window.addEventListener('pagehide', () => removeAll(true));

/* ---------- copies: preferred, progress ---------- */
async function afterChange(text) {
  toast(text);
  titleCache.clear();
  await loadLibrary().catch(fail);
}
async function makePreferred(d, editionId) {
  try { await api('/api/v2/editions/default', 'POST', { title_id: d.titleId, edition_id: editionId }); await afterChange('Preferred copy changed'); }
  catch (err) { fail(err); }
}
// Two copies of the same cut can share progress. Files are separate until the owner
// confirms that the timelines match.
function cutName(edition) {
  const files = (edition.files || []).map(f => [f.filename, bytes(f.size)].join(' · ')).join(', ');
  return [edition.label, files, edition.duration_ms && dur(edition.duration_ms / 1000), !edition.available && 'Unavailable'].filter(Boolean).join(' · ');
}
async function linkProgress(titleId, editionId) {
  try {
    const title = await api('/api/v2/title/' + encodeURIComponent(titleId)).then(r => r.title);
    const current = title.editions.find(e => e.id === editionId);
    if (!current?.available) throw Error('This copy changed. Reload the page and try again.');
    const others = title.editions.filter(e => e !== current);
    if (!others.length) return toast('No other copies to link.');
    show('Link progress', `<p>Current copy · ${esc(cutName(current))}</p><p>Choose another copy of the same cut. Keep different cuts separate.</p>
      <div class="stack">${others.map(o => btn(esc(cutName(o)), 'link:pick', 'muted', '', `data-keep="${esc(current.id)}" data-absorb="${esc(o.id)}" style="white-space:normal;text-align:left;justify-content:flex-start"`)).join('')}</div>`);
  } catch (err) { fail(err); }
}
async function linkPick(keep, absorb) {
  if (!confirm('Link these copies for all profiles? Each viewer keeps their most recent progress. Separate watch histories cannot be restored. No files will be deleted.')) return false;
  try {
    await api('/api/v2/editions/merge', 'POST', { keep_edition_id: keep, absorb_edition_id: absorb });
    closeModal();
    await afterChange('Progress linked for this cut.');
    return true;
  } catch (err) { closeModal(); fail(err); return false; }
}

/* ---------- title settings: preferences, match ---------- */
function titleSettings(d) {
  const here = hereOf(d.t);
  show(d.t.title, `${line('Release preferences', btn(icon('adjust') + 'Edit', 'prefs:title', 'muted'))}
    ${here && here.match !== 'off' ? line('TMDB match', btn('Fix match', 'title:match', 'muted')) : ''}`);
}
function fixMatch(d) {
  const t = d.t, here = hereOf(t);
  if (!here) return toast("This title can't be matched by hand.", { bad: true });
  show('Match on TMDB', `<form id="mFind" class="who" autocomplete="off"><input class="field t" id="mQ" value="${esc(here.title)}" aria-label="Title"><input class="field y" id="mY" inputmode="numeric" placeholder="Year" value="${esc(here.year || t.year || '')}" aria-label="Year"><button class="muted" type="submit">Search</button></form><div class="cands" id="mHits"></div><div class="end" id="mPick"></div>`);
  const search = async () => {
    const hits = $('mHits'); $('mPick').innerHTML = '';
    hits.innerHTML = '<div class="skel"></div>';
    const q = $('mQ').value.trim(), y = $('mY').value.trim();
    try {
      const r = await api(`/api/tmdb/search?kind=${t.kind === 'show' ? 'show' : 'movie'}&q=${encodeURIComponent(q)}${y ? '&year=' + encodeURIComponent(y) : ''}`);
      const res = (r.results || []).slice(0, 8);
      hits.innerHTML = res.length ? res.map(h => `<button class="cand" type="button" aria-pressed="false" data-t="${esc(h.tmdb)}" data-n="${esc((h.title || '') + (h.year ? ' (' + h.year + ')' : ''))}">${h.poster ? `<img data-src="${esc(img(h.poster, 'w92'))}" alt="">` : ''}<span><b>${esc(h.title)}</b> <span class="faint">${esc(h.year || '')}</span></span></button>`).join('') : '<p class="faint">No results</p>';
      pics(hits);
      hits.querySelectorAll('.cand').forEach(b => b.onclick = () => {
        hits.querySelectorAll('.cand').forEach(x => x.setAttribute('aria-pressed', x === b));
        $('mPick').innerHTML = `<button class="primary" type="button" id="mUse">Match as ${esc(b.dataset.n)}</button>`;
        $('mUse').onclick = async () => {
          $('mUse').disabled = true;
          try { await api('/api/library/match', 'POST', { id: here.id, tmdb: Number(b.dataset.t) }); closeModal(); detailsCache.clear(); await afterChange('Matched'); }
          catch (err) { if ($('mUse')) $('mUse').disabled = false; fail(err); }
        };
      });
    } catch (err) { hits.innerHTML = `<p class="bad">${esc(err.message)}</p>`; }
  };
  $('mFind').onsubmit = e => { e.preventDefault(); search(); };
  search();
}

