
/* ---------- dialog ---------- */
let confirmAction = null;
function show(label, html, wide = false) {
  const m = $('modal');
  m.className = wide ? 'wide' : '';
  m.innerHTML = `<div class="top"><h2>${esc(label)}</h2><button type="button" class="tool" data-act="close" aria-label="Close" title="Close">${icon('close')}</button></div>${html}`;
  if (!m.open) m.showModal();
  pics(m);
}
function closeModal() { const m = $('modal'); if (m.open) m.close(); }
// Destructive actions always ask first, in words that say what goes and what stays.
function confirmDo(label, info, fn, danger = true) {
  confirmAction = fn;
  show(label, `<p>${esc(info)}</p><div class="end">${btn('Cancel', 'close')}${btn(esc(label), 'confirm', danger ? 'danger' : 'primary')}</div>`);
}

/* ---------- gate ---------- */
function showOnly(which) {
  $('app').classList.toggle('hide', which !== 'app');
  $('setupView').classList.toggle('hide', which !== 'setup');
  $('authView').classList.toggle('hide', which !== 'auth');
}
async function gate() {
  try {
    const r = await api('/api/setup/state', 'GET', null, { raw: true });
    if (r.ok && r.data?.claimed === false) return showOnly('setup');
  } catch {}
  showOnly('auth');
}
$('setupForm').onsubmit = async e => {
  e.preventDefault();
  try {
    await api('/api/setup/claim', 'POST', { code: $('setupCode').value.trim(), name: $('setupName').value.trim() || 'Laptop' });
    start();
  } catch (err) { fail(err); }
};
$('keyForm').onsubmit = e => {
  e.preventDefault();
  token = $('keyInput').value.trim();
  try { if (token) localStorage.setItem('mc_token', token); } catch {}
  start();
};
let pairTimer = null;
$('pairBtn').onclick = async () => {
  try {
    const r = await api('/api/v1/pair/start', 'POST', { kind: 'web', name: 'Admin site' });
    $('pairCode').textContent = r.code;
    $('pairWait').textContent = 'Waiting for approval…';
    $('pairBox').classList.remove('hide');
    $('pairBtn').classList.add('hide');
    clearInterval(pairTimer);
    pairTimer = setInterval(async () => {
      const p = await api('/api/v1/pair/poll', 'POST', { poll: r.poll }, { raw: true }).catch(() => null);
      const st = p?.data?.state;
      if (st === 'approved') { clearInterval(pairTimer); start(); }
      else if (st && st !== 'pending') {
        clearInterval(pairTimer);
        $('pairWait').textContent = st === 'denied' ? 'Denied' : 'Code expired';
        $('pairBtn').classList.remove('hide');
        $('pairBtn').textContent = 'New code';
      }
    }, 2000);
  } catch (err) { toast(err.message, { bad: true }); }
};
