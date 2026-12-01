"use strict";
// Media Core in a browser. One bar across the top, and two kinds of page under it:
//   watching  Home, Films, Shows, Search and a title's page (and the player, player.js)
//   managing  Downloads (add a link, follow it) and Settings (Library, Devices, Server, Appearance),
//             plus one page per title's files (#/files/<id>). Only admin devices see these.
// The watching pages, Settings' frame, Devices, Appearance and pairing live here; Downloads, the Library and
// Server tabs and the file pages in manager.js. player.js reads $, esc, icon, img, api, me, serverName and
// serverLabel from here: keep those names. The player is styled on its own (player.css).
const $ = (s, el = document) => el.querySelector(s);
const $$ = (s, el = document) => [...el.querySelectorAll(s)];
const esc = s => String(s ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
const icon = (n, cls = "") => `<svg class="i ${cls}" aria-hidden="true"><use href="#i-${n}"/></svg>`;
const img = (path, size) => path ? `/api/v1/img/${size}${path}` : "";

let serverName = "the server", serverVersion = "";
const serverLabel = () => serverName === "the server" ? "The server" : serverName;
fetch("/api/v1/hello").then(r => r.ok ? r.json() : null).then(d => {
  if (d?.name) serverName = d.name;
  if (d?.version) serverVersion = d.version;
}).catch(() => {});

async function api(path, body, opts = {}) {
  try {
    const r = await fetch(path, body === undefined ? {} : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body), ...opts });
    const j = await r.json().catch(() => ({ error: `HTTP ${r.status}` }));
    if (!r.ok && !j.error) j.error = `HTTP ${r.status}`;
    // this browser lost its key (revoked), or the server isn't set up: go to the screen that fixes it
    if ((r.status === 401 && j.error === "pair") || (r.status === 403 && j.error === "setup")) needKey(j.error);
    else if (r.status === 403 && j.error === "admin") j.error = "Only an admin device can do this";
    return j;
  } catch {
    return { error: `Can't reach ${serverName}`, offline: true };
  }
}
const store = {
  get(k) { try { return localStorage.getItem(k); } catch { return null; } },
  set(k, v) { try { localStorage.setItem(k, v); } catch {} },
};

// The accent, chosen in Settings › Appearance: Play buttons and progress, nothing else. Kept in this browser.
// [button, button under the pointer, progress, words, words on a button]
const ACCENTS = {
  Blue: ["#2C49F2", "#3D5AFF", "#4F6BFF", "#93A6FF", "#FFFFFF"],
  White: ["#ECEDF1", "#FFFFFF", "#ECEDF1", "#ECEDF1", "#0B0C0E"],
  Ember: ["#C9551F", "#DB6329", "#EC7034", "#F4A274", "#FFFFFF"],
  Red: ["#D11A24", "#E6262F", "#F0353D", "#FF7B80", "#FFFFFF"],
};
function applyAccent(name) {
  const a = ACCENTS[name] || ACCENTS.Blue, r = document.documentElement.style;
  ["--accent", "--accent-up", "--progress", "--accent-text", "--on-accent"].forEach((k, i) => r.setProperty(k, a[i]));
}
applyAccent(store.get("accent"));

// a short line at the foot of the window; bad: something went wrong, so it stays until it's clicked or 12 s pass
let noteT;
function note(msg, bad) {
  const n = $("#note");
  n.innerHTML = `${bad ? icon("Warn") : icon("Ok")}<span>${esc(msg)}</span>`;
  n.classList.add("on"); n.classList.toggle("bad", !!bad);
  n.onclick = () => n.classList.remove("on");
  clearTimeout(noteT); noteT = setTimeout(() => n.classList.remove("on"), bad ? 12000 : 2800);
}

// ---------- words ----------
const plural = (n, one, many = one + "s") => `${n} ${n === 1 ? one : many}`;
const pad2 = n => String(Number(n) || 0).padStart(2, "0");
function bytes(b) {
  if (b == null) return "Unknown size";
  const u = ["B", "KB", "MB", "GB", "TB"]; let i = 0;
  while (b >= 1000 && i < u.length - 1) { b /= 1000; i++; }
  return (i < 2 ? Math.round(b) : b.toFixed(b >= 100 ? 0 : 1)) + " " + u[i];
}
// seconds as words: "1 h 12 min", "8 min", "40 s"
function dur(s) {
  if (s == null || !isFinite(s)) return "";
  s = Math.round(s);
  if (s >= 3600) { const m = Math.floor(s % 3600 / 60); return `${Math.floor(s / 3600)} h${m ? ` ${m} min` : ""}`; }
  if (s >= 60) return `${Math.round(s / 60)} min`;
  return `${s} s`;
}
const mins = ms => dur(Math.max(60, Math.round(ms / 60000) * 60));
const leftText = ms => ms < 60000 ? "Less than a minute left" : mins(ms) + " left";
// a time in the past, the way people say it: "Just now", "Today, 14:05", "3 days ago", "12 Nov"
function ago(t) {
  const d = new Date(t * 1000), now = new Date(), s = (now - d) / 1000;
  const hm = d.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
  if (s < 90) return "Just now";
  if (d.toDateString() === now.toDateString()) return `Today, ${hm}`;
  if (s < 2 * 86400 && new Date(now - 86400e3).toDateString() === d.toDateString()) return `Yesterday, ${hm}`;
  if (s < 7 * 86400) return `${plural(Math.max(1, Math.round(s / 86400)), "day")} ago`;
  return d.toLocaleDateString(undefined, { day: "numeric", month: "short" });
}
const durMs = it => it?.watch?.dur > 0 ? it.watch.dur : (it?.info?.dur || 0) * 1000 || (it?.meta?.runtime || 0) * 60000;
const pos = it => it?.watch?.pos || 0;
const progress = it => { const d = durMs(it); return pos(it) > 0 && d > 0 ? Math.min(1, pos(it) / d) : 0; };
const resumable = it => it && pos(it) > 0 && !it.watch?.watched && durMs(it) > pos(it);
// worth saying "Resume" for: a minute or two in is still just "Play" (it still picks up where it stopped)
const begun = it => resumable(it) && progress(it) >= .05;
const displayTitle = it => (it.type !== "episode" && it.meta?.title) || it.title;
const showTitle = it => it.show || displayTitle(it);
const displayYear = it => it.year > 0 ? it.year : it.meta?.year || 0;
const named = e => e.title && e.title.toLowerCase() !== `episode ${e.episode}`;
const epShort = it => `S${it.season} · E${it.episode}`;
const epWords = it => named(it) ? `${epShort(it)} · ${it.title}` : `Season ${it.season}, Episode ${it.episode}`;
const dots = list => list.filter(Boolean).map(x => `<span>${esc(x)}</span>`).join("");

