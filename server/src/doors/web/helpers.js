'use strict';
const $ = id => document.getElementById(id);
let token = '';
try { token = localStorage.getItem('mc_token') || ''; } catch {}
let signed = false;

/* ---------- small helpers ---------- */
const esc = s => String(s ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
const pad = n => String(n).padStart(2, '0');
function bytes(n) {
  n = Number(n) || 0;
  if (n < 1024) return n + ' B';
  const u = ['KB','MB','GB','TB','PB']; let i = -1;
  do { n /= 1024; i++; } while (n >= 1024 && i < u.length - 1);
  return (n >= 100 ? n.toFixed(0) : n.toFixed(1)) + ' ' + u[i];
}
function dur(s) {
  s = Math.max(0, Math.round(s));
  const h = Math.floor(s / 3600), m = Math.floor(s % 3600 / 60);
  return h ? `${h}h ${pad(m)}m` : m ? `${m} min` : `${s} s`;
}
function clock(ms) {
  const s = Math.max(0, Math.floor(ms / 1000)), h = Math.floor(s / 3600), m = Math.floor(s % 3600 / 60);
  return (h ? h + ':' + pad(m) : m) + ':' + pad(s % 60);
}
function when(t) {
  const d = new Date(t * 1000), now = new Date();
  if (d.toDateString() === now.toDateString()) return d.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
  return d.toLocaleDateString(undefined, { month: 'short', day: 'numeric' });
}
function ago(t) {
  const s = Math.floor(Date.now() / 1000 - t);
  if (s < 120) return 'Now';
  if (s < 3600) return Math.floor(s / 60) + ' min ago';
  if (s < 86400) return Math.floor(s / 3600) + ' h ago';
  return when(t);
}
// The one-line reason is at most 120 characters, whatever the server sends.
const REASON_MAX = 120;
function cap(s, max = REASON_MAX) {
  s = String(s ?? '').trim();
  if ([...s].length <= max) return s;
  const cut = [...s].slice(0, max - 1).join('');
  const sp = cut.lastIndexOf(' ');
  return (sp > max / 2 ? cut.slice(0, sp) : cut).replace(/[\s.,;:·-]+$/, '') + '…';
}
const norm = s => String(s || '').toLowerCase().normalize('NFD').replace(/[\u0300-\u036f]/g, '').replace(/[^a-z0-9]+/g, ' ').trim();
// Polled panels repaint every few seconds: only write when the markup changed, so focus,
// half-confirmed buttons and selections survive.
function setHtml(el, html) {
  if (!el || el._html === html) return false;
  el.innerHTML = html; el._html = html;
  return true;
}
let iconSet = null;
function icon(n) {
  if (!iconSet) { try { iconSet = JSON.parse($('icons').textContent || '{}'); } catch { iconSet = {}; } }
  return `<span class="icon" aria-hidden="true">${iconSet[n] || ''}</span>`;
}
const GEAR = '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" aria-hidden="true"><path d="M9.4 4.5 10 2h4l.6 2.5 2.4 1.4 2.5-.6 2 3.4-1.8 1.9v2.8l1.8 1.9-2 3.4-2.5-.6-2.4 1.4L14 22h-4l-.6-2.5L7 18.1l-2.5.6-2-3.4 1.8-1.9v-2.8L2.5 8.7l2-3.4 2.5.6z"/><circle cx="12" cy="12" r="3.5"/></svg>';
const ARROW = '<svg width="16" height="16" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-linecap="round" stroke-width="1.7" aria-hidden="true"><path d="m7 4 6 6-6 6"/></svg>';
const btn = (html, act, cls = 'muted', label = '', extra = '') =>
  `<button type="button" class="${cls}" data-act="${esc(act)}"${label ? ` aria-label="${esc(label)}" title="${esc(label)}"` : ''} ${extra}>${html}</button>`;
const line = (l, r) => `<div class="line"><span>${l}</span>${r}</div>`;

// Images need the same sign-in as the API. A paired browser has a cookie, so plain
// src works; a browser signed in with a key fetches each image with its header.
const img = (p, size = 'w342') => p ? `/api/v1/img/${size}${p.startsWith('/') ? p : '/' + p}` : '';
const blobs = new Map();
const seen = new IntersectionObserver(es => es.forEach(e => { if (e.isIntersecting) { seen.unobserve(e.target); fill(e.target); } }), { rootMargin: '400px' });
async function fill(el) {
  const u = el.dataset.src;
  if (!token) { el.src = u; return; }
  try {
    if (!blobs.has(u)) blobs.set(u, fetch(u, { headers: { Authorization: 'Bearer ' + token } }).then(r => r.ok ? r.blob() : Promise.reject()).then(b => URL.createObjectURL(b)));
    el.src = await blobs.get(u);
  } catch { blobs.delete(u); }
}
function pics(root) { root?.querySelectorAll?.('img[data-src]:not([src])').forEach(el => seen.observe(el)); }
const poster = (p, cls = 'poster', size = 'w154') => p ? `<img class="${cls}" data-src="${esc(img(p, size))}" alt="" decoding="async">` : `<span class="${cls}"></span>`;

// How long a message with something to press stays.
const OFFER_MS = 9000;
function toast(text, opts = {}) {
  const el = document.createElement(opts.go ? 'button' : 'div');
  el.className = 'toast' + (opts.bad ? ' bad' : '');
  el.setAttribute('role', opts.bad ? 'alert' : 'status');
  el.innerHTML = opts.html || `<span>${esc(text)}</span>`;
  if (opts.go) { el.type = 'button'; el.onclick = () => { opts.go(); el.remove(); }; }
  if (opts.action) {
    const b = document.createElement('button');
    b.type = 'button'; b.textContent = opts.action;
    b.onclick = () => { opts.onAction(); el.remove(); };
    el.appendChild(b);
  }
  $('dock').appendChild(el);
  setTimeout(() => el.remove(), opts.bad ? 7000 : opts.go || opts.action ? OFFER_MS : 4500);
}

async function api(path, method = 'GET', body = null, { raw = false, signal, keepalive } = {}) {
  const headers = {};
  if (token) headers.Authorization = 'Bearer ' + token;
  if (method === 'POST') headers['Content-Type'] = 'application/json';
  const res = await fetch(path, { method, headers, credentials: 'same-origin', signal, keepalive,
    body: method === 'POST' ? JSON.stringify(body || {}) : undefined });
  const data = await res.json().catch(() => ({}));
  if (raw) return { ok: res.ok, status: res.status, data };
  if (res.status === 401 || (res.status === 403 && !signed)) { signed = false; await gate(); throw new Error('signin'); }
  if (!res.ok) throw new Error(data.error || data.message || 'The server answered ' + res.status);
  return data;
}
const fail = err => { if (err.message !== 'signin') toast(err.message, { bad: true }); };
