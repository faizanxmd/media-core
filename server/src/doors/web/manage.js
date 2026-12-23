
/* ---------- copies: preferred, save, remove ---------- */
function fileById(d, id) { for (const e of d.editions) for (const f of e.files || []) if (f.id === id) return [e, f]; return [null, null]; }
async function afterChange(text) {
  toast(text);
  titleCache.clear();
  await loadLibrary().catch(fail);
}
function removeLocal(d, fileId) {
  const [, f] = fileById(d, fileId);
  if (!f) return;
  const last = !hasLoc(f, 'torbox_remote');
  const others = d.editions.length > 1 ? ' Other copies of the title stay.' : '';
  confirmDo('Remove server copy', last
    ? `This is the only copy of ${f.filename}. Removing it deletes ${bytes(f.size)} from the server for good.${others}`
    : `Frees ${bytes(f.size)} on the server. This copy stays available through TorBox.`,
  async () => {
    try { await api('/api/v2/files/remove-local', 'POST', { file_id: f.id, last }); await afterChange('Server copy removed'); loadStrip().catch(() => {}); }
    catch (err) { fail(err); }
  });
}
function evictFileCache(d, fileId) {
  const [, f] = fileById(d, fileId);
  if (!f) return;
  confirmDo(
    'Clear cloud cache',
    `Removes only the local cached parts of ${f.filename} for a cold playback test. Watch progress and library entries are preserved. Refused while the file is playing.`,
    async () => {
      try {
        const r = await api('/api/v2/cache/evict', 'POST', { file_id: f.id, confirm: true });
        await afterChange(r.evicted ? `Cloud cache cleared (${bytes(r.freed_bytes || 0)} freed)` : 'Cloud cache was already cold');
      } catch (err) { fail(err); }
    },
  );
}
function removeTorbox(d, fileId) {
  const [, f] = fileById(d, fileId);
  const l = locs(f).find(x => x.kind === 'torbox_remote');
  if (!l) return;
  const onSrv = hasLoc(f, 'local_permanent');
  confirmDo(onSrv ? 'Delete from TorBox' : 'Delete copy', onSrv
    ? `Deletes the whole TorBox upload for ${f.filename}. Your server copy stays.`
    : `Deletes the whole TorBox upload for ${f.filename} and removes it from Titles.`,
    async () => {
      try {
        await api('/api/torbox/delete', 'POST', { torrent_id: l.torbox_torrent_id });
        const wasOnly = !onSrv && d.editions.filter(e => e.available).length <= 1;
        await afterChange(onSrv ? 'Removed from TorBox' : 'Deleted');
        if (wasOnly && page.name === 'title') go('titles');
      } catch (err) { fail(err); }
    });
}
function forgetTitle(titleId) {
  confirmDo('Remove from Titles', 'Removes this unavailable title from your library. Where you left off is kept, in case you add it again.', async () => {
    try {
      await api('/api/v2/titles/forget', 'POST', { title_id: titleId });
      await afterChange('Removed from Titles');
      if (page.name === 'title') go('titles');
    } catch (err) { fail(err); }
  });
}
async function saveToServer(d, fileId) {
  const [, f] = fileById(d, fileId);
  const l = locs(f).find(x => x.kind === 'torbox_remote' && x.available);
  if (!l) return;
  const m = metaOf(d);
  try {
    const r = await api('/api/torbox/download', 'POST', { torrent_id: l.torbox_torrent_id, file_id: l.torbox_file_id, kind: d.kind, title: d.t?.title || m.title || '', year: d.t?.year || 0, season: d.season || 0, episode: d.episode || 0 });
    track(r.job);
    toast('Saving to the server', { action: 'Cancel', onAction: () => jobAct(r.job.id, 'cancel') });
    await loadJobs();
  } catch (err) { fail(err); }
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

/* ---------- title settings: match, delete from server ---------- */
function titleSettings(d) {
  const here = hereOf(d.t);
  show(d.t.title, `${line('Release preferences', btn(icon('adjust') + 'Edit', 'prefs:title', 'muted'))}
    ${here && here.match !== 'off' ? line('TMDB match', btn('Fix match', 'title:match', 'muted')) : ''}
    ${here?.size ? line(`Server copies <small>${bytes(here.size)}</small>`, btn('Delete from server', 'title:delete', 'dangerText')) : ''}
    <p class="faint">TorBox copies are removed one at a time under Copies.</p>`);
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
function deleteFromServer(d) {
  const t = d.t, here = hereOf(t);
  if (!here) return;
  confirmDo('Delete from server', `Deletes every server copy of ${t.title} (${bytes(here.size)}) from disk. TorBox copies stay. This can't be undone.`, async () => {
    try { await api('/api/library/delete', 'POST', { id: here.id }); await afterChange(`Deleted ${t.title} · ${bytes(here.size)} freed`); loadStrip().catch(() => {}); go('titles'); }
    catch (err) { fail(err); }
  });
}