// ---------- what plays in this browser ----------
// The engine decides (play.go). Nearly everything plays, so only the exceptions are marked.
let playsAt = 0, playsMap = { ready: {}, blocked: {} };
async function plays() {
  if (Date.now() - playsAt < 30000) return playsMap;
  const r = await webAPI("/api/v1/web");
  if (!r.error) { playsMap = { ready: r.ready || {}, blocked: r.blocked || {} }; playsAt = Date.now(); }
  return playsMap;
}
const cantPlay = it => it && playsMap.blocked[it.id];
// where a file plays: this browser, the TV, the phone (the engine decides: play.go)
const DEVICES = [["here", "This browser"], ["tv", "TV"], ["phone", "Phone"]];
const howWord = d => !d.ok ? `Can't show ${d.why || "this file"}` : d.how === "repack" ? "Repackaged as it plays" : d.how === "light" ? "By its Light copy" : "Plays as it is";
// one line: a tick or a cross per device, the reason in the tooltip; or rows with the reason under each
const playsLine = (on, why) => on ? `<span class="playsline">${DEVICES.filter(([k]) => on[k]).map(([k, l]) =>
  `<span class="plays ${on[k].ok ? "" : "no"}" title="${esc(howWord(on[k]))}">${icon(on[k].ok ? "Ok" : "No")}${l}</span>`).join("")}</span>`
  + (why ? DEVICES.filter(([k]) => on[k] && !on[k].ok).map(([k, l]) => `<small class="playswhy">${l} can't show ${esc(on[k].why || "this file")}</small>`).join("") : "") : "";
const playsRows = on => on ? DEVICES.filter(([k]) => on[k]).map(([k, l]) =>
  `<div class="plays ${on[k].ok ? "" : "no"}">${icon(on[k].ok ? "Ok" : "No")}<span><b>${l}</b><small>${esc(howWord(on[k]))}</small></span></div>`).join("") : "";

// ---------- who this browser is ----------
let me = null; // { id, name, role, kind }
const isAdmin = () => me?.role === "admin";
function needKey(why) {
  me = null;
  const want = why === "setup" ? "#/setup" : "#/join";
  if (location.hash !== want && !location.hash.startsWith("#/join")) location.replace(want);
}
function browserLabel() {
  const ua = navigator.userAgent;
  const b = /Edg\//.test(ua) ? "Edge" : /Firefox\//.test(ua) ? "Firefox" : /Chrome\//.test(ua) ? "Chrome" : /Safari\//.test(ua) ? "Safari" : "Browser";
  const o = /iPhone/.test(ua) ? "iPhone" : /iPad/.test(ua) ? "iPad" : /Android/.test(ua) ? "Android" : /Mac OS X/.test(ua) ? "Mac" : /Windows/.test(ua) ? "Windows" : /Linux/.test(ua) ? "Linux" : "";
  return o ? `${b} on ${o}` : b;
}

// ---------- the bar ----------
// Left: back (on a page you came into), the wordmark, and what there is to watch. Right: Search, Downloads
// (for admins; a ring shows the download running now) and Settings. On a phone the words go and the icons stay.
let navKey = "";
function drawTop() {
  $("#top").innerHTML = `<div class="top-in">
    <button class="iconbtn back" id="topBack" aria-label="Back" title="Back">${icon("Back")}</button>
    <a class="brand" href="#/" aria-label="Media Core, Home"><img src="/wordmark.svg" alt="" width="84" height="32"></a>
    <nav class="places" aria-label="Library"><a href="#/" data-k="home">Home</a><a href="#/films" data-k="films">Films</a><a href="#/shows" data-k="shows">Shows</a></nav>
    <span class="grow"></span>
    <a class="find" href="#/search" data-k="search" aria-label="Search" title="Search (/)">${icon("Find")}<span>Search</span><kbd>/</kbd></a>
    ${isAdmin() ? `<a class="iconbtn dl" href="#/downloads" data-k="downloads" aria-label="Downloads" title="Downloads"><span class="ring"></span>${icon("Download")}<span class="count-badge" data-n></span></a>` : ""}
    <a class="iconbtn" href="#/settings" data-k="settings" aria-label="Settings" title="Settings">${icon("Gear")}</a></div>`;
  $("#topBack").onclick = goBack;
  setNav(navKey);
  drawActivity();
}
function setNav(k, back = document.body.classList.contains("detail")) {
  navKey = k;
  for (const a of $$("#top [data-k]")) a.classList.toggle("on", a.dataset.k === k);
  document.body.classList.toggle("bare", ["setup", "join"].includes(k));
  document.body.classList.toggle("detail", back);
}
// the Downloads button: how many are going or waiting, and a ring for how far the current one is
function drawActivity() {
  const b = $("#top .dl"); if (!b) return;
  const S = window.Manager ? Manager.state() : null;
  const live = S ? S.jobs.filter(j => ["downloading", "processing", "converting"].includes(j.state)) : [];
  const n = S ? S.jobs.filter(j => ["downloading", "processing", "converting", "queued", "paused"].includes(j.state)).length : 0;
  const j = live[0];
  b.classList.toggle("busy", !!j);
  b.style.setProperty("--p", j ? Math.max(4, j.progress || 0) : 0);
  $("[data-n]", b).textContent = n || "";
  b.title = !n ? "Downloads" : j ? `Downloads · ${Manager.jobName(j)}, ${j.progress || 0}%${n > 1 ? ` · ${n - 1} more` : ""}` : `Downloads · ${n} waiting`;
}
addEventListener("scroll", () => document.body.classList.toggle("scrolled", scrollY > 8), { passive: true });

// ---------- pieces ----------
const page = () => $("#page");
// hero: the page starts with a picture that runs under the bar
function show(html, cls = "", { hero = false, still = false } = {}) {
  const p = page();
  p.className = cls;
  p.innerHTML = html;
  document.body.classList.toggle("hero", hero);
  if (!still) { p.style.animation = "none"; void p.offsetWidth; p.style.animation = ""; }
  wireShelves(p);
}
function loadingPage() { document.body.classList.remove("hero"); page().className = ""; page().innerHTML = `<div class="centre later"><div class="spin"></div></div>`; }
function errorPage(retry) {
  show(`<div class="centre"><h2 class="h2">Can't reach ${esc(serverName)}</h2>
    <p class="t2 measure">Check that ${esc(serverName)} is on, and that this device is on the home network.</p>
    <button class="btn" id="retry">${icon("Refresh")}Try again</button></div>`);
  $("#retry").onclick = retry;
}
// a page's name, and what it holds; tools sit to its right
const pageHead = (name, extra = "", tools = "") => `<div class="pagehead"><div class="ph-t"><h1 class="h1">${esc(name)}</h1>${extra}</div>${tools ? `<div class="ph-tools">${tools}</div>` : ""}</div>`;

// the picture across a page: the full-size one on a sharp or wide screen
const bigPic = () => innerWidth * (devicePixelRatio || 1) > 1600 ? "original" : "w1280";
const fadeIn = `onload="this.classList.add('in')"`;
const bar = f => `<span class="prog"><i style="width:${Math.max(3, f * 100).toFixed(1)}%"></i></span>`;
// formats as plain words in small outlined marks (no trademark logos in the repo)
function formatMarks(i) {
  if (!i) return [];
  const out = [], hdr = i.hdr || "", a = i.audio || "";
  if (i.res === "4K") out.push("4K");
  else if (i.res) out.push(i.res === "1080p" ? "HD" : i.res);
  if (hdr.startsWith("Dolby Vision")) out.push("Dolby Vision");
  else if (hdr) out.push(hdr);
  if (a.includes("Atmos")) out.push("Dolby Atmos");
  else if (a.startsWith("DTS:X")) out.push("DTS:X");
  else if (a.startsWith("DTS-HD MA")) out.push("DTS-HD MA");
  else if (a.startsWith("TrueHD")) out.push("TrueHD");
  else if (/5\.1|7\.1/.test(a)) out.push(a.match(/[57]\.1/)[0]);
  return out;
}
const marks = i => { const m = formatMarks(i); return m.length ? `<span class="marks">${m.map(x => `<span class="mark">${esc(x)}</span>`).join("")}</span>` : ""; };

