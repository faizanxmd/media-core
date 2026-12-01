"use strict";
// The managing side, for admin devices. Four things, each in one place:
//   Downloads             paste a link, see what it is and what it costs before it downloads, then follow it
//   Settings › Library    the disk, and every title's files: biggest first, or the ones that need a Stereo AAC track
//   #/files/<id>          one title's files: where they play, what they are, and what can be done to them
//                         (Standardize audio and subtitles has its own page under it)
//   Settings › Server     health, the server's name, folder and TMDB key, download speed, the apps, the tools
// Shared words and pieces (bytes, dur, ago, plural, playsLine, ask, note…) live in app.js.
const Manager = (() => {
  const ACTIVE = ["downloading", "processing", "converting", "paused", "queued"];
  const LIVE = ["downloading", "processing", "converting"];
  const AUDIO = /\.(flac|mp3|m4a|aac|ogg|opus|wav|alac|aiff?)$/i;

  // ---------- words ----------
  const speed = bps => (bps / 1e6).toFixed(bps >= 1e7 ? 0 : 1) + " MB/s";
  const quality = m => !m ? "" : [m.res, m.hdr ? m.hdr.replace(/ \d.*$/, "") : ""].filter(Boolean).join(" ");
  const videoWord = m => !m?.vcodec ? "" : m.vcodec.replace(" Main 10", "") + (m.vbits >= 10 ? " 10-bit" : "");
  const box = m => (m?.container || "").toUpperCase();
  const probeLink = async url => api(`/api/probe?can=${await browserCan}`, { url });
  const spec = (k, v) => v ? `<div class="kv"><dt>${esc(k)}</dt><dd>${esc(v)}</dd></div>` : "";
  const mediaLine = (m, size) => [quality(m), videoWord(m), box(m), m?.audio || "", m?.dur ? dur(m.dur) : "", size != null ? bytes(size) : ""].filter(Boolean);
  const downloadTime = sizeB => sizeB && S?.settings ? dur(sizeB / (S.settings.avg_bps > 1e5 ? S.settings.avg_bps : 3.5e6)) : "";
  // standardizing, as the engine estimates it (estimateStdSec in standardize.go): bytes of copying a second,
  // each Stereo AAC copy half as much again; and the room it needs (stdNeedBytes)
  const stdRate = p => p?.std_bps > 0 ? p.std_bps : S?.settings?.avg_std_bps > 0 ? S.settings.avg_std_bps : 35e6;
  const stdSecs = (size, aac, rate) => Math.max(5, size * (1 + .5 * aac) / rate);
  const stdNeed = b => b + Math.min(Math.max(b / 10, 50 * 2 ** 20), 2 ** 30);
  const pill = (word, cls = "") => `<span class="pill ${cls}">${esc(word)}</span>`;
  const est = (k, v, sub = "", cls = "") => `<div class="est ${cls}"><div class="est-v fig">${esc(v)}</div><div class="est-k">${esc(k)}</div>${sub ? `<div class="est-s">${esc(sub)}</div>` : ""}</div>`;
  const warnBox = msg => `<div class="msg">${icon("Warn")}<span>${esc(msg)}</span></div>`;

  // ---------- live state ----------
  let S = null, online = false, es = null, pollT = 0, lastDone = null;
  let TITLES = null, SYS = null, LIB = null, TOOLS = null, CFG = null, sysT = 0, pending = null;
  let libPane = null, srvPane = null;
  const openJobs = new Set();
  const on = el => el && el.isConnected;

  function connect() {
    if (!window.EventSource) { poll(); return; }
    es?.close();
    es = new EventSource("/api/events");
    es.onmessage = e => { clearTimeout(pollT); pollT = 0; S = JSON.parse(e.data); online = true; changed(); };
    es.onerror = () => { online = false; changed(); };
  }
  async function poll() {
    const r = await api("/api/jobs");
    if (!r.error) { S = r; online = true; } else online = false;
    changed();
    clearTimeout(pollT);
    pollT = !window.EventSource || !es || es.readyState !== 1 ? setTimeout(poll, 3000) : 0;
  }
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible" && es && es.readyState === 2) connect();
  });

  function changed() {
    drawActivity();
    // a job finished: the files it touched changed
    const nDone = S ? S.jobs.filter(j => j.state === "done").length : 0;
    if (lastDone !== null && nDone !== lastDone && (route.key === "downloads" || on(libPane) || $("#filepage"))) loadTitles();
    lastDone = nDone;
    if (route.key === "downloads") drawDownloads();
    if (on(srvPane)) drawDlPrefs();
  }
  async function loadTitles() {
    const r = await webAPI("/api/manager/titles");
    if (!r.error) {
      TITLES = r.titles || [];
      if (on(libPane)) drawLibrary();
      if (route.key === "downloads") drawDownloads();
      const fp = $("#filepage"); if (fp) drawFile(fp.dataset.id, true);
    }
    return TITLES;
  }
  async function loadSystem() {
    const r = await api("/api/system");
    if (!r.error) { SYS = r; if (on(libPane)) drawStorage(); if (on(srvPane)) drawHealth(); }
  }

  // ---------- Downloads ----------
  // The box for links on top; what's checked under it; then what's going, then what's finished.
  function planTitle(p, fallback) {
    p = p || {};
    let t = fallback || "Download";
    if (p.kind === "movie" && p.title) t = p.title + (p.year ? ` (${p.year})` : "");
    else if (p.kind === "tv" && p.title) t = p.title + " · " + (p.episode !== "" && p.episode != null ? `S${pad2(p.season || 1)}E${pad2(p.episode)}` : `Season ${Number(p.season) || 1}`);
    else if (p.kind === "music") t = p.title || "Music";
    return t;
  }
  const jobName = j => planTitle(j.plan, (j.dest || "").split("/").pop() || j.filename);
  // one status word per job: what it's doing now, not what it did
  function jobStatus(j) {
    const ph = (j.phase || "").toLowerCase();
    switch (j.state) {
      case "queued": return ["Queued", "q"];
      case "paused": return ["Paused", "q"];
      case "downloading": return ["Downloading", "live"];
      case "converting": return [/standardiz/.test(ph) ? "Standardizing" : "Converting", "live"];
      case "processing":
        if (j.plan?.standardize && !j.started) return ["Queued", "q"]; // waiting its turn: the clock starts when the work does
        if (ph.startsWith("unpack")) return ["Unpacking", "live"];
        if (ph.startsWith("waiting")) return ["Waiting", "q"];
        if (ph.startsWith("check")) return ["Checking", "live"];
        if (ph.startsWith("placing")) return ["Placing", "live"];
        return ["Processing", "live"];
      case "done": return ["Done", "ok"];
      case "failed": return ["Failed", "bad"];
      default: return ["Cancelled", "q"];
    }
  }
  // after the status word: how much, how fast, how long; or when it finished and how long it took
  function jobLine(j) {
    const total = j.total_bytes || j.size, [word] = jobStatus(j), sub = [];
    if (j.state === "downloading") {
      sub.push(j.done_bytes ? `${bytes(j.done_bytes)} of ${bytes(total)}` : bytes(total));
      if (j.speed_bps) sub.push(speed(j.speed_bps));
      if (j.eta_s) sub.push(`${dur(j.eta_s)} left`);
    } else if (j.state === "queued" || j.state === "paused") {
      if (j.plan?.light && j.state === "queued") sub.push("Starts after the film");
      if (j.done_bytes) sub.push(`${bytes(j.done_bytes)} of ${bytes(total)}`);
      else if (total) sub.push(bytes(total));
      if (j.state === "queued" && total && !j.plan?.light) sub.push(`about ${downloadTime(total - (j.done_bytes || 0))} to download`);
    } else if (j.state === "processing" || j.state === "converting") {
      if (word === "Queued") {
        sub.push("Waits for the job before it");
        if (total) sub.push(`about ${dur(stdSecs(total, 1, stdRate()))}`); // a guess: most files that need it get one Stereo AAC copy
      } else {
        if (j.phase && !j.phase.toLowerCase().startsWith(word.toLowerCase())) sub.push(j.phase);
        if (j.eta_s) sub.push(`${dur(j.eta_s)} left`);
      }
    } else {
      sub.push(ago(j.finished || j.updated));
      if (j.state === "done" && j.started && j.finished > j.started) sub.push(`took ${dur(j.finished - j.started)}`);
      if (j.state === "done" && total) sub.push(bytes(total));
    }
    return sub.join(" · ");
  }
  function posterFor(j) {
    if (!TITLES) return "";
    const dest = j.plan?.light ? j.plan.into : j.dest || "";
    const t = TITLES.find(t => t.poster && dest && (dest === t.path || dest.startsWith(t.path + "/")));
    return t ? img(t.poster, "w185") : "";
  }
  function jobHTML(j) {
    const [word, cls] = jobStatus(j);
    const showBar = j.state === "downloading" || (["processing", "converting"].includes(j.state) && j.progress && word !== "Queued") || (["queued", "paused"].includes(j.state) && j.done_bytes);
    const b = (act, ic, label) => `<button class="iconbtn sm" data-act="${act}" title="${label}" aria-label="${label}">${icon(ic)}</button>`;
    const acts = [];
    if (j.state === "downloading") acts.push(b("pause", "Pause", "Pause"));
    if (j.state === "queued" && j.gid) acts.push(b("top", "Up", "Download next"));
    if (j.state === "paused") acts.push(b("resume", "Play", "Resume"));
    if (["failed", "cancelled"].includes(j.state)) { acts.push(b("retry", "Retry", "Try again")); if (j.url) acts.push(b("newlink", "Link", "Use a fresh link")); }
    acts.push(ACTIVE.includes(j.state) ? b("cancel", "Close", "Cancel") : b("remove", "Close", "Remove from the list"));
    const pic = posterFor(j), line = jobLine(j);
    const msg = j.state === "failed" && j.message ? warnBox(j.message.replace(/^Failed: /, "")) : "";
    const more = openJobs.has(j.id) ? `<div class="job-more"><dl class="kvs">${spec("File", j.filename || "")}${spec("Into", j.dest || "")}${spec("From", j.url || "")}</dl>${(j.log || []).length ? `<pre>${esc(j.log.join("\n"))}</pre>` : ""}</div>` : "";
    return `<div class="job-art">${pic ? `<img src="${esc(pic)}" alt="" loading="lazy">` : icon(j.plan?.kind === "music" ? "Music" : j.plan?.kind === "tv" ? "Tv" : "Film")}</div>
      <div class="job-main"><div class="job-top"><span class="job-name one">${esc(jobName(j))}</span>${j.plan?.light ? `<span class="tag">Light copy</span>` : ""}</div>
        <div class="job-sub one fig"><span class="st ${cls}">${word}</span>${line ? ` · ${esc(line)}` : ""}</div>${showBar ? `<span class="meter ${cls}"><i style="width:${j.progress || 0}%"></i></span>` : ""}</div>
      <div class="job-pct fig">${showBar ? `${j.progress || 0}%` : ""}</div>
      <div class="job-acts">${acts.join("")}</div>${msg}${more}`;
  }

  function downloads() {
    show(`<div class="wrap">${pageHead("Downloads")}
      <form class="paste" id="drop">${icon("Link", "paste-ic")}<textarea id="links" rows="1" placeholder="Paste a link" aria-label="Links to download" autocomplete="off" autocapitalize="off" spellcheck="false"></textarea><button class="btn primary" type="submit">Check</button></form>
      <div id="banner" class="banner" hidden></div>
      <section id="probes"></section>
      <section class="block" id="active"></section>
      <section class="block" id="hist"></section></div>`, "manage");
    const ta = $("#links"), drop = $("#drop");
    const grow = () => { ta.style.height = "auto"; ta.style.height = ta.scrollHeight + "px"; };
    ta.addEventListener("input", grow);
    ta.addEventListener("keydown", e => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); check(grow); } });
    ta.addEventListener("paste", () => setTimeout(() => { grow(); if (urlsIn(ta.value).length) check(grow); }, 0));
    drop.addEventListener("submit", e => { e.preventDefault(); check(grow); });
    drop.addEventListener("dragover", e => { e.preventDefault(); drop.classList.add("drag"); });
    drop.addEventListener("dragleave", () => drop.classList.remove("drag"));
    drop.addEventListener("drop", e => {
      e.preventDefault(); drop.classList.remove("drag");
      ta.value = e.dataTransfer.getData("text/uri-list") || e.dataTransfer.getData("text/plain"); grow(); check(grow);
    });
    $("#active").addEventListener("click", jobsClick);
    $("#hist").addEventListener("click", jobsClick);
    const text = pending ?? window.sharedLinks ?? "";
    pending = null; window.sharedLinks = "";
    if (text) { ta.value = text; grow(); check(grow); }
    else if (!matchMedia("(pointer:coarse)").matches) ta.focus();
    if (!TITLES) loadTitles();
    drawDownloads();
  }
  // a link from anywhere (a paste outside a box, a share): into Downloads and checked
  function addLinks(text) {
    if (route.key === "downloads" && $("#links")) {
      const ta = $("#links");
      if (text) { ta.value = text; ta.dispatchEvent(new Event("input")); $("#drop").requestSubmit(); } else ta.focus();
      return;
    }
    pending = text;
    location.hash = "#/downloads";
  }
  function drawDownloads() {
    const a = $("#active"), h = $("#hist"); if (!a) return;
    const ban = $("#banner"), low = S?.disk_total && S.disk_free < 20e9;
    ban.hidden = !S || S.aria2_ok && !low;
    ban.innerHTML = !S ? "" : `${icon("Warn")}<span>${!S.aria2_ok ? `The downloader (aria2) isn't answering. ${esc(serverLabel())} is restarting it, and downloads carry on by themselves.`
      : low ? `Only ${bytes(S.disk_free)} left on the library disk. <a href="#/settings/library">Settings › Library</a> shows what's taking the space.` : ""}</span>`;
    if (!S) { a.innerHTML = `<div class="empty">${online ? "" : `<div class="spin"></div>`}</div>`; return; }
    const act = S.jobs.filter(j => ACTIVE.includes(j.state));
    const rank = j => LIVE.includes(j.state) ? 0 : j.state === "paused" ? 1 : 2;
    const list = act.sort((x, y) => rank(x) - rank(y) || (x.state === "queued" ? x.queue_pos - y.queue_pos : x.created - y.created));
    const hist = S.jobs.filter(j => !ACTIVE.includes(j.state)).sort((x, y) => (y.finished || y.updated) - (x.finished || x.updated));
    const fill = (el, jobs) => {
      $(".empty", el)?.remove();
      let wrap = $(".jobs", el);
      if (!wrap) { wrap = document.createElement("div"); wrap.className = "jobs"; el.append(wrap); }
      const keep = new Set(jobs.map(j => j.id));
      for (const r of $$(".job", wrap)) if (!keep.has(r.dataset.id)) r.remove();
      let prev = null;
      for (const j of jobs) {
        let r = wrap.querySelector(`.job[data-id="${j.id}"]`);
        const html = jobHTML(j);
        if (!r) { r = document.createElement("article"); r.dataset.id = j.id; }
        r.className = `job ${jobStatus(j)[1]} ${openJobs.has(j.id) ? "open" : ""}`;
        if (r._html !== html) { r.innerHTML = html; r._html = html; }
        const want = prev ? prev.nextSibling : wrap.firstChild;
        if (r !== want) wrap.insertBefore(r, want);
        prev = r;
      }
    };
    const headA = `<div class="block-head"><h2 class="h2">In progress</h2><span class="count fig">${list.length || ""}</span>${S.speed_bps ? `<span class="grow"></span><span class="t2 fig">${speed(S.speed_bps)}</span>` : ""}</div>`;
    if (!$(".block-head", a)) a.insertAdjacentHTML("afterbegin", headA); else $(".block-head", a).outerHTML = headA;
    if (!list.length) { $(".jobs", a)?.remove(); if (!$(".empty", a)) a.insertAdjacentHTML("beforeend", `<div class="empty"><b>Nothing downloading</b><span>Paste a link above. It lands in the library, named and sorted.</span></div>`); }
    else fill(a, list);
    if (!hist.length) h.innerHTML = "";
    else {
      if (!$(".block-head", h)) h.innerHTML = `<div class="block-head"><h2 class="h2">Finished</h2><span class="grow"></span><button class="btn sm ghost" data-clear>Clear</button></div>`;
      fill(h, hist);
    }
  }
  async function jobsClick(e) {
    if (e.target.closest("[data-clear]")) { const r = await api("/api/clear", {}); note(r.error || `Cleared ${plural(r.removed || 0, "job")}`, !!r.error); return; }
    const row = e.target.closest(".job");
    if (!row || e.target.closest(".job-more")) return;
    const id = row.dataset.id, btn = e.target.closest("button[data-act]");
    if (!btn) { openJobs.has(id) ? openJobs.delete(id) : openJobs.add(id); drawDownloads(); return; }
    const j = S.jobs.find(x => x.id === id);
    let act = btn.dataset.act, body = {};
    if (act === "cancel") {
      const working = j.state === "processing" || j.state === "converting";
      const r = await ask({ title: "Cancel this?", text: working ? "This stops the work on it. Try again picks it up later." : "Keep what's downloaded to resume later, or delete it.", buttons: [
        { label: "Keep going", value: "" },
        ...(working ? [{ label: "Stop", value: "keep", cls: "danger" }] : [{ label: "Cancel, keep the part", value: "keep" }, { label: "Cancel and delete", value: "delete", cls: "danger" }])] });
      if (!r.value) return;
      body = { delete: r.value === "delete" };
    }
    if (act === "newlink") {
      const r = await ask({ title: "A fresh link to the same file", text: "It carries on where it stopped. The size has to match.", input: true,
        buttons: [{ label: "Back", value: "" }, { label: "Use this link", value: "ok" }] });
      if (!r.value || !r.input) return;
      act = "retry"; body = { url: r.input };
      note("Checking the new link…");
    }
    btn.disabled = true;
    const r = await api(`/api/jobs/${id}/${act}`, body);
    btn.disabled = false;
    if (r.error) note(r.error, true);
    if (!es || es.readyState !== 1) poll();
  }

  // ---------- checking links ----------
  // A checked link is a card: its name, what the file is, four figures (size, download, standardize, space),
  // where it plays, then three choices in rows (where it goes, its tracks, a Light copy) and one button.
  const urlsIn = text => [...new Set((text.match(/https?:\/\/[^\s<>"'`]+/g) || []).map(u => u.replace(/[.,;)\]>'"]+$/, "")))];
  async function check(grow) {
    const ta = $("#links"), urls = urlsIn(ta.value);
    if (!urls.length) { if (ta.value.trim()) note("There's no http(s) link in that", true); return; }
    ta.value = ""; grow(); ta.blur();
    const cards = urls.map(u => {
      const el = document.createElement("article"); el.className = "draft"; el.innerHTML = loadingHTML(u);
      $("#probes").append(el);
      return [u, el];
    });
    allBar();
    let i = 0;
    const worker = async () => { while (i < cards.length) { const [u, el] = cards[i++]; await probeInto(u, el); } };
    await Promise.all([worker(), worker(), worker()]);
  }
  const shortUrl = u => u.length > 96 ? u.slice(0, 96) + "…" : u;
  const loadingHTML = u => `<div class="draft-load"><div class="spin sm"></div><span class="one">Reading <span class="t3">${esc(shortUrl(u))}</span></span></div>`;
  async function probeInto(url, el) {
    const p = await probeLink(url);
    if (!el.isConnected) return;
    if (!p.ok) {
      el.classList.add("failed");
      el.innerHTML = `<div class="draft-head"><div class="draft-t"><h3 class="h3">That link didn't work</h3><div class="draft-src one">${esc(shortUrl(url))}</div></div><button class="iconbtn sm" data-x aria-label="Dismiss">${icon("Close")}</button></div>
        ${warnBox(p.error)}
        <div class="draft-foot"><button class="btn" data-again>${icon("Refresh")}Try again</button></div>`;
      $("[data-x]", el).onclick = () => { el.remove(); allBar(); };
      $("[data-again]", el).onclick = () => { el.classList.remove("failed"); el.innerHTML = loadingHTML(url); probeInto(url, el); };
      allBar();
      return;
    }
    el._probe = p; el._kind = p.plan.kind; el._light = null; el._wantLight = false;
    drawProbe(el);
    allBar();
  }
  // a choice in a checked link: what it is, what's chosen now, and the button that changes it
  const optRow = (name, value, button, more = "") => `<div class="opt"><span class="opt-k">${name}</span><span class="opt-v">${value}</span>${button}${more ? `<div class="opt-more">${more}</div>` : ""}</div>`;
  function drawProbe(el) {
    const p = el._probe, m = p.media;
    const single = el._kind === "movie" || el._kind === "tv" && planOf(el).episode !== "";
    const pickable = p.streams?.length && el._kind !== "music";
    if (pickable && !el._tracks) el._tracks = newPicker(p.streams);
    const cant = DEVICES.filter(([k]) => p.on?.[k] && !p.on[k].ok).map(([k, l]) => `${l === "This browser" ? "This browser" : "The " + l.toLowerCase()} can't show ${p.on[k].why}.`);
    const fields = `<div class="seg" data-kind><button type="button" data-v="movie">Film</button><button type="button" data-v="tv">Show</button><button type="button" data-v="music">Music</button></div>
      <div class="fieldgrid">
        <label class="fl c4" data-f="title"><span></span><input class="field" name="title" autocomplete="off"></label>
        <label class="fl c2" data-f="year"><span>Year</span><input class="field" name="year" inputmode="numeric" autocomplete="off"></label>
        <label class="fl c2" data-f="season"><span>Season</span><input class="field" name="season" inputmode="numeric" autocomplete="off"></label>
        <label class="fl c4" data-f="episode"><span>Episode (blank for the whole season)</span><input class="field" name="episode" inputmode="numeric" autocomplete="off"></label></div>`;
    el.innerHTML = `<div class="draft-head"><div class="draft-t"><h3 class="h3" data-title></h3><div class="draft-src one">${esc(p.filename || "")}${p.host ? ` · ${esc(p.host)}` : ""}</div></div>
        <button class="iconbtn sm" data-x aria-label="Dismiss" title="Dismiss">${icon("Close")}</button></div>
      ${m ? `<div class="medialine fig"><span class="dots">${dots(mediaLine(m, null))}</span>${p.on ? playsLine(p.on) : ""}</div>` : ""}
      ${cant.length ? `<p class="t2 small">${esc(cant.join(" "))}${single ? " A Light copy would play there." : ""}</p>` : ""}
      <div class="ests" data-est>${probeEstHTML(el)}</div>
      ${(p.warnings || []).map(warnBox).join("")}
      <div class="opts">
        ${optRow("Saves to", `<span class="mono one" data-dest></span>`, `<button type="button" class="btn sm" data-edit>${el._edit ? "Done" : "Change"}</button>`, `<div data-fields ${el._edit ? "" : "hidden"}>${fields}</div>`)}
        ${pickable ? optRow("Tracks", `<span data-trsum>${esc(pickedShort(el._tracks))}</span>`, `<button type="button" class="btn sm" data-trk aria-expanded="${!!el._trkOpen}">${el._trkOpen ? "Done" : "Choose"}</button>`, el._trkOpen ? `<div class="tracks" data-tracks></div>` : "") : ""}
        ${p.heavy && single ? optRow("Light copy", `<span class="t2">A smaller copy for phones, slow connections and browsers that can't show this one</span>`,
          `<button type="button" class="switchbtn" data-opt="light" aria-pressed="${el._wantLight}" aria-label="Add a Light copy"><span class="switch"></span></button>`,
          el._wantLight ? `<input class="field" data-lightlink placeholder="Paste the Light copy's link" value="${esc(el._light?.url || "")}" autocomplete="off" autocapitalize="off" spellcheck="false"><div data-lightinfo>${lightInfo(el)}</div>` : "") : ""}
      </div>
      <div class="draft-foot"><button class="btn primary lg" data-go></button></div>`;
    const vals = el._vals || p.plan;
    for (const k of ["title", "year", "season", "episode"]) {
      const inp = $(`input[name=${k}]`, el);
      inp.value = vals[k] ?? "";
      if (k === "title" && el._kind === "music" && !el._vals) inp.value = "";
      inp.oninput = () => { el._vals = planOf(el); refreshPlan(el); };
    }
    for (const b of $$("[data-kind] button", el)) b.onclick = () => {
      if (b.dataset.v === "music" && el._kind !== "music") $("input[name=title]", el).value = "";
      el._kind = b.dataset.v; el._vals = planOf(el); refreshPlan(el); drawEst(el);
    };
    $("[data-x]", el).onclick = () => { el.remove(); allBar(); };
    $("[data-edit]", el).onclick = () => { el._edit = !el._edit; el._vals = planOf(el); drawProbe(el); };
    $("[data-go]", el).onclick = () => queue(el);
    const trk = $("[data-trk]", el);
    if (trk) trk.onclick = () => { el._trkOpen = !el._trkOpen; el._vals = planOf(el); drawProbe(el); };
    const tb = $("[data-tracks]", el);
    if (tb) drawTracks(tb, el._tracks, pk => { $("[data-trsum]", el).textContent = pickedShort(pk); drawEst(el); });
    for (const o of $$("[data-opt]", el)) o.onclick = () => {
      el._vals = planOf(el);
      if (o.dataset.opt === "light") el._wantLight = !el._wantLight;
      drawProbe(el);
      if (o.dataset.opt === "light" && el._wantLight) $("[data-lightlink]", el)?.focus();
    };
    const ll = $("[data-lightlink]", el);
    if (ll) {
      const go = () => { const u = urlsIn(ll.value)[0]; if (u && u !== el._light?.url) checkLight(el, u); };
      ll.addEventListener("paste", () => setTimeout(go, 0));
      ll.addEventListener("keydown", e => { if (e.key === "Enter") { e.preventDefault(); go(); } });
      ll.addEventListener("change", go);
    }
    refreshPlan(el);
    drawEst(el);
  }
  // the figures and the button follow every change: the kind, the tracks, the Light copy
  function drawEst(el) {
    const bx = $("[data-est]", el); if (bx) bx.innerHTML = probeEstHTML(el);
    const go = $("[data-go]", el), p = el._probe; if (!go) return;
    const pk = el._kind !== "music" && p.streams?.length ? el._tracks : null;
    const both = el._wantLight && el._light?.probe;
    go.disabled = !!pk && !pickedOK(pk);
    go.innerHTML = `${icon("Download")}${both ? `Download both · ${bytes((p.size || 0) + (el._light.probe.size || 0))}` : p.size != null ? `Download · ${bytes(p.size)}` : "Download"}`;
  }
  // before it downloads: how big, how long, what happens after, and whether it fits
  function probeEstHTML(el) {
    const p = el._probe, size = p.size, light = el._wantLight && el._light?.probe?.size || 0;
    if (size == null) return est("Size", "Unknown", "Read once it starts");
    const pk = el._kind !== "music" && p.streams?.length ? el._tracks : null;
    let after = ["None", "Already standard"], stdS = 0;
    if (el._kind === "music") after = ["Sorted", "Into Music, by its tags"];
    else if (!p.streams?.length) after = ["Later", p.plan?.archive ? "Unpacked, then checked" : "Tracks are read then"];
    else if (pk && !pickedOK(pk)) after = ["Blocked", "Keep an audio track"];
    else {
      const tp = trackPlan(pk);
      // the engine's own estimate while every track is kept; a hand-made choice is re-estimated here
      const aac = tp ? aacSources(pk).size : p.std_aac || 0;
      stdS = tp ? (pickedNeeded(pk) ? stdSecs(size, aac, stdRate(p)) : 0) : p.std_est_sec || 0;
      if (stdS) after = [`~${dur(stdS)}`, aac ? `Adds ${aac === 1 ? "a Stereo AAC track" : `${aac} Stereo AAC tracks`}` : "Tidies the tracks"];
    }
    const need = size + light + (stdS ? stdNeed(size) : 0);
    const free = p.free_bytes || (p.free_gb ? p.free_gb * 1e9 : 0);
    const short = free && need > free - 5e9;
    return est("Size", bytes(size + light), light ? "Film and Light copy" : p.resumable ? "Resumes if it drops" : "Restarts if it drops")
      + est("Download", `~${downloadTime(size + light) || "?"}`, S?.settings?.avg_bps > 1e5 ? `At ${speed(S.settings.avg_bps)}` : "At a typical speed")
      + est("Standardize", after[0], after[1], pk && !pickedOK(pk) ? "bad" : "")
      + est("Space needed", bytes(need), free ? `${bytes(free)} free` : "", short ? "bad" : "");
  }

  // ---------- choosing tracks (a link before it downloads, or a title in the library) ----------
  // picker: {streams, audio: Set, subs: Set} of ffprobe stream indices to keep; all of them to start with
  const newPicker = streams => {
    const of = t => new Set((streams || []).filter(s => s.type === t).map(s => s.index));
    return { streams: streams || [], audio: of("audio"), subs: of("subtitle") };
  };
  const tracksOf = (pk, t) => pk.streams.filter(s => s.type === t);
  const kept = (pk, s) => (s.type === "audio" ? pk.audio : pk.subs).has(s.index);
  const isCommentary = s => /comment/i.test(s.title || "");
  const PICTURE = { hdmv_pgs_subtitle: "PGS", dvd_subtitle: "VobSub", dvb_subtitle: "DVB" };
  const trackName = s => s.lang_name || cleanTitle(s) || (s.type === "audio" ? "Unnamed audio" : "Unnamed subtitles");
  // a track's own title, when it says something people would: not a codec dump, a bitrate or a release group
  function cleanTitle(s) {
    const t = (s.title || "").trim();
    if (!t || t.length > 40 || t === s.lang_name) return "";
    if (/kbps|kb\/s|\d\.\d|\b(dts|ac-?3|e-?ac-?3|aac|truehd|atmos|flac|opus|pcm|ddp?|srt|ass|pgs|subrip|hdmv|vobsub|x26[45]|hevc|web-?dl|bluray|remux)\b|[@\[\]{}_]|\.\w{2,4}$/i.test(t)) return "";
    if (/^(sdh|forced|commentary|full|subtitles?|english|stereo|surround|default)$/i.test(t)) return "";
    return t;
  }
  const textNeedsFix = s => !s.picture && s.codec !== "subrip" && s.codec !== "mov_text";
  function trackDesc(s) {
    if (s.type === "audio") return [s.label, cleanTitle(s) && s.lang_name ? cleanTitle(s) : ""].filter(Boolean).join(" · ");
    const kind = s.picture ? `Picture subtitles (${PICTURE[s.codec] || s.label}), kept as they are` : textNeedsFix(s) ? "Text, cleaned to SRT" : "Text";
    return [kind, cleanTitle(s) && s.lang_name ? cleanTitle(s) : ""].filter(Boolean).join(" · ");
  }
  // what's kept, in a few words: "2 audio, 25 subtitles" or "1 of 2 audio, 3 of 25 subtitles"
  function pickedShort(pk) {
    const part = (set, list, word) => list.length ? `${set.size === list.length ? "" : `${set.size} of `}${list.length} ${word}` : "";
    const a = tracksOf(pk, "audio"), su = tracksOf(pk, "subtitle");
    return [part(pk.audio, a, "audio"), part(pk.subs, su, su.length === 1 ? "subtitle" : "subtitles")].filter(Boolean).join(", ") || "No tracks";
  }
  const pickedOK = pk => !tracksOf(pk, "audio").length || pk.audio.size > 0;
  const droppedOf = pk => tracksOf(pk, "audio").length - pk.audio.size + tracksOf(pk, "subtitle").length - pk.subs.size;
  // the tracks a Stereo AAC copy is made from, as the engine picks them (planStandardize in standardize.go):
  // one per language without AAC, the most channels winning; with many dubs, only the main one
  function aacSources(pk) {
    const ka = tracksOf(pk, "audio").filter(s => pk.audio.has(s.index));
    const key = s => (s.lang_name || s.lang || "").toLowerCase();
    const has = new Set(ka.filter(s => s.codec === "aac" && !isCommentary(s)).map(key));
    const by = new Map();
    for (const s of ka) {
      if (s.codec === "aac" || isCommentary(s) || has.has(key(s))) continue;
      const b = by.get(key(s));
      if (!b || (s.channels || 0) > (b.channels || 0) || s.channels === b.channels && s.default && !b.default) by.set(key(s), s);
    }
    let c = [...by.values()];
    if (c.length > 2) { const main = ka.find(s => s.default) || ka[0]; c = [!isCommentary(main) && by.get(key(main)) || c[0]]; }
    return new Set(c.map(s => s.index));
  }
  const pickedNeeded = pk => droppedOf(pk) > 0 || aacSources(pk).size > 0 || tracksOf(pk, "subtitle").some(s => pk.subs.has(s.index) && textNeedsFix(s));
  // what standardizing will do with the tracks ticked now (the engine decides for real: standardize.go)
  function pickedSummary(pk) {
    if (!pickedOK(pk)) return "";
    const ks = tracksOf(pk, "subtitle").filter(s => pk.subs.has(s.index));
    const n = aacSources(pk).size, dropped = droppedOf(pk);
    const out = [];
    if (dropped) out.push(`Leaves out ${plural(dropped, "track")}.`);
    if (n) out.push(`Adds ${n === 1 ? "a Stereo AAC copy" : `${n} Stereo AAC copies`} so phones and browsers have sound that plays.`);
    if (ks.some(textNeedsFix)) out.push("Text subtitles become clean SRT.");
    if (!out.length) return "Nothing to change in the tracks.";
    if (ks.some(s => s.picture)) out.push("Picture subtitles stay as they are.");
    out.push("The picture and the original sound stay untouched.");
    return out.join(" ");
  }
  // the hand-made choice for the engine, or null when every track is kept
  function trackPlan(pk) {
    const a = tracksOf(pk, "audio"), su = tracksOf(pk, "subtitle");
    if (pk.audio.size === a.length && pk.subs.size === su.length) return null;
    return { manual: true, audio: a.filter(s => pk.audio.has(s.index)).map(s => s.index), subs: su.filter(s => pk.subs.has(s.index)).map(s => s.index) };
  }
  function trackRow(pk, s, adds) {
    const kp = kept(pk, s), tags = [];
    if (s.default) tags.push(pill("Default"));
    if (s.forced) tags.push(pill("Forced"));
    if (s.sdh) tags.push(pill("SDH"));
    if (isCommentary(s)) tags.push(pill("Commentary"));
    if (kp && adds.has(s.index)) tags.push(pill("+ Stereo AAC", "add"));
    return `<button type="button" class="trk ${kp ? "" : "off"}" data-tr="${s.type === "audio" ? "a" : "s"}" data-ix="${s.index}" aria-pressed="${kp}">
      <span class="box">${kp ? icon("Check") : ""}</span>
      <span class="trk-b"><span class="trk-n"><span class="one">${esc(trackName(s))}</span>${tags.join("")}</span>
        <span class="trk-d one">${esc(kp ? trackDesc(s) : "Left out")}</span></span></button>`;
  }
  function tracksHTML(pk) {
    const a = tracksOf(pk, "audio"), su = tracksOf(pk, "subtitle"), adds = aacSources(pk);
    const pics = su.filter(s => s.picture).length;
    const bulk = opts => `<span class="bulk">${opts.map(([v, l]) => `<button type="button" class="linkbtn" data-bulk="${v}">${l}</button>`).join("")}</span>`;
    const cap = (word, set, list, extra) => `<div class="trk-cap"><span class="grouph">${word}<span class="fig"> · ${set.size} of ${list.length} kept</span></span>${extra}</div>`;
    return `${a.length ? cap("Audio", pk.audio, a, a.length > 1 ? bulk([["a:all", "All"]]) : "") + `<div class="trk-list">${a.map(s => trackRow(pk, s, adds)).join("")}</div>` : ""}
      ${su.length ? cap("Subtitles", pk.subs, su, bulk([["s:all", "All"], ...(pics && pics < su.length ? [["s:text", "Text only"]] : []), ["s:none", "None"]])) + `<div class="trk-list">${su.map(s => trackRow(pk, s, adds)).join("")}</div>` : ""}
      ${!a.length && !su.length ? `<p class="t2 small">This file has no audio or subtitle tracks to choose from.</p>` : ""}
      ${pickedOK(pk) ? `<p class="t2 small trk-sum">${esc(pickedSummary(pk))}</p>` : warnBox("Keep at least one audio track, or there's no sound.")}`;
  }
  // draws the picker into bx and keeps it live; changed(pk) runs after every tick
  function drawTracks(bx, pk, changed) {
    bx.innerHTML = tracksHTML(pk);
    bx.onclick = e => {
      const bk = e.target.closest("[data-bulk]"), b = e.target.closest("[data-tr]");
      if (bk) {
        const v = bk.dataset.bulk, su = tracksOf(pk, "subtitle");
        if (v === "a:all") pk.audio = new Set(tracksOf(pk, "audio").map(s => s.index));
        if (v === "s:all") pk.subs = new Set(su.map(s => s.index));
        if (v === "s:text") pk.subs = new Set(su.filter(s => !s.picture).map(s => s.index));
        if (v === "s:none") pk.subs = new Set();
      } else if (b) { const set = b.dataset.tr === "a" ? pk.audio : pk.subs, i = +b.dataset.ix; set.has(i) ? set.delete(i) : set.add(i); }
      else return;
      e.stopPropagation();
      drawTracks(bx, pk, changed);
      if (b) $(`[data-ix="${b.dataset.ix}"][data-tr="${b.dataset.tr}"]`, bx)?.focus();
      changed?.(pk);
    };
  }
  function lightInfo(el) {
    const l = el._light;
    if (!l) return "";
    if (l.loading) return `<div class="draft-load"><div class="spin sm"></div><span>Reading the link</span></div>`;
    if (l.error) return warnBox(l.error);
    const p = l.probe, m = p.media, film = el._probe.media;
    let line = "Details show after the download. It has to run as long as the film, or it's removed.";
    if (m) line = film?.dur && m.dur && Math.abs(film.dur - m.dur) <= 2 ? "Same length as the film. Downloads right after it." : "Downloads right after the film.";
    return `<div class="medialine fig"><span class="dots">${dots(m ? mediaLine(m, p.size) : [bytes(p.size)])}</span></div><p class="t2 small">${line}</p>`;
  }
  async function checkLight(el, url) {
    el._light = { url, loading: true };
    $("[data-lightinfo]", el).innerHTML = lightInfo(el);
    const p = await probeLink(url);
    const film = el._probe.media, m = p.media;
    let error = !p.ok ? p.error : "";
    if (!error && m && !(/^(H\.264|HEVC)/.test(m.vcodec) && m.res !== "4K" && !m.hdr)) error = "A Light copy has to be H.264 or HEVC, 1080p at most and without HDR, so it plays in browsers.";
    if (!error && m && film?.dur && m.dur && Math.abs(film.dur - m.dur) > 2) error = `That file runs ${dur(m.dur)} and the film ${dur(film.dur)}: it's a different cut, so it can't be its Light copy.`;
    el._light = error ? { url, error } : { url, probe: p };
    el._vals = planOf(el); drawProbe(el);
  }
  function planOf(el) {
    const v = n => $(`input[name=${n}]`, el)?.value.trim() ?? "";
    return { ...el._probe.plan, kind: el._kind, title: v("title"), year: v("year"), season: v("season"), episode: v("episode") };
  }
  function refreshPlan(el) {
    const k = el._kind;
    for (const b of $$("[data-kind] button", el)) b.classList.toggle("on", b.dataset.v === k);
    $("[data-f=year]", el).hidden = k !== "movie";
    $("[data-f=season]", el).hidden = $("[data-f=episode]", el).hidden = k !== "tv";
    $("[data-f=title]", el).className = `fl ${k === "music" ? "c6" : "c4"}`;
    $("[data-f=title] span", el).textContent = k === "music" ? "Artist (blank to read it from the tags)" : k === "tv" ? "Show" : "Title";
    $("[data-title]", el).textContent = planTitle(planOf(el), el._probe.filename);
    clearTimeout(el._t);
    el._t = setTimeout(async () => {
      const r = await api("/api/plan", { plan: planOf(el) });
      const d = $("[data-dest]", el); if (d) { d.textContent = r.error ? r.error : r.dest; d.title = d.textContent; }
    }, 150);
  }
  async function queue(el) {
    const go = $("[data-go]", el);
    if (el._wantLight && !el._light?.probe) {
      const r = await ask({ title: "Download without a Light copy?", text: el._light?.error ? "The Light copy's link didn't work out." : "There's no link for the Light copy yet.",
        buttons: [{ label: "Back", value: "" }, { label: "Download the film", value: "go" }] });
      if (!r.value) return false;
    }
    const pickable = el._tracks && el._kind !== "music";
    if (pickable && !pickedOK(el._tracks)) { note("Keep at least one audio track", true); return false; }
    go.disabled = true;
    const body = { probe: el._probe, plan: planOf(el) };
    const tp = pickable ? trackPlan(el._tracks) : null;
    if (tp) body.plan.tracks = tp;
    if (el._wantLight && el._light?.probe) body.light = el._light.probe;
    const r = await api("/api/jobs", body);
    if (r.error) { note(r.error, true); go.disabled = false; return false; }
    el.remove(); allBar();
    note("Added: " + (r.dest || planOf(el).title));
    if (!es || es.readyState !== 1) poll();
    return true;
  }
  function allBar() {
    const bx = $("#probes"); if (!bx) return;
    $(".allbar", bx)?.remove();
    const ready = $$(".draft", bx).filter(el => el._probe);
    if (ready.length < 2) return;
    const b = document.createElement("div");
    b.className = "allbar";
    b.innerHTML = `<span class="t2">${ready.length} links checked</span><button class="btn primary">${icon("Download")}Download all ${ready.length}</button>`;
    $("button", b).onclick = async () => { for (const el of ready) if (!(await queue(el))) break; };
    bx.append(b);
  }

  // ---------- Settings › Library ----------
  // The disk as one figure and one bar, then every title's files in a list: biggest first by default,
  // with a filter for the ones phones can't hear. A row opens the title's file page.
  let sec = "films", query = "", sort = "size", needOnly = false;
  async function loadMusic() {
    const r = await api("/api/library");
    if (!r.error) { LIB = r; if (on(libPane) && sec === "music") drawLibrary(); }
  }
  function titleLine(t) {
    if (t.type === "show") {
      const eps = t.episodes || [], first = eps[0]?.info || {};
      return [plural(t.seasons, "season"), plural(eps.length, "episode"), quality(first), videoWord(first)].filter(Boolean).join(" · ");
    }
    const m = t.info || {};
    return [quality(m), videoWord(m), box(m), t.light ? "Light copy" : ""].filter(Boolean).join(" · ");
  }
  function rowPlays(t) {
    const mk = (ok, w) => `<span class="plays ${ok ? "" : "no"}">${icon(ok ? "Ok" : "No")}${esc(w)}</span>`;
    if (t.type !== "show") return t.on?.here ? mk(t.on.here.ok, t.on.here.ok ? "Plays here" : "Not here") : "";
    const eps = t.episodes || [], n = eps.filter(e => e.on?.here?.ok).length;
    if (!eps.length) return "";
    return n === eps.length ? mk(true, "Plays here") : n ? mk(true, `${n} of ${eps.length} here`) : mk(false, "Not here");
  }
  // no AAC track yet: phones and browsers have no sound that plays until it's standardized
  const needsAAC = t => t.type === "show" ? (t.episodes || []).filter(e => e.needs_std).length : t.needs_std ? 1 : 0;
  function libraryTab(pane) {
    libPane = pane;
    pane.innerHTML = `<section class="storage" id="storage"></section>
      <div class="toolbar"><div class="seg" id="libsec">${[["films", "Films"], ["shows", "Shows"], ["music", "Music"]].map(([v, l]) => `<button data-sec="${v}">${l}</button>`).join("")}</div>
        <label class="searchbox sm">${icon("Find")}<input id="libQ" type="search" placeholder="Filter by name" autocomplete="off" spellcheck="false" value="${esc(query)}" aria-label="Filter by name"></label>
        <button type="button" class="chip" data-needs aria-pressed="${needOnly}" title="No Stereo AAC track: phones and some browsers play these silent">Needs AAC<span class="fig" data-needn></span></button>
        <span class="grow"></span>
        <label class="select">${icon("ExpandMore")}<select id="libSort" aria-label="Sort"><option value="size">Biggest first</option><option value="added">Newest first</option><option value="name">A–Z</option></select></label></div>
      <div id="libList" class="frows"></div><p class="t3 small" id="libsize"></p>`;
    $("#libSort").value = sort;
    $("#libQ").oninput = e => { query = e.target.value.trim().toLowerCase(); drawLibrary(); };
    $("#libSort").onchange = e => { sort = e.target.value; drawLibrary(); };
    $("#libsec").onclick = e => { const b = e.target.closest("[data-sec]"); if (!b) return; sec = b.dataset.sec; if (sec === "music") loadMusic(); drawLibrary(); };
    $("[data-needs]").onclick = () => { needOnly = !needOnly; drawLibrary(); };
    $("#libList").onclick = e => { const d = e.target.closest("[data-del]"); if (d) { e.preventDefault(); remove(d.dataset); } };
    loadTitles(); loadSystem(); if (sec === "music") loadMusic();
    drawStorage(); drawLibrary();
  }
  function drawStorage() {
    const el = $("#storage"); if (!el) return;
    if (!SYS) { el.innerHTML = ""; return; }
    const L = SYS.library, used = L.total - L.free;
    const pct = n => L.total ? Math.max(n > 0 ? .4 : 0, n / L.total * 100).toFixed(2) : 0;
    const other = Math.max(0, used - L.films - L.shows - L.music);
    // the bar shows everything that fills the disk, so what's left of it is what's free
    const parts = [["Films", L.films, "var(--c1)"], ["Shows", L.shows, "var(--c2)"], ["Music", L.music, "var(--c3)"], ...(other > 5e9 ? [["Other files", other, "var(--c4)"]] : [])];
    el.innerHTML = `<div class="stor-fig"><span class="fig big">${bytes(L.free)}</span><span class="t2">free of ${bytes(L.total)}</span></div>
      <div class="stack">${parts.map(([k, n, c]) => `<i style="width:${pct(n)}%;background:${c}" title="${k}: ${bytes(n)}"></i>`).join("")}</div>
      <div class="legend">${parts.map(([k, n, c]) => `<span><i style="background:${c}"></i>${k}<b class="fig">${bytes(n)}</b></span>`).join("")}${L.light ? `<span class="t3">Light copies: ${bytes(L.light)}</span>` : ""}</div>`;
  }
  function drawLibrary() {
    const list = $("#libList"); if (!list) return;
    for (const b of $$("[data-sec]")) b.classList.toggle("on", b.dataset.sec === sec);
    const chip = $("[data-needs]");
    chip.hidden = sec === "music";
    chip.setAttribute("aria-pressed", needOnly);
    if (sec === "music") return drawMusic(list);
    if (!TITLES) { list.innerHTML = `<div class="empty"><div class="spin"></div></div>`; return; }
    const want = sec === "films" ? "movie" : "show";
    const ofKind = TITLES.filter(t => t.type === want), nNeed = ofKind.filter(needsAAC).length;
    $("[data-needn]").textContent = nNeed ? nNeed : "";
    const items = ofKind.filter(t => (!query || t.title.toLowerCase().includes(query)) && (!needOnly || needsAAC(t)))
      .sort((a, b) => sort === "size" ? b.size - a.size : sort === "name" ? a.title.localeCompare(b.title) : b.added - a.added);
    $("#libsize").textContent = items.length ? `${plural(items.length, sec === "films" ? "film" : "show")}, ${bytes(items.reduce((n, t) => n + t.size, 0))}` : "";
    const badge = t => { const n = needsAAC(t); return !n ? "" : pill(t.type === "show" && n < (t.episodes || []).length ? `Needs AAC · ${n}` : "Needs AAC", "warn"); };
    list.innerHTML = !items.length ? `<div class="empty"><b>${query ? `Nothing matches “${esc(query)}”` : needOnly ? "Nothing needs AAC" : "Nothing here yet"}</b><span>${query ? "" : needOnly ? "Everything here already has sound that plays on phones and browsers." : "Downloads land here once they're done."}</span></div>`
      : items.map(t => `<a class="frow" href="#/files/${t.id}"><span class="frow-art">${t.poster ? `<img src="${img(t.poster, "w185")}" alt="" loading="lazy">` : icon(t.type === "show" ? "Tv" : "Film")}</span>
        <span class="frow-main"><span class="frow-top"><span class="frow-name one">${esc(t.title)}</span>${t.year ? `<span class="t3 fig">${t.year}</span>` : ""}${badge(t)}${t.busy ? pill("Working", "live") : ""}</span>
        <span class="frow-sub one">${esc(titleLine(t))}</span></span>
        <span class="frow-plays">${rowPlays(t)}</span><span class="frow-size fig">${bytes(t.size)}</span>${icon("Right", "chev")}</a>`).join("");
  }
  function drawMusic(list) {
    if (!LIB) { list.innerHTML = `<div class="empty"><div class="spin"></div></div>`; return; }
    const out = [];
    for (const n of LIB.Music?.children || []) {
      const albums = (n.children || []).filter(c => c.dir);
      for (const a of albums) out.push({ node: a, artist: n.name, title: a.name });
      if (!albums.length || n.children.some(c => !c.dir && AUDIO.test(c.name))) out.push({ node: n, artist: n.name, title: albums.length ? "Singles" : n.name });
    }
    const hits = out.filter(x => !query || (x.title + " " + x.artist).toLowerCase().includes(query))
      .sort((a, b) => sort === "size" ? b.node.size - a.node.size : sort === "name" ? a.title.localeCompare(b.title) : b.node.added - a.node.added);
    $("#libsize").textContent = hits.length ? `${plural(hits.length, "album")}, ${bytes(hits.reduce((n, x) => n + x.node.size, 0))}` : "";
    list.innerHTML = !hits.length ? `<div class="empty"><b>No music yet</b><span>Albums land in Music, sorted by their tags.</span></div>` : hits.map(x => `<div class="frow"><span class="frow-art sq">${x.node.cover ? `<img src="/api/cover?p=${encodeURIComponent(x.node.cover)}" alt="" loading="lazy">` : icon("Music")}</span>
      <span class="frow-main"><span class="frow-top"><span class="frow-name one">${esc(x.title)}</span></span><span class="frow-sub one">${esc(x.artist)} · ${plural(x.node.files, "file")}</span></span>
      <span class="frow-size fig">${bytes(x.node.size)}</span><button class="iconbtn sm" data-del data-path="${esc(x.node.path)}" data-name="${esc(x.title)}" data-size="${x.node.size}" title="Delete" aria-label="Delete ${esc(x.title)}">${icon("Delete")}</button></div>`).join("");
  }

  // ---------- one title's files: #/files/<id> ----------
  // A film or an episode: where it plays, what the file is, and what can be done (standardize, a Light copy,
  // delete). A show: its episodes by season, each opening its own page, and deleting the whole show.
  function locate(id) {
    for (const t of TITLES || []) {
      if (t.id === id) return { t, f: t };
      const e = (t.episodes || []).find(x => x.id === id);
      if (e) return { t, f: e, ep: true };
    }
    return null;
  }
  const epCode = e => `S${pad2(e.season)}E${pad2(e.episode)}`;
  const fileName = ({ t, f, ep }) => ep ? `${t.title} ${epCode(f)}` : t.title;
  async function filePage(id) {
    const key = route.key;
    if (!TITLES) { loadingPage(); await loadTitles(); if (route.key !== key) return; }
    drawFile(id);
  }
  const fileHead = (t, eyebrow, name, sub) => `<div class="filehead">${t.poster ? `<img class="fh-poster" src="${img(t.poster, "w185")}" alt="">` : `<span class="fh-poster">${icon(t.type === "show" ? "Tv" : "Film")}</span>`}
    <div class="fh-t">${eyebrow ? `<div class="eyebrow">${eyebrow}</div>` : ""}<h1 class="h1">${esc(name)}</h1><div class="fh-sub">${sub}</div></div></div>`;
  function drawFile(id, still) {
    const L = locate(id);
    if (!L) {
      show(`<div class="centre"><h2 class="h2">${TITLES ? "Not in the library" : "Can't read the library"}</h2><p class="t2">It may have been renamed or deleted.</p><a class="btn" href="#/settings/library">Library</a></div>`);
      return;
    }
    const { t, f, ep } = L;
    const scroll = scrollY;
    if (t.type === "show" && !ep) {
      const bySeason = {};
      for (const e of t.episodes || []) (bySeason[e.season] ||= []).push(e);
      const nNeed = needsAAC(t);
      show(`<div class="wrap" id="filepage" data-id="${id}">
        ${fileHead(t, "Show", t.title, `<span class="dots fig">${dots([t.year, plural((t.episodes || []).length, "episode"), bytes(t.size)])}</span>${nNeed ? pill(`Needs AAC · ${nNeed}`, "warn") : ""}`)}
        ${Object.entries(bySeason).map(([n, eps]) => `<section class="group"><h2 class="grouph">${n === "0" ? "Specials" : "Season " + n}</h2>
          ${eps.map(e => `<a class="line go" href="#/files/${e.id}"><span class="ep-n fig">${e.episode}</span><div class="line-t"><b class="one">${esc(e.title)}</b></div>
            ${e.needs_std ? pill("Needs AAC", "warn") : ""}${e.on?.here?.ok === false ? `<span class="plays no" title="${esc(howWord(e.on.here))}">${icon("No")}Not here</span>` : ""}<span class="t2 fig nowrap">${bytes(e.size)}</span>${icon("Right", "chev")}</a>`).join("")}</section>`).join("")}
        <section class="group"><h2 class="grouph">Delete</h2>${action(`data-del data-path="${esc(t.path)}" data-name="${esc(t.title)}" data-size="${t.size}"`, "Delete", "Delete the show", `Every episode, ${bytes(t.size)}. There's no undo.`, "danger")}</section></div>`, "manage", { still });
    } else {
      const m = f.info || {};
      const all = m.subs || [], langs = all.filter(l => l && l !== "Unknown"), unnamed = all.length - langs.length;
      const subs = (all.length > 6 && langs.length > 5 ? `${langs.slice(0, 5).join(", ")} and ${all.length - 5} more` : [...langs, unnamed ? `${unnamed} unnamed` : ""].filter(Boolean).join(", ")) + (all.length && m.pgs ? " (some as pictures)" : "");
      const audio = (m.tracks || []).map(x => x.replace(/ · .*$/, "")).filter((x, i, a) => a.indexOf(x) === i).join(", ") || m.audio || "";
      const own = f.size - (f.light?.size || 0), guess = own ? ` About ${dur(stdSecs(own, f.needs_std ? 1 : 0, stdRate()))}.` : "";
      const name = fileName(L);
      show(`<div class="wrap" id="filepage" data-id="${id}">
        ${fileHead(t, ep ? `<a href="#/files/${t.id}">${esc(t.title)}</a>` : "", ep ? `${epCode(f)} · ${f.title}` : t.title,
          `<span class="dots fig">${dots([ep ? "" : t.year, bytes(f.size), !ep && t.added ? "Added " + ago(t.added).replace(/^[A-Z](?=[a-z])/, c => c.toLowerCase()) : ""])}</span>${f.needs_std ? pill("Needs AAC", "warn") : ""}`)}
        ${f.busy ? `<div class="banner soft">${icon("Info")}<span>A job is working on this file. <a href="#/downloads">Downloads</a> shows how it's going.</span></div>` : ""}
        <div class="filecols">
          <section class="group"><h2 class="grouph">Plays on</h2><div class="playsrows">${playsRows(f.on) || `<span class="t3">Unknown</span>`}</div></section>
          <section class="group"><h2 class="grouph">File</h2><dl class="kvs">${spec("Picture", [quality(m), videoWord(m)].filter(Boolean).join(" · "))}${spec("Container", [box(m), bytes(own)].filter(Boolean).join(" · "))}${spec("Audio", audio)}${spec("Subtitles", subs)}
            ${f.light ? spec("Light copy", [quality(f.light.info), videoWord(f.light.info), box(f.light.info), bytes(f.light.size)].filter(Boolean).join(" · ")) : ""}</dl></section></div>
        ${f.busy ? "" : `<section class="group"><h2 class="grouph">Do something with it</h2>
          ${action(`href="#/files/${f.id}/standardize"`, "Audio", "Standardize audio and subtitles",
            f.needs_std ? `Adds a Stereo AAC track so phones and browsers have sound, and cleans up subtitles.${guess}` : "Choose which tracks to keep, or clean up subtitles. The picture is never touched.", f.needs_std ? "lead" : "", "a")}
          ${f.heavy && !f.light ? action(`data-a="light"`, "Download", "Add a Light copy", "A smaller 1080p copy for phones, slow connections and browsers that can't show this one.") : ""}
          ${f.light ? action(`data-a="unlight"`, "Delete", "Delete the Light copy", `Frees ${bytes(f.light.size)}. Slow connections and some browsers lose it.`, "danger") : ""}
          ${action(`data-del data-path="${esc(f.path)}" data-name="${esc(name)}" data-size="${f.size}"`, "Delete", ep ? "Delete the episode" : "Delete the film", `Frees ${bytes(f.size)}. There's no undo.`, "danger")}</section>`}</div>`, "manage", { still });
    }
    if (still) scrollTo(0, scroll);
    $("#filepage").onclick = e => fileClick(e, L);
  }
  // an action: what it does, and a calm line under it on what that means
  const action = (attrs, ic, name, d, cls = "", tag = "button") => `<${tag} class="line go action ${cls}" ${attrs}>${icon(ic, "lead")}<div class="line-t"><b>${name}</b><small>${d}</small></div>${icon("Right", "chev")}</${tag}>`;
  async function fileClick(e, L) {
    const d = e.target.closest("[data-del]");
    if (d) {
      if (!(await remove(d.dataset))) return;
      location.replace(L.ep && d.dataset.path === L.f.path ? `#/files/${L.t.id}` : "#/settings/library");
      return;
    }
    const a = e.target.closest("[data-a]"); if (!a) return;
    if (a.dataset.a === "light") addLight(L.f);
    if (a.dataset.a === "unlight") {
      const r = await ask({ title: "Delete the Light copy?", text: `This frees ${bytes(L.f.light?.size)}. Slow connections lose it, and so do browsers that can't show the film itself.`, buttons: [{ label: "Keep it", value: "" }, { label: "Delete", value: "go", cls: "danger" }] });
      if (!r.value) return;
      const res = await api("/api/manager/light/delete", { id: L.f.id });
      if (res.error) { note(res.error, true); return; }
      note(`Deleted, ${bytes(res.freed)} freed`); loadTitles();
    }
  }
  async function addLight(f) {
    const r = await ask({ title: "Add a Light copy", text: "Paste a link to a 1080p H.264 or HEVC file of the same cut. It's checked before it downloads.", input: true,
      buttons: [{ label: "Back", value: "" }, { label: "Check", value: "go" }] });
    if (!r.value || !r.input) return;
    note("Reading the link…");
    const p = await probeLink(r.input);
    if (!p.ok) { note(p.error, true); return; }
    const m = p.media, film = f?.info;
    if (m && !(/^(H\.264|HEVC)/.test(m.vcodec) && m.res !== "4K" && !m.hdr)) { note("That file is 4K or HDR, so it can't be a Light copy", true); return; }
    const same = !m || !film?.dur || Math.abs(film.dur - m.dur) <= 2;
    const ok = await ask({ title: same ? "Download this Light copy?" : "Not the same cut", html: m ? `<div class="medialine fig"><span class="dots">${dots(mediaLine(m, p.size))}</span></div>` : "",
      text: same ? (m ? "Same length as the film." : "Its length is checked after the download.") : `That file runs ${dur(m.dur)} and the film ${dur(film.dur)}.`,
      buttons: same ? [{ label: "Back", value: "" }, { label: `Download · ${bytes(p.size)}`, value: "go" }] : [{ label: "Back", value: "" }] });
    if (ok.value !== "go") return;
    const res = await api("/api/manager/light", { id: f.id, probe: p });
    if (res.error) { note(res.error, true); return; }
    note("Light copy added to Downloads"); loadTitles();
  }
  async function remove({ path, name, size }) {
    const r = await ask({ title: `Delete “${name}”?`, text: `This permanently removes ${bytes(+size)} from ${serverName}'s disk. There's no undo.`,
      buttons: [{ label: "Keep it", value: "" }, { label: `Delete ${bytes(+size)}`, value: "del", cls: "danger" }] });
    if (r.value !== "del") return false;
    const res = await api("/api/library/delete", { path });
    if (res.error) { note(res.error, true); return false; }
    note(`Deleted ${name}, ${bytes(res.freed)} freed`);
    loadTitles(); if (sec === "music") loadMusic();
    return true;
  }

  // ---------- Standardize: #/files/<id>/standardize ----------
  // The file's tracks, ticked to keep. A bar along the foot says what that does, how long it takes and
  // whether it fits, asking the engine again after every change.
  let std = null; // {id, name, pk?, info?, srv?, error?, t}
  async function standardizePage(id) {
    const key = route.key;
    if (!TITLES) { loadingPage(); await loadTitles(); if (route.key !== key) return; }
    const L = locate(id);
    if (!L) { drawFile(id); return; }
    if (std) clearTimeout(std.t);
    const st = std = { id, name: fileName(L) };
    show(`<div class="wrap" id="stdpage">${fileHead(L.t, "Standardize audio and subtitles", st.name, `<span class="t2">Tick the tracks to keep. The picture and the original sound are never re-encoded.</span>`)}
      <div id="stdbody"><div class="draft-load"><div class="spin sm"></div><span>Reading the file's tracks</span></div></div></div>
      <div class="stickybar" id="stdfoot" hidden></div>`, "manage");
    const r = await api(`/api/manager/tracks/${encodeURIComponent(id)}`);
    if (std !== st || route.key !== key) return;
    if (r.error) { $("#stdbody").innerHTML = warnBox(r.error); return; }
    st.pk = newPicker(r.streams); st.info = r; st.srv = { ...r, key: planKey(st.pk) };
    $("#stdbody").innerHTML = `<div class="tracks" data-tracks></div>`;
    drawTracks($("[data-tracks]"), st.pk, () => { drawStdFoot(); refreshStd(st); });
    $("#stdfoot").hidden = false;
    $("#stdfoot").onclick = e => { if (e.target.closest("[data-stdgo]")) submitStd(e.target.closest("[data-stdgo]")); };
    drawStdFoot();
  }
  const planKey = pk => JSON.stringify(trackPlan(pk));
  function stdFootHTML(st) {
    const pk = st.pk, info = st.info || {};
    const foot = (b, s, ok, cls = "") => `<div class="sb-in"><div class="foot-sum"><b class="${cls}">${esc(b)}</b><small class="${cls}">${esc(s)}</small></div><a class="btn ghost" href="#/files/${st.id}">Cancel</a><button class="btn primary" data-stdgo ${ok ? "" : "disabled"}>Standardize</button></div>`;
    if (!pickedOK(pk)) return foot("No sound left", "Keep at least one audio track to standardize.", false, "warnc");
    // the engine's answer for exactly this choice once it's back; until then the page's own reading
    const r = st.srv && st.srv.key === planKey(pk) ? st.srv : null;
    const needed = r ? r.needs_standardize : pickedNeeded(pk);
    if (!needed) return foot("Already standard", "Nothing to change with these tracks.", false);
    const size = info.size || 0, free = info.free_bytes || 0;
    const secs = r ? r.est_sec : size ? stdSecs(size, aacSources(pk).size, stdRate(info)) : 0;
    const need = r ? r.need_bytes : stdNeed(size);
    const short = free && need > free;
    const what = r ? r.summary : pickedSummary(pk).split(". ")[0].replace(/\.$/, "");
    const line = [secs ? `About ${dur(secs)}` : "", need ? `needs ${bytes(need)}` : "", free ? `${bytes(free)} free` : ""].filter(Boolean).join(" · ");
    return foot(what, short ? `Not enough space: needs ${bytes(need)}, ${bytes(free)} free` : line, !short, short ? "warnc" : "");
  }
  function drawStdFoot() { const f = $("#stdfoot"); if (f && std?.pk) f.innerHTML = stdFootHTML(std); }
  // asks the engine what this exact choice does (a quarter-second after the last tick)
  function refreshStd(st) {
    clearTimeout(st.t);
    st.t = setTimeout(async () => {
      if (!pickedOK(st.pk)) return;
      const tp = trackPlan(st.pk), key = planKey(st.pk);
      const r = await api(`/api/manager/tracks/${encodeURIComponent(st.id)}${tp ? `?audio=${tp.audio.join(",")}&subs=${tp.subs.join(",")}` : ""}`);
      if (std !== st || r.error) return;
      r.key = key; st.srv = r; drawStdFoot();
    }, 250);
  }
  async function submitStd(btn) {
    const st = std; if (!st?.pk || !pickedOK(st.pk)) return;
    btn.disabled = true;
    const r = await api("/api/manager/standardize", { id: st.id, tracks: trackPlan(st.pk) });
    if (r.error) { note(r.error, true); btn.disabled = false; return; }
    note(`Standardizing ${st.name}`); loadTitles();
    location.hash = "#/downloads";
  }

  // ---------- Settings › Server ----------
  // How the server is doing as figures; then what can be set: its name, folder and TMDB key, how downloads run;
  // then the apps to install and the tools it uses. Only the figures refresh; nothing a person is typing in.
  async function loadTools() {
    const t = await api("/api/tools");
    if (!t.error) { TOOLS = t.tools || []; if (on(srvPane)) drawTools(); }
  }
  async function loadApps() {
    const [tv, phone] = await Promise.all([api("/api/v1/app"), api("/api/v1/phone-app")]);
    const el = $("#apps"); if (!el) return;
    el.innerHTML = [["TV app", "Tv", "/api/v1/app.apk", "media-core.apk", tv], ["Phone app", "Phone", "/api/v1/phone-app.apk", "media-core-phone.apk", phone]]
      .map(([name, ic, href, file, a]) => `<div class="line"><span class="devic">${icon(ic)}</span><div class="line-t"><b>${name}</b><small>${a?.version_name ? `Version ${esc(a.version_name)}` : "No build yet"}</small></div>
        ${a?.version_name ? `<a class="btn sm" href="${href}" download="${file}">${icon("Download")}Get</a>` : ""}</div>`).join("");
  }
  function serverTab(pane) {
    srvPane = pane;
    pane.innerHTML = `<section id="health"><div class="empty"><div class="spin"></div></div></section>
      <section class="group" id="cfgbox"></section>
      <section class="group"><h2 class="grouph">Downloads</h2><div id="dlprefs"></div></section>
      <section class="group"><h2 class="grouph">Apps</h2><div id="apps"></div></section>
      <section class="group"><h2 class="grouph">Tools<span class="grow"></span><button class="linkbtn" data-recheck>Check again</button></h2><div id="tools"></div></section>`;
    pane.onclick = e => {
      const set = e.target.closest("[data-set]");
      if (set) { setSetting(set.dataset.set, +set.dataset.v); return; }
      const cp = e.target.closest("[data-copy]");
      if (cp) { navigator.clipboard?.writeText(cp.dataset.copy).then(() => note("Copied"), () => note("Select the command and copy it", true)); return; }
      if (e.target.closest("[data-recheck]")) { TOOLS = null; drawTools(); loadTools(); }
    };
    loadSystem(); loadTools(); loadApps(); drawConfig(); drawDlPrefs(); drawTools();
    clearInterval(sysT);
    sysT = setInterval(() => on(srvPane) ? loadSystem() : clearInterval(sysT), 10000);
  }
  function drawHealth() {
    const el = $("#health"); if (!el || !SYS) return;
    const up = SYS.uptime_s >= 2 * 86400 ? plural(Math.floor(SYS.uptime_s / 86400), "day") : dur(SYS.uptime_s);
    const load = SYS.cores ? Math.min(100, Math.round(SYS.load / SYS.cores * 100)) : null;
    const memUsed = SYS.mem_total ? 1 - SYS.mem_avail / SYS.mem_total : null;
    const gauge = (v, k, f, cls = "") => `<div class="gauge ${cls}"><div class="g-v fig">${esc(v)}</div><div class="g-k">${esc(k)}</div>${f != null ? `<span class="meter thin"><i style="width:${Math.round(f * 100)}%"></i></span>` : ""}</div>`;
    const since = SYS.backup_at ? Date.now() / 1000 - SYS.backup_at : -1;
    const backup = since < 0 ? "None yet" : since < 90 ? "Just now" : since < 3600 ? `${Math.round(since / 60)} min ago` : since < 86400 ? `${Math.round(since / 3600)} h ago` : ago(SYS.backup_at);
    const now = SYS.now || [];
    const html = `<div class="gauges">
        ${load != null ? gauge(`${load}%`, "Processor", load / 100, load > 85 ? "hot" : "") : ""}
        ${SYS.temp_c ? gauge(`${Math.round(SYS.temp_c)}°C`, "Temperature", null, SYS.temp_c > 80 ? "hot" : "") : ""}
        ${gauge(bytes(SYS.mem_avail), "Memory free", memUsed)}
        ${gauge(backup, "Last backup", null, SYS.backup_at ? "" : "hot")}
        ${gauge(SYS.aria2 ? "Running" : "Stopped", "Downloader", null, SYS.aria2 ? "" : "hot")}
        ${gauge(up, "Up for")}</div>
      ${now.length ? `<p class="nowline"><span class="pulse"></span>${now.map(n => `<span><b>${esc(n.title)}</b>${n.device ? ` on ${esc(n.device)}` : ""}</span>`).join(", ")}</p>` : ""}`;
    if (el._h !== html) { el._h = html; el.innerHTML = html; }
  }
  function drawDlPrefs() {
    const el = $("#dlprefs"); if (!el || !S) return;
    const s = S.settings, seg = (key, vals) => `<div class="seg" role="radiogroup">${vals.map(([v, l]) => `<button role="radio" aria-checked="${s[key] === v}" data-set="${key}" data-v="${v}" class="${s[key] === v ? "on" : ""}">${l}</button>`).join("")}</div>`;
    const html = `<div class="line"><div class="line-t"><b>Speed limit</b><small>In MB/s, for all downloads together</small></div>${seg("limit_mbps", [[0, "None"], [5, "5"], [10, "10"], [20, "20"]])}</div>
      <div class="line"><div class="line-t"><b>At once</b><small>The rest wait their turn</small></div>${seg("max_concurrent", [[1, "1"], [2, "2"], [3, "3"]])}</div>`;
    if (el._h !== html) { el._h = html; el.innerHTML = html; }
  }
  function drawTools() {
    const el = $("#tools"); if (!el) return;
    el.innerHTML = !TOOLS ? `<div class="line"><div class="spin sm"></div></div>` : TOOLS.map(x => `<div class="line"><span class="dot ${x.found ? "ok" : "no"}"></span><div class="line-t"><b class="mono">${esc(x.id)}</b><small>${esc(x.feature)}${x.note ? ` · ${esc(x.note)}` : ""}</small></div>
      ${x.found ? `<span class="t3">Installed</span>` : `<span class="inline"><code class="cmd">${esc(x.install)}</code><button class="btn sm" data-copy="${esc(x.install)}">Copy</button></span>`}</div>`).join("");
  }
  async function setSetting(key, val) {
    const r = await api("/api/settings", { [key]: val });
    if (r.error) note(r.error, true); else { S.settings = r; drawDlPrefs(); note("Saved"); }
  }
  // the server's name, its library folder and the TMDB key; saving may restart it for a second
  async function drawConfig() {
    const box = $("#cfgbox"); if (!box) return;
    const c = CFG = await api("/api/setup/config");
    if (!on(box)) return;
    if (c.error) { box.innerHTML = `<h2 class="grouph">Server</h2>${warnBox(c.error)}`; return; }
    const missing = Object.entries(c.folders || {}).filter(([, ok]) => !ok).map(([f]) => f);
    const libNote = c.temporary ? "Fixed for a temporary server" : c.library_problem ? esc(c.library_problem)
      : missing.length ? `${esc(missing.join(", "))} ${missing.length > 1 ? "aren't" : "isn't"} there yet` : "Movies, TV Shows and Music are there";
    box.innerHTML = `<h2 class="grouph">Server</h2><form id="cfg">
      <label class="line"><div class="line-t"><b>Name</b><small>What the apps call it</small></div><input class="field" id="sname" value="${esc(c.name)}" maxlength="60"></label>
      <label class="line"><div class="line-t"><b>Library folder</b><small>${libNote}</small></div><input class="field mono" id="lib" value="${esc(c.library)}" spellcheck="false" ${c.temporary ? "disabled" : ""}></label>
      ${missing.length && !c.temporary ? `<label class="line"><div class="line-t"><b>Make the missing folders</b><small>${esc(missing.join(", "))}</small></div><input type="checkbox" class="check" id="mk" checked></label>` : ""}
      <label class="line"><div class="line-t"><b>TMDB key</b><small>${c.tmdb ? "Saved. Paste a new one to replace it." : `Free at <a href="https://www.themoviedb.org/settings/api" target="_blank" rel="noopener">themoviedb.org</a>. Without it, titles have no posters.`}</small></div>
        <input class="field mono" id="tkey" placeholder="${c.tmdb ? "••••••••••••" : "API key"}" spellcheck="false" autocomplete="off"></label>
      <div class="savebar"><span class="t3" id="err" role="alert">Saving restarts ${esc(serverName)} for a second.</span><button class="btn primary" type="submit">Save</button></div></form>`;
    $("#cfg").onsubmit = async e => {
      e.preventDefault();
      const body = { name: $("#sname").value, make_folders: !!$("#mk")?.checked };
      if (!c.temporary) body.library = $("#lib").value;
      if ($("#tkey").value.trim()) body.tmdb_key = $("#tkey").value.trim();
      const err = $("#err"); err.classList.remove("warnc"); err.textContent = "Saving…";
      const r = await api("/api/setup/config", body);
      if (r.error) { err.textContent = r.error; err.classList.add("warnc"); return; }
      if (!r.restart) { note("Saved"); drawConfig(); return; }
      err.textContent = `Restarting ${serverName}…`;
      await new Promise(ok => setTimeout(ok, 1200));
      for (let i = 0; i < 30; i++) {
        const h = await fetch("/api/v1/hello").then(x => x.ok ? x.json() : null).catch(() => null);
        if (h) { if (h.name) serverName = h.name; note("Saved"); drawConfig(); return; }
        await new Promise(ok => setTimeout(ok, 500));
      }
      err.textContent = "The server hasn't come back. On the server, check: systemctl --user status media-core-engine"; err.classList.add("warnc");
    };
  }

  return { connect, state: () => S, jobName, downloads, addLinks, libraryTab, serverTab, filePage, standardizePage };
})();
window.Manager = Manager;
