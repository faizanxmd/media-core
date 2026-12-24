
/* ---------- downloads (jobs) ---------- */
const LIVE = ['downloading', 'queued', 'placing', 'paused'];
const STATE = { downloading: 'Downloading', queued: 'Waiting', paused: 'Paused', placing: 'Moving into the library', done: 'Done', failed: 'Failed', cancelled: 'Cancelled' };
// Jobs seen running; when one finishes, the library reloads once and a toast opens the title.
const running = new Set();
function track(j) { if (j?.id && j.state !== 'done' && j.state !== 'failed' && j.state !== 'cancelled') running.add(j.id); }
const jobName = j => (j.title || 'Download') + (j.year ? ` (${j.year})` : '') + (j.season ? ` · S${pad(j.season)}${j.episode ? 'E' + pad(j.episode) : ''}` : '');
const pct = j => j.total_bytes ? Math.min(100, j.done_bytes * 100 / j.total_bytes) : 0;
// Which titles have a name, and which downloads belong to a title: looked up once for every list the server sends.
let named = { titles: null, byName: null }, jobsBy = { titles: null, jobs: null, byTitle: null };
const into = (map, key, value) => map.has(key) ? map.get(key).push(value) : map.set(key, [value]);
// The title a download belongs to, by its name and year.
function titleOfJob(j) {
  if (named.titles !== titles) {
    named = { titles, byName: new Map() };
    for (const t of titles) into(named.byName, norm(t.title), t);
  }
  const n = norm(j.title), same = n && named.byName.get(n);
  if (!same) return null;
  return same.find(t => t.kind === (j.season ? 'show' : 'movie') && (!j.year || !t.year || t.year === j.year)) || same[0];
}
function jobsOf(t) {
  if (jobsBy.titles !== titles || jobsBy.jobs !== jobs) {
    jobsBy = { titles, jobs, byTitle: new Map() };
    for (const j of jobs) into(jobsBy.byTitle, titleOfJob(j), j);
  }
  return jobsBy.byTitle.get(t) || [];
}
let pollNumber = 0, lastApplied = 0;
async function loadJobs() {
  const poll = ++pollNumber;
  const r = await api('/api/jobs');
  if (poll < lastApplied) return;
  lastApplied = poll;
  jobs = (r.jobs || []).slice().sort((a, b) => (b.created || 0) - (a.created || 0));
  const fresh = jobs.filter(j => running.has(j.id) && !LIVE.includes(j.state));
  for (const j of jobs) if (LIVE.includes(j.state)) running.add(j.id); else running.delete(j.id);
  paintJobs();
  paintLive();
  const done = fresh.filter(j => j.state === 'done');
  if (done.length) {
    try { await loadLibrary(); }
    catch (err) {
      // Retry on the next poll without announcing an addition prematurely.
      for (const j of done) running.add(j.id);
      throw err;
    }
    for (const j of done) {
      const t = titleOfJob(j);
      toast('', { html: `<span>Added · <b>${esc(t ? t.title : j.title || 'Download')}</b></span>`, go: () => go(t ? 'title/' + encodeURIComponent(t.id) : 'titles') });
    }
  }
}
// One download's controls: pause or resume while it runs, retry after it failed.
function jobControls(j) {
  if (j.state === 'failed' || j.state === 'cancelled') return btn(icon('refresh') + 'Retry', 'job:retry', 'retry', '', `data-job="${esc(j.id)}"`);
  if (j.state === 'placing') return '';
  return (j.state === 'paused' ? btn('Resume', 'job:resume', 'muted', '', `data-job="${esc(j.id)}"`) : btn('Pause', 'job:pause', 'muted', '', `data-job="${esc(j.id)}"`))
    + btn('Cancel', 'job:cancel', 'minor', '', `data-job="${esc(j.id)}"`);
}
function progressHtml(j) {
  return `<span class="progress"><span>${STATE[j.state] || j.state} ${Math.floor(pct(j))}%</span><span class="meter"><i style="width:${pct(j).toFixed(1)}%"></i></span></span>`;
}
// Settings › Activity: every download, active first, then finished ones.
function paintJobs() {
  const live = jobs.filter(j => LIVE.includes(j.state)), old = jobs.filter(j => !LIVE.includes(j.state));
  let html = live.length ? live.map(j => {
    const going = j.state === 'downloading';
    const left = going && j.speed_bps > 0 && j.total_bytes > j.done_bytes ? dur((j.total_bytes - j.done_bytes) / j.speed_bps) + ' left' : '';
    return line(`<strong>${esc(jobName(j))}</strong><small>${esc([STATE[j.state], j.total_bytes ? `${Math.floor(pct(j))}% of ${bytes(j.total_bytes)}` : '', going && j.speed_bps ? bytes(j.speed_bps) + '/s' : '', left].filter(Boolean).join(' · '))}</small>`,
      `<span class="buttons">${jobControls(j)}</span>`);
  }).join('') : '<p class="faint">No downloads running.</p>';
  if (old.length) html += `<div class="line"><span class="faint">Finished</span>${btn('Clear', 'jobs:clear', 'minor')}</div>` + old.map(j => line(
    `<strong>${esc(jobName(j))}</strong>${j.state === 'failed' ? `<small class="bad">${esc(j.error || 'Failed')}</small>` : j.state === 'cancelled' ? '<small>Cancelled</small>' : `<small>${j.created ? when(j.created) : ''}${j.total_bytes ? ' · ' + bytes(j.total_bytes) : ''}</small>`}`,
    `<span class="buttons">${j.state === 'done' ? '' : jobControls(j)}</span>`)).join('');
  setHtml($('jobs'), html);
}
async function jobAct(id, a) {
  try {
    const r = await api(`/api/jobs/${encodeURIComponent(id)}/${a}`, 'POST');
    if (a === 'retry') { track(r.job); toast('Trying again'); }
    await loadJobs();
  } catch (err) { fail(err); }
}
async function clearJobs() { try { await api('/api/clear', 'POST'); await loadJobs(); } catch (err) { fail(err); } }

// The keyboard is busy with a field.
const typing = el => el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT' || el.isContentEditable);