// a poster with its name under it
function poster(it) {
  const name = esc(displayTitle(it)), f = it.type === "movie" ? progress(it) : 0;
  const pic = it.meta?.poster ? `<img src="${img(it.meta.poster, "w342")}" alt="" loading="lazy" decoding="async" ${fadeIn}>` : `<span class="noart">${name}</span>`;
  const sub = [displayYear(it) || "", it.type === "show" && it.count ? plural(it.count, "episode") : ""].filter(Boolean).join(" · ");
  const seen = it.type === "movie" ? it.watch?.watched : it.type === "show" && it.count > 0 && it.unseen === 0;
  return `<a class="poster ${cantPlay(it) ? "dim" : ""}" href="#/title/${it.id}">
    <span class="art">${pic}${cantPlay(it) ? `<span class="badge bad" title="${esc("Doesn't play in this browser: it can't show " + cantPlay(it))}">${icon("No")}</span>` : seen ? `<span class="badge" title="Watched">${icon("Check")}</span>` : ""}${f ? bar(f) : ""}</span>
    <span class="cap"><span class="pname one">${name}</span><span class="psub one fig">${esc(sub)}</span></span></a>`;
}
// a wide picture for Continue watching: it plays straight away
function wcard(it) {
  const ep = it.type === "episode";
  const pic = ep ? img(it.meta?.still, "w780") || img(it.meta?.backdrop, "w780") : img(it.meta?.backdrop, "w780") || img(it.meta?.still, "w780");
  const left = pos(it) > 0 && durMs(it) > pos(it) ? leftText(durMs(it) - pos(it)) : "";
  return `<button class="wcard ${cantPlay(it) ? "dim" : ""}" data-open="${it.id}" aria-label="${esc((begun(it) ? "Resume " : "Play ") + showTitle(it))}">
    <span class="art">${pic ? `<img src="${pic}" alt="" loading="lazy" decoding="async" ${fadeIn}>` : ""}
      <span class="glyph">${icon("Play")}</span>${progress(it) ? bar(progress(it)) : ""}</span>
    <span class="cap"><span class="pname one">${esc(showTitle(it))}</span><span class="psub one fig">${esc([ep ? epShort(it) : "", left].filter(Boolean).join(" · "))}</span></span></button>`;
}
// a title still on its way, in Recently added: how far along
const dlCard = d => `<a class="poster dl" ${isAdmin() ? `href="#/downloads"` : ""}><span class="art"><span class="dlw"><span class="dlname">${esc(d.title.replace(/ \(\d{4}\)$/, ""))}</span></span>${bar((d.progress || 0) / 100)}</span>
    <span class="cap"><span class="pname one">${d.state === "downloading" ? "Downloading" : "Getting ready"}</span><span class="psub fig">${d.progress || 0}%${d.eta ? ` · ${esc(d.eta)} left` : ""}</span></span></a>`;
// a row that scrolls sideways, with arrows on a computer
function shelf(title, list, make, more = "") {
  if (!list?.length) return "";
  return `<section class="shelf"><div class="shelf-head"><h2 class="h2">${more ? `<a href="${more}">${esc(title)}${icon("Right")}</a>` : esc(title)}</h2>
      <span class="arrows"><button class="iconbtn sm" data-dir="-1" aria-label="Back">${icon("Left")}</button><button class="iconbtn sm" data-dir="1" aria-label="More">${icon("Right")}</button></span></div>
    <div class="scroller">${list.map(make).join("")}</div></section>`;
}
function wireShelves(root) {
  for (const s of $$(".shelf", root)) {
    const c = $(".scroller", s), [l, r] = $$(".arrows button", s);
    const up = () => {
      l.disabled = c.scrollLeft < 4; r.disabled = c.scrollLeft + c.clientWidth > c.scrollWidth - 4;
      s.classList.toggle("fits", l.disabled && r.disabled);
    };
    c.addEventListener("scroll", up, { passive: true }); requestAnimationFrame(up);
    l.onclick = () => c.scrollBy({ left: -c.clientWidth * .85, behavior: "smooth" });
    r.onclick = () => c.scrollBy({ left: c.clientWidth * .85, behavior: "smooth" });
  }
}
// a title's name: its logo, or the name set large
const titleMark = (logo, name) => logo ? `<h1 class="logo"><img src="${img(logo, "w500")}" alt="${esc(name)}"></h1>` : `<h1 class="display">${esc(name)}</h1>`;
// how far along, as a thin bar and the time left
const leftLine = it => begun(it) ? `<span class="leftline fig">${bar(progress(it))}${esc(leftText(durMs(it) - pos(it)))}</span>` : "";

// Continue watching and the featured title play straight away, when this browser has something to play
document.addEventListener("click", async e => {
  const b = e.target.closest("[data-open]");
  if (!b) return;
  const id = b.dataset.open;
  if (playsMap?.ready?.[id]) { location.hash = `#/play/${id}`; return; }
  const key = route.key;
  const [d, st] = await Promise.all([api(`/api/v1/item/${id}`), webAPI(`/api/v1/web/${id}`)]);
  if (route.key !== key) return;
  const it = d.item;
  if (!it) return;
  if (st.state === "ready" || st.state === "wait") { location.hash = `#/play/${id}`; return; }
  location.hash = `#/title/${it.show_id || id}`;
});

