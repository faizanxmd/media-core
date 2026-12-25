
/* ---------- one place for clicks and changes ---------- */
document.addEventListener('click', e => {
  const el = e.target.closest?.('[data-act]');
  if (!el || el.disabled) return;
  const a = el.dataset.act, ds = el.dataset, d = page.data;
  const run = {
    close: closeModal,
    confirm: () => { const fn = confirmAction; confirmAction = null; closeModal(); fn?.(); },
    home: () => { $('q').value = ''; go('titles'); },
    back: () => go($('q').value.trim() ? 'search' : 'titles'),
    add: () => { $('q').value = ''; go('search'); $('q').focus(); },
    open: () => go('title/' + encodeURIComponent(ds.id)),
    tmdb: () => go(`tmdb/${ds.kind}/${ds.tmdb}`),
    episode: () => go(showRoute(d.season, Number(ds.ep))),
    'season:cloud': () => saveCloudSeason(d, el),
    'season:find': () => findSeason(d),
    'season:add': () => addSeason(d, ds.hash),
    'season:check': () => checkSeason(d, ds.hash),
    'job:pause': () => jobAct(ds.job, 'pause'), 'job:resume': () => jobAct(ds.job, 'resume'),
    'job:cancel': () => jobAct(ds.job, 'cancel'), 'job:retry': () => jobAct(ds.job, 'retry'),
    'jobs:clear': clearJobs,
    'pair:deny': () => answer(ds.code, 'deny', ds.name), 'pair:admin': () => answer(ds.code, 'admin', ds.name), 'pair:player': () => answer(ds.code, 'player', ds.name),
    'device:revoke': () => confirmDo('Remove device', `${ds.name} will need to pair again to use this server.`, async () => {
      try { await api(`/api/devices/${encodeURIComponent(ds.device)}/revoke`, 'POST'); toast(`${ds.name} removed`); await pollDevices(); paintDevices(); } catch (err) { fail(err); }
    }),
    'releases:find': () => d && findReleases(d),
    'releases:all': () => { const r = relCache.get(relKey(d)); if (r) { r.showAll = true; paintTitlePage(d); } },
    'releases:clearAsk': () => d && findReleases(d, { note: '', skipProbe: true }),
    'releases:outside': () => { const r = relCache.get(relKey(d)); if (r) { r.showOutside = true; paintTitlePage(d); } },
    'release:inspect': () => { const r = relCache.get(relKey(d)); if (r) { r.open = r.open === ds.hash ? null : ds.hash; paintTitlePage(d); document.querySelector(`[data-act="release:inspect"][data-hash="${ds.hash}"]`)?.focus({ preventScroll: true }); } },
    'release:add': () => addRelease(d, ds.hash, false),
    'release:switch': () => addRelease(d, ds.hash, true),
    'edition:default': () => makePreferred(d, ds.edition),
    'edition:link': () => linkProgress(d.titleId, ds.edition),
    'copy:inspect': () => { if (d) { d.openCopy = d.openCopy === ds.file ? null : ds.file; paintTitlePage(d); } },
    'copies:dead': () => { if (d) { d.showDead = true; paintTitlePage(d); } },
    'link:pick': () => linkPick(ds.keep, ds.absorb),
    'file:save': () => saveToServer(d, ds.file),
    'file:unlocal': () => removeLocal(d, ds.file),
    'file:untorbox': () => removeTorbox(d, ds.file),
    'file:evictcache': () => evictFileCache(d, ds.file),
    'title:settings': () => titleSettings(d),
    'title:match': () => fixMatch(d),
    'title:delete': () => deleteFromServer(d),
    'title:forget': () => forgetTitle(ds.id || d?.titleId),
    'prefs:title': () => openPrefs(d?.key, d?.t?.title || metaOf(d || {}).title || 'This title'),
    'prefs:defaults': () => openPrefs('', 'All titles'),
    'prefs:read': readNote,
    'prefs:reset': resetRules,
    accent: () => { setAccent(ds.accent); paintSettings(); },
    'view:server': () => { view.filter = 'server'; saveView(); go('titles'); },
    'lib:rescan': async () => { el.disabled = true; try { const r = await api('/api/library/rescan', 'POST'); toast(`Found ${r.items || 0} items`); titleCache.clear(); await loadLibrary(); } catch (err) { fail(err); } finally { el.disabled = false; } },
    'lib:tmdb': async () => { el.disabled = true; try { const r = await api('/api/tmdb/sync', 'POST'); toast(`Updated ${r.updated || 0} titles`); titleCache.clear(); await loadLibrary(); } catch (err) { fail(err); } finally { el.disabled = false; } },
    'problems:clear': async () => { try { await api('/api/v2/journal/problems/clear', 'POST'); loadSettingsData(); } catch (err) { fail(err); } },
    'health:delete': () => confirmDo('Delete playback health', 'Deletes playback health and saved app and server diagnostics.', async () => { try { await api('/api/v2/journal/delete', 'POST', { what: 'diagnostics' }); toast('Deleted'); paintHealth(); } catch (err) { fail(err); } }),
  }[a];
  if (run) { e.preventDefault(); run(); }
});
function saveView() { try { localStorage.setItem('mc_view', JSON.stringify(view)); } catch {} }
document.addEventListener('submit', e => {
  const form = e.target?.closest?.('[data-submit]');
  if (form?.dataset?.submit === 'releases:ask' && page.data) {
    e.preventDefault();
    const note = $('relAsk')?.value?.trim() || '';
    findReleases(page.data, { note, skipProbe: true });
  }
});
document.addEventListener('change', async e => {
  const el = e.target, a = el.dataset?.change;
  if (!a) return;
  const d = page.data;
  if (a === 'filter' || a === 'sort') { view[a] = el.value; saveView(); paintTitles(); }
  else if (a === 'season') go(showRoute(el.value));
  else if (a === 'mode' && d) addMode[d.key] = el.value;
  else if (a === 'prefs:sync') syncRules();
  else if (a === 'storage') {
    try { const p = await api('/api/releases/prefs'); await api('/api/releases/prefs', 'POST', { defaults: { ...p.defaults, storage: el.value } }); toast('Saved'); prefsInfo = null; relCache.clear(); }
    catch (err) { fail(err); }
  } else if (a === 'ai') {
    try { await api('/api/releases/prefs', 'POST', { ai: el.checked }); toast(el.checked ? 'DeepSeek reads written preferences' : 'Written preferences are read on this server'); }
    catch (err) { el.checked = !el.checked; fail(err); }
  }
});
$('home').onclick = () => { $('q').value = ''; go('titles'); };
$('settingsBtn').onclick = () => {
  if (page.name === 'settings') return go(page.section ? 'settings' : settingsReturn);
  settingsReturn = location.hash.slice(1) || 'titles';
  go('settings');
};
// Keys: / search, Esc goes back a level.
document.addEventListener('keydown', e => {
  if (!signed || e.ctrlKey || e.metaKey || e.altKey || $('modal').open) return;
  if (typing(e.target)) return;
  if (e.key === '/') { e.preventDefault(); $('q').focus(); $('q').select(); return; }
  if (e.key === 'Escape') {
    if (page.name === 'title' && page.data?.episode) go(showRoute(page.data.season));
    else if (page.name === 'title') document.querySelector('[data-act="back"]')?.click();
    else if (page.name === 'settings') $('settingsBtn').click();
    else if (page.name !== 'titles') go('titles');
  }
});
