
/* ---------- start ---------- */
async function start() {
  try { await loadStrip(); }
  catch (err) {
    if (err.message !== 'signin') { showOnly('auth'); toast("Can't reach the server: " + err.message, { bad: true }); }
    return;
  }
  signed = true;
  clearInterval(pairTimer);
  showOnly('app');
  history.scrollRestoration = 'manual';
  route();
  loadLibrary().catch(fail);
  loadJobs().catch(() => {});
  pollDevices().then(() => { if (page.name === 'settings') paintDevices(); }).catch(() => {});
  loadTools().catch(() => {});
}
window.addEventListener('hashchange', route);
let tick = 0;
setInterval(() => {
  if (!signed || document.hidden) return;
  tick++;
  // Every 2 s while something downloads, every 10 s to notice that something does.
  if (running.size || tick % 5 === 0) loadJobs().catch(() => {});
  if (tick % 2 === 0) pollDevices().then(() => { if (page.name === 'settings') paintDevices(); }).catch(() => {});
  if (tick % 3 === 0) loadStrip().catch(() => {});
  if (tick % 15 === 0) { loadTools().catch(() => {}); if (page.name === 'titles' && !$('modal').open) loadLibrary().catch(() => {}); }
}, 2000);
document.addEventListener('visibilitychange', () => { if (!document.hidden && signed) { loadJobs().catch(() => {}); pollDevices().catch(() => {}); } });
initAppearance();
start();