// ---------- Home ----------
// One title across the top (what you were watching, or the newest), then rows: the rest of Continue
// watching, Recently added (with what's still downloading), and every film and show, A to Z.
let homeJson = "", homeT;
async function home(refresh) {
  if (!refresh && !homeJson) loadingPage();
  const [h] = await Promise.all([api("/api/v1/home"), plays()]);
  if (h.error) { if (!homeJson) errorPage(() => home()); return; }
  const text = JSON.stringify(h);
  if (refresh && text === homeJson) return;
  if (route.key !== "home") return;
  homeJson = text;
  const shows = h.shows || [], movies = h.movies || [], cont = h.continue || [], recent = h.recent || [];
  const dls = (h.downloading || []).map(d => ({ dl: d }));
  const f = cont[0] || recent[0];
  const az = list => [...list].sort((a, b) => displayTitle(a).localeCompare(displayTitle(b)));
  const empty = !movies.length && !shows.length && !dls.length;
  const html = empty ? `<div class="centre"><h2 class="h2">Nothing here yet</h2>
      <p class="t2 measure">${isAdmin() ? "Paste a link to a film or an episode in Downloads. It lands here, named and sorted." : `When films and shows are added to ${esc(serverName)}, they show up here.`}</p>
      ${isAdmin() ? `<a class="btn primary" href="#/downloads">${icon("Add")}Add a link</a>` : ""}</div>`
    : `${f ? feature(f, f === cont[0]) : ""}<div class="shelves">
      ${shelf("Continue watching", cont.slice(f === cont[0] ? 1 : 0), wcard)}
      ${shelf("Recently added", [...dls, ...recent].slice(0, 24), x => x.dl ? dlCard(x.dl) : poster(x))}
      ${shelf("Films", az(movies), poster, "#/films")}
      ${shelf("Shows", az(shows), poster, "#/shows")}</div>`;
  if (refresh) {
    const keep = $$(".scroller", page()).map(c => c.scrollLeft);
    page().innerHTML = html; wireShelves(page());
    $$(".scroller", page()).forEach((c, i) => c.scrollLeft = keep[i] || 0);
  } else show(html, "home", { hero: !!f?.meta?.backdrop });
}
function feature(it, cont) {
  const ep = it.type === "episode";
  const pic = it.meta?.backdrop;
  const facts = [displayYear(it) && !ep ? displayYear(it) : "", ...(it.meta?.genres || []).slice(0, 2), !ep && it.meta?.runtime ? dur(it.meta.runtime * 60) : ""];
  return `<section class="feature ${pic ? "" : "bare"}"><div class="feature-art">${pic ? `<img src="${img(pic, bigPic())}" alt="" ${fadeIn}>` : ""}</div>
    <div class="feature-body">
      <div class="eyebrow">${cont ? "Continue watching" : "New"}</div>
      ${titleMark(it.meta?.logo, showTitle(it))}
      <div class="facts">${ep ? `<span>${esc(epWords(it))}</span>` : `<span class="dots fig">${dots(facts)}</span>${marks(it.info)}`}</div>
      ${it.meta?.overview ? `<p class="story clamp2">${esc(it.meta.overview)}</p>` : ""}
      <div class="actions"><button class="btn primary lg" data-open="${it.id}">${icon("Play")}${begun(it) ? "Resume" : "Play"}</button>
        <a class="btn glass lg" href="#/title/${it.show_id || it.id}">Details</a>${leftLine(it)}</div>
    </div></section>`;
}

// ---------- Films, Shows ----------
// Every film or show in a grid: newest first, by name or by year, and a filter for what's left to watch.
const SORTS = [["added", "Newest first"], ["name", "A–Z"], ["year", "Year"]];
async function browse(kind) {
  const key = route.key;
  loadingPage();
  const [r] = await Promise.all([api(`/api/v1/${kind === "films" ? "movies" : "shows"}`), plays()]);
  if (route.key !== key) return;
  if (r.error) { errorPage(() => browse(kind)); return; }
  const all = r.items || [];
  let sort = store.get(`sort-${kind}`) || "added", filter = "all";
  const FILTERS = [["all", "All"], ["new", "Unwatched"], ["going", kind === "films" ? "In progress" : "Started"]];
  const keep = it => filter === "all" ? true
    : kind === "films" ? (filter === "new" ? !it.watch?.watched && !pos(it) : resumable(it))
    : (filter === "new" ? it.unseen === it.count || !it.count : it.unseen > 0 && it.unseen < it.count);
  const order = (a, b) => sort === "name" ? displayTitle(a).localeCompare(displayTitle(b)) : sort === "year" ? (displayYear(b) - displayYear(a)) || displayTitle(a).localeCompare(displayTitle(b)) : b.added - a.added;
  const draw = () => {
    const list = all.filter(keep).sort(order);
    $("#grid").innerHTML = list.length ? list.map(poster).join("") : `<p class="t2 gridempty">${filter === "all" ? `No ${kind} yet.` : "Nothing here."}</p>`;
    $("#count").textContent = list.length;
    for (const b of $$("#filter button")) b.classList.toggle("on", b.dataset.v === filter);
  };
  show(pageHead(kind === "films" ? "Films" : "Shows", `<span class="count fig" id="count"></span>`,
    `<div class="seg" id="filter">${FILTERS.map(([v, l]) => `<button data-v="${v}">${l}</button>`).join("")}</div>
     <label class="select">${icon("ExpandMore")}<select id="sort" aria-label="Sort">${SORTS.map(([v, l]) => `<option value="${v}" ${v === sort ? "selected" : ""}>${l}</option>`).join("")}</select></label>`)
    + `<div class="grid" id="grid"></div>`, "browse");
  for (const b of $$("#filter button")) b.onclick = () => { filter = b.dataset.v; draw(); };
  $("#sort").onchange = e => { sort = e.target.value; store.set(`sort-${kind}`, sort); draw(); };
  draw();
}

// ---------- Search ----------
// Names and cast, as you type. With nothing typed, everything, A to Z.
let searchT;
async function search(q0) {
  const key = route.key;
  show(`<div class="searchhead"><label class="searchbox">${icon("Find")}<input id="q" type="search" placeholder="Films, shows and cast" autocomplete="off" spellcheck="false" value="${esc(q0)}" aria-label="Search"></label></div>
    <div id="results"></div>`, "search");
  const q = $("#q");
  if (!matchMedia("(pointer:coarse)").matches || !q0) q.focus();
  q.setSelectionRange?.(q0.length, q0.length);
  const run = async () => {
    const t = q.value.trim();
    history.replaceState(null, "", t ? `#/search/${encodeURIComponent(t)}` : "#/search");
    const [r] = await Promise.all([t ? api(`/api/v1/search?q=${encodeURIComponent(t)}`) : api("/api/v1/home"), plays()]);
    if (route.key !== key || q.value.trim() !== t) return;
    const items = t ? r.items || [] : [...(r.movies || []), ...(r.shows || [])].sort((a, b) => displayTitle(a).localeCompare(displayTitle(b)));
    const films = items.filter(x => x.type === "movie"), shows = items.filter(x => x.type === "show");
    const part = (name, list) => list.length ? `<section class="block"><div class="block-head"><h2 class="h2">${name}</h2><span class="count fig">${list.length}</span></div><div class="grid">${list.map(poster).join("")}</div></section>` : "";
    $("#results").innerHTML = r.error ? `<p class="t2 gridempty">${esc(r.error)}</p>`
      : !items.length ? `<div class="centre short"><h2 class="h2">No results for “${esc(t)}”</h2><p class="t2">Try a different spelling, or an actor's name.</p></div>`
      : t ? part("Films", films) + part("Shows", shows) : part("Everything", items);
  };
  q.oninput = () => { clearTimeout(searchT); searchT = setTimeout(run, 140); };
  run();
}

// ---------- a title ----------
// The picture, the name, what it is, and the one thing to do (Play, carrying where you were). Then a show's
// episodes, and Details: who made it, the file and where it plays. An admin manages the file from there.
const QUALITY = { "4K": "4K Ultra HD", "1080p": "Full HD", "720p": "HD" };
const codecName = v => v.includes("Main 10") ? v.split(" Main")[0] + " 10-bit" : (v.includes(" Main") || v.includes(" High")) ? v.split(" ")[0] : v;
function audioLine(t) {
  const [fmt, lang] = t.split(" · ");
  const f = fmt.replace("DD+", "Dolby Digital+").replace("DD ", "Dolby Digital ").replace("stereo", "Stereo").replace("mono", "Mono");
  return lang ? `${lang} · ${f}` : f;
}

async function title(id) {
  const key = route.key;
  loadingPage();
  const [d, web] = await Promise.all([api(`/api/v1/item/${id}`), webAPI("/api/v1/web")]);
  if (route.key !== key) return;
  if (!web.error) { playsMap = { ready: web.ready || {}, blocked: web.blocked || {} }; playsAt = Date.now(); }
  if (d.error) { d.offline ? errorPage(() => title(id)) : show(`<div class="centre"><h2 class="h2">Not in the library</h2><p class="t2">It may have been renamed or deleted.</p><a class="btn" href="#/">Home</a></div>`); return; }
  const main = d.item, isShow = main.type === "show";
  const up = d.up_next, target = isShow || main.type === "season" ? up : main;
  const ready = playsMap.ready, blocked = playsMap.blocked;
  const seasons = main.seasons || [];
  let season = Math.max(0, seasons.findIndex(s => up && (s.episodes || []).some(e => e.id === up.id)));
  const allWatched = () => isShow ? !main.unseen : main.watch?.watched;

  const buttons = () => {
    const can = target && ready[target.id], res = begun(target), seen = allWatched();
    return `<button class="btn primary lg" id="pPlay" ${can ? "" : "disabled"}>${icon("Play")}${!can ? "Can't play here" : res ? "Resume" : "Play"}${isShow && can ? `<span class="btn-sub">${esc(epShort(target))}</span>` : ""}</button>
      ${res && can ? `<button class="btn glass lg" id="pOver">${icon("Replay")}Start over</button>` : ""}
      <button class="btn glass lg round ${seen ? "lit" : ""}" id="pSeen" aria-pressed="${!!seen}" title="${seen ? "Watched. Click to mark unwatched" : "Mark watched"}" aria-label="${seen ? "Mark unwatched" : "Mark watched"}">${icon("Check")}</button>
      ${can ? leftLine(target) : ""}`;
  };
  const head = [displayYear(main) || "", ...(main.meta?.genres || []).slice(0, 3),
    !isShow && durMs(main) ? dur(durMs(main) / 1000) : "", isShow && seasons.length ? plural(seasons.length, "season") : "", main.meta?.cert];
  const pic = main.meta?.backdrop;

  // a show's episodes: the seasons as tabs, the season's episodes in a list down the page
  const episodes = () => {
    const s = seasons[season]; if (!s) return "";
    const tabs = seasons.length > 1 ? `<div class="seg seasons" role="tablist">${seasons.map((x, i) => `<button role="tab" aria-selected="${i === season}" class="${i === season ? "on" : ""}" data-season="${i}">${esc(x.title)}</button>`).join("")}</div>`
      : `<span class="t2">${esc(s.title)}</span>`;
    return `<div class="block-head"><h2 class="h2">Episodes</h2>${tabs}</div><ol class="eps">${(s.episodes || []).map(e => {
      const part = !e.watch?.watched && resumable(e), next = up && e.id === up.id, can = ready[e.id];
      const still = e.meta?.still || e.meta?.backdrop;
      const sub = [durMs(e) ? mins(durMs(e)) : "", e.watch?.watched ? "Watched" : part ? leftText(durMs(e) - pos(e)) : "", !can && blocked[e.id] ? "Doesn't play here" : ""].filter(Boolean);
      return `<li><button class="ep ${e.watch?.watched ? "seen" : ""} ${can ? "" : "dim"}" data-ep="${e.id}">
        <span class="ep-art">${still ? `<img src="${img(still, "w500")}" alt="" loading="lazy" decoding="async" ${fadeIn}>` : ""}<span class="glyph">${icon("Play")}</span>${part ? bar(progress(e)) : ""}</span>
        <span class="ep-text"><span class="ep-top"><span class="ep-n fig">${e.episode}</span><span class="ep-name">${esc(named(e) ? e.title : `Episode ${e.episode}`)}</span>${next ? `<span class="tag accent">Up next</span>` : ""}</span>
          <span class="ep-sub fig">${e.watch?.watched ? icon("Check") : ""}${esc(sub.join(" · "))}</span>
          ${e.meta?.overview ? `<span class="ep-story clamp2">${esc(e.meta.overview)}</span>` : ""}</span></button></li>`;
    }).join("")}</ol>`;
  };

  // who made it on the left; the file and where it plays on the right
  const details = () => {
    const m = main.meta || {}, f = target || main, i = f.info || {};
    const made = (isShow ? m.creator : m.director) || [], cast = (m.cast || []).slice(0, 6).map(p => p.name);
    const released = m.date && !isNaN(new Date(m.date)) ? new Date(m.date).toLocaleDateString(undefined, { day: "numeric", month: "long", year: "numeric" }) : "";
    const kv = (k, v) => v ? `<div class="kv"><dt>${esc(k)}</dt><dd>${v}</dd></div>` : "";
    const list = a => a.map(esc).join(", ");
    const tracks = (i.tracks?.length ? i.tracks : i.audio ? [i.audio] : []).map(audioLine);
    const subs = [...new Set([...(i.subs || []).filter(s => s && s !== "Unknown"), ...(f.subs || []).map(s => s.label)])];
    const needsAAC = i.acodecs?.length && !i.acodecs.includes("aac");
    const people = kv(isShow ? "Created by" : made.length > 1 ? "Directors" : "Director", list(made.slice(0, 3))) + kv("Starring", list(cast)) + kv("Music", list((m.music || []).slice(0, 2)))
      + kv(isShow ? "First aired" : "Released", esc(released)) + kv(isShow ? "Network" : "Studio", esc(m.studio || "")) + (isShow && m.status ? kv("Status", esc(m.status.replace("Returning Series", "Still running"))) : "");
    const file = kv("Picture", esc([QUALITY[i.res] || i.res, i.vcodec ? codecName(i.vcodec) : "", i.hdr].filter(Boolean).join(" · ")))
      + kv("Audio", tracks.slice(0, 3).map(esc).join("<br>") + (tracks.length > 3 ? `<br><span class="t3">and ${tracks.length - 3} more</span>` : ""))
      + kv("Subtitles", esc(subs.length > 6 ? `${subs.slice(0, 5).join(", ")} and ${subs.length - 5} more` : subs.join(", ")))
      + kv("Size", esc([f.size > 0 ? bytes(f.size) : "", i.mbps > 0 ? `${i.mbps.toFixed(1)} Mb/s` : ""].filter(Boolean).join(" · ")))
      + `<div class="kv"><dt>Plays on</dt><dd id="playsOn"><span class="t3">Checking…</span></dd></div>`
      + (needsAAC ? `<p class="warnline">${icon("Warn")}<span>No Stereo AAC track, so phones and some browsers play it silent.${isAdmin() ? ` <a href="#/files/${f.id}/standardize">Standardize</a>` : ""}</span></p>` : "");
    if (!people && !i.res && !tracks.length) return "";
    const manage = isAdmin() ? `<a class="btn sm" href="#/files/${isShow ? main.id : f.id}">${isShow ? "Manage files" : "Manage file"}</a>` : "";
    return `<section class="block details"><div class="block-head"><h2 class="h2">Details</h2><span class="grow"></span>${manage}</div>
      <div class="details-cols">${people ? `<dl>${people}</dl>` : ""}<dl>${isShow && f.id ? `<div class="kv"><dt>File</dt><dd>${esc(epShort(f))}</dd></div>` : ""}${file}</dl></div></section>`;
  };

  show(`<div class="tpage">
    <section class="stage ${pic ? "" : "bare"}"><div class="stage-art">${pic ? `<img src="${img(pic, bigPic())}" alt="" ${fadeIn}>` : ""}</div>
      <div class="stage-body">
        ${titleMark(main.meta?.logo, displayTitle(main))}
        <div class="facts"><span class="dots fig">${dots(head)}</span>${marks((target || main).info)}</div>
        ${main.meta?.overview ? `<p class="story clamp3" id="pStory" title="Show all">${esc(main.meta.overview)}</p>` : ""}
        <div class="actions" id="btns">${buttons()}</div>
        ${target && !ready[target.id] ? `<p class="whynot">${icon("No")}<span>This browser can't show ${esc(blocked[target.id] || "this picture")}.${isAdmin() ? " A Light copy would play here." : ""}</span></p>` : ""}
      </div></section>
    ${isShow ? `<section class="block" id="eps">${episodes()}</section>` : ""}
    ${details()}</div>`, "titlepage", { hero: !!pic });

  const wireEps = () => {
    for (const b of $$("[data-season]")) b.onclick = () => { season = +b.dataset.season; $("#eps").innerHTML = episodes(); wireEps(); };
    for (const c of $$("[data-ep]")) c.onclick = () => ready[c.dataset.ep] ? location.hash = `#/play/${c.dataset.ep}` : note(`This browser can't show ${blocked[c.dataset.ep] || "this episode's picture"}`, true);
  };
  const wireButtons = () => {
    const at = (s, fn) => { const el = $(s); if (el) el.onclick = fn; };
    at("#pPlay", () => { location.hash = `#/play/${target.id}`; });
    at("#pOver", () => { location.hash = `#/play/${target.id}/start`; });
    at("#pSeen", async () => {
      const r = await api("/api/v1/watched", { id: main.id, watched: !allWatched() });
      if (route.key !== key) return;
      if (r.error) { note(r.error, true); return; }
      if (isShow) { title(id); return; }
      const x = await api(`/api/v1/item/${id}`);
      if (route.key !== key) return;
      if (x.item) { Object.assign(main, x.item); $("#btns").innerHTML = buttons(); wireButtons(); }
    });
  };
  wireEps(); wireButtons();
  const st = $("#pStory"); if (st) st.onclick = () => st.classList.toggle("clamp3");
  // where it plays arrives a moment after the page
  const f = target || main;
  if (f?.id && (f.type === "movie" || f.type === "episode")) {
    const on = (await webAPI(`/api/v1/web/${f.id}`)).on, box = $("#playsOn");
    if (route.key !== key || !box) return;
    box.innerHTML = on ? playsLine(on, true) : `<span class="t3">Unknown</span>`;
  }
}

// Back to where you came from
function goBack() { if (history.length > 1) history.back(); else location.hash = "#/"; }

// ---------- Settings ----------
// One page with four tabs for an admin: Library (storage and every file), Devices, Server and Appearance.
// A device that only watches sees Appearance alone.
const TABS = [["library", "Library"], ["devices", "Devices"], ["server", "Server"], ["appearance", "Appearance"]];
function settings(tab) {
  const admin = isAdmin();
  if (!admin) tab = "appearance";
  else if (!TABS.some(([k]) => k === tab)) tab = "library";
  const same = page().dataset.view === "settings";
  show(`<div class="wrap">${pageHead("Settings")}
      ${admin ? `<nav class="tabs" aria-label="Settings">${TABS.map(([k, l]) => `<a href="#/settings/${k}" class="${k === tab ? "on" : ""}" ${k === tab ? `aria-current="page"` : ""}>${l}</a>`).join("")}</nav>` : ""}
      <div id="pane"></div>
      <p class="fine">Film and show information from TMDB. This app is not endorsed or certified by TMDB.${serverVersion ? ` · Media Core ${esc(serverVersion)}` : ""}</p></div>`, "settings", { still: same });
  page().dataset.view = "settings";
  const pane = $("#pane");
  if (tab === "library") Manager.libraryTab(pane);
  else if (tab === "server") Manager.serverTab(pane);
  else if (tab === "devices") devicesTab(pane);
  else appearanceTab(pane);
}
function appearanceTab(pane) {
  const cur = ACCENTS[store.get("accent")] ? store.get("accent") : "Blue";
  pane.innerHTML = `<section class="group"><h2 class="grouph">Accent colour</h2>
      <div class="line"><div class="line-t"><b>Play buttons and progress bars</b><small>Only in this browser</small></div>
        <div class="swatches" id="accent" role="radiogroup">${Object.keys(ACCENTS).map(n => `<button role="radio" aria-checked="${n === cur}" class="${n === cur ? "on" : ""}" data-a="${n}" title="${n}"><i style="background:${ACCENTS[n][0]}"></i><span>${n}</span></button>`).join("")}</div></div></section>
    <section class="group"><h2 class="grouph">This browser</h2>
      <div class="line"><span class="devic">${icon("Desktop")}</span><div class="line-t"><b>${esc(me?.name || "This browser")}</b><small>${isAdmin() ? "Can watch and manage" : "Can watch"} · paired with ${esc(serverName)}</small></div></div></section>`;
  for (const b of $$("#accent button")) b.onclick = () => {
    store.set("accent", b.dataset.a); applyAccent(b.dataset.a);
    $$("#accent button").forEach(x => { x.classList.toggle("on", x === b); x.setAttribute("aria-checked", x === b); });
  };
}

// ---------- devices ----------
// Every device has its own key. A browser gets one by setting the server up (the installer's setup code)
// or by pairing: it shows a code, and someone approves it on a device that's signed in (or on the server).
const kindName = k => ({ tv: "TV", phone: "Phone", web: "Browser", cli: "Command line" }[k] || "Device");
const kindIcon = k => ({ tv: "Tv", phone: "Phone", web: "Desktop", cli: "Console" }[k] || "Devices");
function seen(sec) {
  const d = Date.now() / 1000 - sec;
  return d < 120 ? "Active now" : d < 3600 ? `Seen ${Math.round(d / 60)} min ago` : d < 86400 ? `Seen ${Math.round(d / 3600)} h ago` : `Seen ${plural(Math.round(d / 86400), "day")} ago`;
}
// Waiting devices first (they need an answer), then a box for a code, then everyone with a key
async function devicesTab(pane) {
  const key = route.key;
  pane.innerHTML = `<div class="empty"><div class="spin"></div></div>`;
  const r = await api("/api/devices");
  if (route.key !== key) return;
  if (r.error) { pane.innerHTML = `<div class="empty"><b>${esc(r.error)}</b></div>`; return; }
  const line = d => `<div class="line"><span class="devic">${icon(kindIcon(d.kind))}</span>
      <div class="line-t"><b>${esc(d.name)}${d.this ? `<span class="tag">This browser</span>` : ""}</b><small>${esc(kindName(d.kind))} · ${d.role === "admin" ? "Watch and manage" : "Watch"} · ${esc(seen(d.seen))}</small></div>
      ${d.kind === "cli" || d.this ? "" : `<button class="btn sm ghost danger" data-revoke="${esc(d.id)}" data-name="${esc(d.name)}">Remove</button>`}</div>`;
  pane.innerHTML = `${r.waiting.length ? `<section class="group"><h2 class="grouph">Waiting for you</h2>${r.waiting.map(w => `<div class="line"><span class="devic">${icon(kindIcon(w.kind))}</span>
        <div class="line-t"><b>${esc(w.name)}</b><small>${esc(kindName(w.kind))} · code ${esc(w.code)}</small></div><a class="btn sm primary" href="#/pair/${esc(w.code.replace("-", ""))}">Review</a></div>`).join("")}</section>` : ""}
    <section class="group"><h2 class="grouph">Add a device</h2>
      <form class="line" id="add"><div class="line-t"><b>Enter the code it shows</b><small>Open Media Core on the TV, phone or browser. It shows a code for ten minutes.</small></div>
        <span class="inline"><input class="field code sm" id="code" autocapitalize="characters" spellcheck="false" placeholder="ABC-DEF" aria-label="Code" required><button class="btn" type="submit">Continue</button></span></form></section>
    <section class="group"><h2 class="grouph">Paired<span class="count fig">${r.devices.length}</span></h2>${r.devices.map(line).join("")}</section>`;
  $("#add").onsubmit = e => { e.preventDefault(); location.hash = `#/pair/${encodeURIComponent($("#code").value.replace(/[^a-z0-9]/gi, ""))}`; };
  for (const b of $$("[data-revoke]")) b.onclick = async () => {
    if ((await ask({ title: `Remove ${b.dataset.name}?`, text: "It will need a new code to come back.", buttons: [{ label: "Keep", value: "" }, { label: "Remove", value: "go", cls: "danger" }] })).value !== "go") return;
    const x = await api(`/api/devices/${b.dataset.revoke}/revoke`, {});
    if (x.ok) { note(`Removed ${b.dataset.name}`); devicesTab(pane); } else note(x.error, true);
  };
}

// setup and pairing: a single column in the middle of an otherwise empty window
function keyPage(inner) {
  show(`<div class="keypage"><div class="keybox"><img class="keymark" src="/wordmark.svg" alt="Media Core" width="132" height="50">${inner}</div></div>`, "bareview");
}
// the first visit: the setup code turns this browser into the server's first admin
async function setupPage() {
  const st = await api("/api/setup/state");
  if (st.claimed) { location.replace("#/join"); return; }
  keyPage(`<h1 class="h1">Set up ${esc(st.name || serverName)}</h1>
    <p class="t2">Enter the setup code the installer showed. To make a new one, run <code>media-core-engine setup-code</code> on the server.</p>
    <form id="claim" class="keyform">
      <input class="field code" id="code" autocomplete="one-time-code" autocapitalize="characters" spellcheck="false" placeholder="XXXX-XXXX" aria-label="Setup code" required>
      <label class="fl"><span>This browser's name</span><input class="field" id="name" value="${esc(browserLabel())}" maxlength="60"></label>
      <button class="btn primary lg wide" type="submit">Set up</button>
      <p class="keyerr" id="err" role="alert"></p></form>`);
  $("#code").focus();
  $("#claim").onsubmit = async e => {
    e.preventDefault();
    const r = await api("/api/setup/claim", { code: $("#code").value, name: $("#name").value });
    if (r.ok) { await boot(); location.replace("#/settings/server"); } else $("#err").textContent = r.error;
  };
}
// a browser without a key: show a code and wait for someone to approve it
async function joinPage() {
  const token = joinPage.run = {};
  const r = await api("/api/v1/pair/start", { kind: "web", name: browserLabel() });
  if (joinPage.run !== token) return;
  if (r.error) {
    keyPage(`<h1 class="h1">Can't pair right now</h1><p class="t2">${esc(r.error)}</p><button class="btn" id="again">${icon("Refresh")}Try again</button>`);
    $("#again").onclick = () => joinPage();
    return;
  }
  keyPage(`<h1 class="h1">Pair this browser</h1>
    <p class="t2">On a device that's signed in to ${esc(serverName)}, open Settings › Devices and enter this code.</p>
    <div class="paircode fig" aria-label="Code ${esc(r.code.split("").join(" "))}">${esc(r.code).split("").map(ch => ch === "-" ? `<i></i>` : `<span>${ch}</span>`).join("")}</div>
    <p class="waiting"><span class="pulse"></span>Waiting for approval</p>
    <p class="t3 small">Or on the server: <code>media-core-engine devices approve ${esc(r.code)}</code></p>
    <p class="keyerr" id="err" role="status"></p>`);
  const end = Date.now() + r.expires_in * 1000;
  while (joinPage.run === token && location.hash.startsWith("#/join")) {
    await new Promise(ok => setTimeout(ok, (r.interval || 2) * 1000));
    if (joinPage.run !== token || !location.hash.startsWith("#/join")) return;
    const p = await api("/api/v1/pair/poll", { poll: r.poll });
    if (p.state === "approved") { await boot(); location.replace("#/"); return; }
    if (p.state === "denied") { $("#err").textContent = "Not allowed. Ask whoever runs the server."; $(".waiting")?.remove(); return; }
    if (p.state === "expired" || Date.now() > end) { joinPage(); return; }
  }
}
// an admin approves a waiting device: a TV showing a code, a phone, another browser
async function approvePage(code) {
  if (!isAdmin()) { location.replace("#/"); return; }
  const key = route.key;
  const r = await api(`/api/pair/${encodeURIComponent(code)}`);
  if (route.key !== key) return;
  if (r.error) {
    show(`<div class="centre"><h2 class="h2">No device is waiting with ${esc(code)}</h2>
      <p class="t2 measure">Codes last 10 minutes. Check the code on the device, or ask it for a new one.</p><a class="btn" href="#/settings/devices">Devices</a></div>`);
    return;
  }
  show(`<div class="wrap narrow"><div class="approve-head"><span class="devic big">${icon(kindIcon(r.kind))}</span>
      <div><div class="eyebrow">${esc(kindName(r.kind))} · code ${esc(r.code)}</div><h1 class="h1">Let ${esc(r.name)} use ${esc(serverName)}?</h1></div></div>
    <form id="ok"><section class="group">
      <label class="line"><div class="line-t"><b>Name</b><small>How it shows in Devices</small></div><input class="field" id="name" value="${esc(r.name)}" maxlength="60"></label>
      <div class="line"><div class="line-t"><b>Access</b><small>Managing means adding downloads, deleting files and letting other devices in</small></div>
        <div class="seg" role="radiogroup" id="role"><button type="button" role="radio" aria-checked="true" class="on" data-r="player">Watch</button><button type="button" role="radio" aria-checked="false" data-r="admin">Watch and manage</button></div></div>
      <div class="savebar"><span class="keyerr" id="err" role="alert"></span><button class="btn" type="button" id="deny">Don't allow</button><button class="btn primary" type="submit">Allow</button></div></section></form></div>`, "settings");
  let role = "player";
  for (const b of $$("#role button")) b.onclick = () => { role = b.dataset.r; $$("#role button").forEach(x => { x.classList.toggle("on", x === b); x.setAttribute("aria-checked", x === b); }); };
  $("#ok").onsubmit = async e => {
    e.preventDefault();
    const a = await api("/api/pair/approve", { code, name: $("#name").value, role });
    if (a.ok) { note(`${a.name} is paired`); location.replace("#/settings/devices"); } else $("#err").textContent = a.error;
  };
  $("#deny").onclick = async () => { await api("/api/pair/deny", { code }); location.replace("#/settings/devices"); };
}

// a question in the middle of the window: ask({title, text, html, input, buttons:[{label, value, cls}]}) -> {value, input}
function ask({ title, text = "", html = "", input = false, buttons }) {
  return new Promise(res => {
    const scrim = document.createElement("div"); scrim.className = "scrim";
    const d = document.createElement("div"); d.className = "dialog"; d.setAttribute("role", "dialog"); d.setAttribute("aria-modal", "true");
    d.innerHTML = `<h2 class="h2">${esc(title)}</h2>${text ? `<p class="t2">${esc(text)}</p>` : ""}${html}
      ${input ? `<input class="field" type="text" inputmode="url" placeholder="https://…" autocomplete="off" autocapitalize="off" spellcheck="false">` : ""}
      <div class="dialog-btns">${buttons.map((b, i) => `<button class="btn ${b.cls === "danger" ? "dangerfill" : i === buttons.length - 1 ? "primary" : ""}" data-i="${i}">${esc(b.label)}</button>`).join("")}</div>`;
    document.body.append(scrim, d);
    const inp = $("input", d);
    const leave = () => done("");
    const done = value => { scrim.remove(); d.remove(); removeEventListener("keydown", key, true); removeEventListener("hashchange", leave); res({ value, input: inp ? inp.value.trim() : "" }); };
    addEventListener("hashchange", leave);
    const key = e => {
      if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); done(""); }
      if (e.key === "Enter" && inp && document.activeElement === inp) { e.preventDefault(); done(buttons[buttons.length - 1].value); }
    };
    addEventListener("keydown", key, true);
    scrim.onclick = () => done("");
    d.onclick = e => { const b = e.target.closest("[data-i]"); if (b) done(buttons[+b.dataset.i].value); };
    (inp || $(`[data-i="${buttons.length - 1}"]`, d)).focus();
  });
}

// who this browser is; then the page. Live download updates only for an admin.
async function boot() {
  const r = await api("/api/v1/me");
  if (r.offline) { errorPage(() => boot().then(ok => ok && route())); return false; }
  if (r.error) return false; // needKey already moved to setup or join
  me = r;
  drawTop();
  if (isAdmin()) Manager.connect();
  return true;
}

// ---------- the keyboard and the clipboard ----------
document.addEventListener("keydown", e => {
  if ($("#player") || $(".scrim")) return;
  const typing = e.target.closest?.("input, textarea, select, [contenteditable]");
  if (e.key === "/" && !typing && !e.metaKey && !e.ctrlKey) { e.preventDefault(); if (route.key === "search") $("#q")?.focus(); else location.hash = "#/search"; }
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") { e.preventDefault(); location.hash = "#/search"; }
  if (e.key === "Escape" && !typing && document.body.classList.contains("detail")) { e.preventDefault(); goBack(); }
});
// a link pasted anywhere (not into a box) is checked in Downloads, ready to add
document.addEventListener("paste", e => {
  if (!isAdmin() || $("#player") || e.target.closest?.("input, textarea, [contenteditable]")) return;
  const text = e.clipboardData?.getData("text") || "";
  if (!/https?:\/\//.test(text)) return;
  e.preventDefault();
  Manager.addLinks(text);
});

// ---------- where we are ----------
const scrolls = {};
let current = "";
function route() {
  const h = location.hash || "#/";
  const parts = h.slice(2).split("/");
  scrolls[current] = scrollY;
  const leavingPlayer = route.key === "play" && parts[0] !== "play";
  if (leavingPlayer) Player.close();
  clearInterval(homeT);
  if (parts[0] === "play") {
    route.key = "play";
    Player.open(parts[1], { fromStart: parts[2] === "start" });
    return;
  }
  current = h;
  if (leavingPlayer && page().innerHTML) homeJson = "";
  const k = parts[0];
  if (k !== "settings") delete page().dataset.view;
  const admin = fn => isAdmin() ? fn() : location.replace("#/");
  // which place in the bar is lit, and whether the page is one you came into (a Back button, Escape)
  setNav({ "": "home", title: "", pair: "settings", files: "settings" }[k] ?? k, ["title", "files", "pair"].includes(k));
  switch (k) {
    case "": route.key = "home"; homeJson = ""; home(); homeT = setInterval(() => document.visibilityState === "visible" && home(true), 60000); break;
    case "films": case "shows": route.key = k; browse(k); break;
    case "search": route.key = "search"; search(decodeURIComponent(parts[1] || "")); break;
    case "title": route.key = "title" + parts[1]; title(parts[1]); break;
    case "downloads": route.key = "downloads"; admin(() => Manager.downloads()); break;
    case "files": route.key = "files" + parts.slice(1).join("/"); admin(() => parts[2] === "standardize" ? Manager.standardizePage(parts[1]) : Manager.filePage(parts[1])); break;
    case "settings": route.key = "settings/" + (parts[1] || ""); settings(parts[1]); break;
    case "setup": route.key = "setup"; if (me && !me.open) location.replace("#/"); else setupPage(); break;
    case "join": route.key = "join"; if (me && !me.open) location.replace("#/"); else joinPage(); break;
    case "pair": route.key = "pair" + parts[1]; approvePage(parts[1] || ""); break;
    // older addresses: the sidebar's places, Manager's tabs, the Server page, the bookmarklet's Add
    case "library": case "devices": location.replace(`#/settings/${k}`); return;
    case "system": case "server": location.replace("#/settings/server"); return;
    case "manager": location.replace({ library: "#/settings/library", system: "#/settings/server" }[parts[1]] || "#/downloads"); return;
    case "add": location.replace("#/downloads"); return;
    case "more": location.replace("#/settings"); return;
    default: location.hash = "#/";
  }
  requestAnimationFrame(() => scrollTo(0, scrolls[h] || 0));
}
route.key = "";
addEventListener("hashchange", route);
// unlock the player's video on any click or Enter, so Safari lets it start once it has loaded (player.js, prime)
addEventListener("click", Player.prime, true);
addEventListener("keydown", e => { if (e.key === "Enter" || e.key === " ") Player.prime(); }, true);

// links arrive as ?url= / ?text= from the bookmarklet, share sheet or Android share target
const qs = new URLSearchParams(location.search);
const shared = [qs.get("url"), qs.get("text"), qs.get("title")].filter(Boolean).join(" ");
if (shared) { window.sharedLinks = shared; history.replaceState(null, "", "/#/downloads"); }
if ("serviceWorker" in navigator && window.isSecureContext) navigator.serviceWorker.register("/sw.js");
// the setup and pairing screens work before this browser has a key; everything else waits for one
drawTop();
if (/^#\/(setup|join)/.test(location.hash)) route(); else boot().then(ok => ok && route());
