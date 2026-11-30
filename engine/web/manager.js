"use strict";
// Manager: paste a link and see what it is before it downloads, the downloads themselves, the library's files with
// where each one plays, and how the server is doing. Words and sizes follow docs/design.md.
const Manager = (() => {
  const ACTIVE = ["downloading", "processing", "converting", "paused", "queued"];
  const LIVE = ["downloading", "processing", "converting"];
  const AUDIO = /\.(flac|mp3|m4a|aac|ogg|opus|wav|alac|aiff?)$/i;

  // ---------- words ----------
  function bytes(b) {
    if (b == null) return "Unknown size";
    const u = ["B", "KB", "MB", "GB", "TB"]; let i = 0;
    while (b >= 1000 && i < u.length - 1) { b /= 1000; i++; }
    return (i < 2 ? Math.round(b) : b.toFixed(b >= 100 ? 0 : 1)) + " " + u[i];
  }
  const speed = bps => (bps / 1e6).toFixed(bps >= 1e7 ? 0 : 1) + " MB/s";
  function dur(s) {
    if (s == null || !isFinite(s)) return "";
    s = Math.round(s);
    if (s >= 3600) return `${Math.floor(s / 3600)} h ${Math.floor(s % 3600 / 60)} min`;
    if (s >= 60) return `${Math.round(s / 60)} min`;
    return `${s} s`;
  }
  function ago(t) {
    const d = new Date(t * 1000), now = new Date(), s = (now - d) / 1000;
    const hm = d.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
    if (s < 60) return "just now";
    if (d.toDateString() === now.toDateString()) return `Today, ${hm}`;
    if (s < 2 * 86400 && new Date(now - 86400e3).toDateString() === d.toDateString()) return `Yesterday, ${hm}`;
    if (s < 7 * 86400) return `${plural(Math.max(1, Math.round(s / 86400)), "day")} ago`;
    return d.toLocaleDateString(undefined, { day: "numeric", month: "short" });
  }
  const plural = (n, one, many = one + "s") => `${n} ${n === 1 ? one : many}`;
  const pad2 = n => String(Number(n) || 0).padStart(2, "0");
  const quality = m => !m ? "" : [m.res, m.hdr ? m.hdr.replace(/ \d.*$/, "") : ""].filter(Boolean).join(" ");
  const videoWord = m => !m?.vcodec ? "" : m.vcodec.replace(" Main 10", "") + (m.vbits >= 10 ? " 10-bit" : "");
  const box = m => (m?.container || "").toUpperCase();
  // where a file plays, for the browser that's asking (the engine decides: play.go)
  const DEVICES = [["here", "This browser"], ["tv", "TV"], ["phone", "Phone"]];
  const howWord = d => !d.ok ? `No. It can't show ${d.why}` : d.how === "repack" ? "Yes, repackaged as it plays" : d.how === "light" ? "Yes, by its Light copy" : "Yes";
  // one mark: a tick or a cross, then the word
  const mark = (ok, word, title = "") => `<span class="plays ${ok ? "" : "no"}" ${title ? `title="${esc(title)}"` : ""}>${icon(ok ? "Ok" : "No")}${esc(word)}</span>`;
  // a file on this device, for a list row
  const playsHere = f => f.on?.here ? mark(f.on.here.ok, f.on.here.ok ? "Plays here" : "Not in this browser", howWord(f.on.here)) : "";
  // a file on all three, in a line (a checked link) or as rows (a title's sheet)
  const playsLine = on => on ? `<div class="playson">${DEVICES.map(([k, l]) => on[k] ? mark(on[k].ok, l, howWord(on[k])) : "").join("")}</div>` : "";
  const playsRows = on => on ? `<div class="group"><div class="caption">Plays on</div>${DEVICES.map(([k, l]) => on[k]
    ? `<div class="spec onrow"><span>${mark(on[k].ok, l)}</span><span class="${on[k].ok ? "" : "warnc"}">${esc(howWord(on[k]))}</span></div>` : "").join("")}</div>` : "";
  const probeLink = async url => api(`/api/probe?can=${await browserCan}`, { url });
  const facts = (...rows) => `<div class="mfacts">${rows.filter(r => r[1]).map(([k, v]) => `<div><div class="caption mut">${k}</div><div class="label fig">${esc(v)}</div></div>`).join("")}</div>`;
  const mediaFacts = (m, size) => facts(["Quality", quality(m)], ["Video", videoWord(m)], ["File", box(m)], ["Audio", m?.audio || ""],
    ["Length", m?.dur ? dur(m.dur) : ""], ["Size", size != null ? bytes(size) : ""]);
  const downloadTime = sizeB => sizeB && S?.settings ? dur(sizeB / (S.settings.avg_bps > 1e5 ? S.settings.avg_bps : 3.5e6)) : "";
  // standardizing, as the engine estimates it (estimateStdSec in standardize.go): bytes of copying a second,
  // each Stereo AAC copy half as much again; and the room it needs (stdNeedBytes)
  const stdRate = p => p?.std_bps > 0 ? p.std_bps : S?.settings?.avg_std_bps > 0 ? S.settings.avg_std_bps : 35e6;
  const stdSecs = (size, aac, rate) => Math.max(5, size * (1 + .5 * aac) / rate);
  const stdNeed = b => b + Math.min(Math.max(b / 10, 50 * 2 ** 20), 2 ** 30);
  const pill = (word, cls = "") => `<span class="pill ${cls}">${esc(word)}</span>`;
  const est = (k, v, sub = "", cls = "") => `<div class="mest-c ${cls}"><div class="caption mut">${esc(k)}</div><div class="label fig">${esc(v)}</div>${sub ? `<div class="meta mut">${esc(sub)}</div>` : ""}</div>`;

  // a question: ask({title, text, input, buttons:[{label, value, cls}]}) -> {value, input}
  function ask({ title, text = "", html = "", input = false, buttons }) {
    return new Promise(res => {
      const scrim = document.createElement("div"); scrim.className = "scrim"; scrim.style.zIndex = 40;
      const d = document.createElement("div"); d.className = "ask";
      d.innerHTML = `<div class="title">${esc(title)}</div>${text ? `<p class="body mut" style="margin-top:.8rem">${esc(text)}</p>` : ""}${html}
        ${input ? `<input class="mlink" type="text" inputmode="url" placeholder="https://…" autocomplete="off" autocapitalize="off" spellcheck="false">` : ""}
        <div class="btns">${buttons.map((b, i) => `<button class="word ${b.cls || ""}" data-i="${i}">${esc(b.label)}</button>`).join("")}</div>`;
      document.body.append(scrim, d);
      const inp = $("input", d);
      const leave = () => done("");
      const done = value => { scrim.remove(); d.remove(); removeEventListener("keydown", key, true); removeEventListener("hashchange", leave); res({ value, input: inp ? inp.value.trim() : "" }); };
      addEventListener("hashchange", leave);
      const key = e => { if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); done(""); } if (e.key === "Enter" && inp && document.activeElement === inp) { e.preventDefault(); done(buttons[buttons.length - 1].value); } };
      addEventListener("keydown", key, true);
      scrim.onclick = () => done("");
      d.onclick = e => { const b = e.target.closest("[data-i]"); if (b) done(buttons[+b.dataset.i].value); };
      (inp || $(`[data-i="${buttons.length - 1}"]`, d)).focus();
    });
  }

  // ---------- live state ----------
  let S = null, online = false, tab = "downloads", es = null, pollT = 0, lastDone = null;
  let TITLES = null, SYS = null, LIB = null, sysT = 0;
  const openJobs = new Set();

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

  // something is downloading or being worked on: the tab carries a dot
  const busy = () => !!S && S.jobs.some(j => LIVE.includes(j.state));
  function changed() {
    const t = $("#mgrTab");
    if (t) { const on = busy(); if (t._b !== on) { t._b = on; t.innerHTML = (on ? `<i class="dot"></i>` : "") + "Manager"; } }
    if (route.key !== "manager") return;
    const nDone = S ? S.jobs.filter(j => j.state === "done").length : 0;
    if (lastDone !== null && nDone !== lastDone) loadTitles();
    lastDone = nDone;
    render();
  }

  async function loadTitles() {
    const r = await webAPI("/api/manager/titles");
    if (!r.error) { TITLES = r.titles || []; render(); }
  }
  async function loadSystem() {
    const [r, tv, phone] = await Promise.all([api("/api/system"), api("/api/v1/app"), api("/api/v1/phone-app")]);
    if (!r.error) { SYS = r; SYS.apps = [["TV app", "/api/v1/app.apk", "media-core.apk", tv], ["Phone app", "/api/v1/phone-app.apk", "media-core-phone.apk", phone]]; if (tab === "system") render(); }
  }

  // ---------- the page ----------
  function page() {
    show(tabs("Manager") + `<div class="addpage">
      <form class="paste" id="drop"><textarea id="links" rows="1" placeholder="Paste a link to check it before it downloads" aria-label="Download links" autocomplete="off" autocapitalize="off" spellcheck="false"></textarea><button class="word" type="submit">Check</button></form>
      <div id="banner" class="warn" hidden></div>
      <section id="probes"></section>
      <nav class="subtabs">${[["downloads", "Downloads"], ["library", "Library"], ["system", "System"]].map(([k, l]) => `<button class="kind" data-t="${k}">${l}<span id="n-${k}" class="mut fig"></span></button>`).join("")}</nav>
      <section id="body" aria-live="polite"></section></div>`);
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
    const fromHash = location.hash.split("/")[2];
    if (["downloads", "library", "system"].includes(fromHash)) tab = fromHash;
    for (const b of $$(".subtabs [data-t]")) b.onclick = () => {
      tab = b.dataset.t; $("#body").innerHTML = ""; $("#body")._k = ""; enter(); render();
      history.replaceState(null, "", tab === "downloads" ? "#/manager" : `#/manager/${tab}`);
    };
    $("#body").addEventListener("click", bodyClick);
    $("#body").addEventListener("input", e => { if (e.target.id === "libQ") { query = e.target.value.trim().toLowerCase(); drawLibrary(); } });
    $("#body").addEventListener("change", e => { if (e.target.id === "libSort") { sort = e.target.value; drawLibrary(); } });
    if (window.sharedLinks) { ta.value = window.sharedLinks; window.sharedLinks = ""; grow(); check(grow); }
    else if (!matchMedia("(pointer:coarse)").matches) ta.focus();
    loadTitles(); enter(); render();
  }
  function enter() {
    clearInterval(sysT);
    if (tab === "system") { loadSystem(); sysT = setInterval(() => route.key === "manager" && tab === "system" ? loadSystem() : clearInterval(sysT), 10000); }
    if (tab === "library" && sec === "music") loadMusic();
  }

  function render() {
    const body = $("#body"); if (!body) return;
    for (const b of $$(".subtabs [data-t]")) b.classList.toggle("on", b.dataset.t === tab);
    const act = S ? S.jobs.filter(j => ACTIVE.includes(j.state)) : [];
    $("#n-downloads").textContent = act.length ? ` ${act.length}` : "";
    const ban = $("#banner"), low = S?.disk_total && S.disk_free < 20e9;
    ban.hidden = !S || S.aria2_ok && !low;
    ban.textContent = !S ? "" : !S.aria2_ok ? `The downloader (aria2) isn't answering. ${serverLabel()} is restarting it, and downloads carry on by themselves.`
      : low ? `Only ${bytes(S.disk_free)} left on the library disk. Library, biggest first, shows what's taking the space.` : "";
    if (tab === "downloads") drawJobs(body, act);
    else if (tab === "library") drawLibrary();
    else drawSystem();
  }

  // ---------- downloads ----------
  function planTitle(p, fallback) {
    p = p || {};
    let t = fallback || "Download";
    if (p.kind === "movie" && p.title) t = p.title + (p.year ? ` (${p.year})` : "");
    else if (p.kind === "tv" && p.title) t = p.title + " · " + (p.episode !== "" && p.episode != null ? `S${pad2(p.season || 1)}E${pad2(p.episode)}` : `Season ${Number(p.season) || 1}`);
    else if (p.kind === "music") t = p.title || "Music";
    if (p.light) t += " · Light copy";
    if (p.standardize) t += " · Standardize";
    return t;
  }
  function posterFor(j) {
    if (!TITLES) return "";
    const dest = j.plan?.light ? j.plan.into : j.dest || "";
    const t = TITLES.find(t => t.poster && dest && (dest === t.path || dest.startsWith(t.path + "/")));
    return t ? img(t.poster, "w185") : "";
  }
  function drawJobs(body, act) {
    if (!S) { body.innerHTML = `<div class="empty">${online ? "" : "Connecting"}</div>`; return; }
    const rank = j => LIVE.includes(j.state) ? 0 : j.state === "paused" ? 1 : 2;
    const list = act.sort((a, b) => rank(a) - rank(b) || (a.state === "queued" ? a.queue_pos - b.queue_pos : a.created - b.created));
    const hist = S.jobs.filter(j => !ACTIVE.includes(j.state)).sort((a, b) => (b.finished || b.updated) - (a.finished || a.updated));
    if (body._k !== "jobs") { body._k = "jobs"; body.innerHTML = `<div id="active"></div><div id="hist"></div>`; }
    const fill = (el, jobs) => {
      $(".empty", el)?.remove();
      const keep = new Set(jobs.map(j => j.id));
      for (const r of $$(".lrow", el)) if (!keep.has(r.dataset.id)) r.remove();
      let prev = null;
      for (const j of jobs) {
        let r = el.querySelector(`.lrow[data-id="${j.id}"]`);
        const html = jobHTML(j);
        if (!r) { r = document.createElement("article"); r.dataset.id = j.id; r.className = "lrow wrap"; }
        if (r._html !== html) { r.innerHTML = html; r._html = html; }
        const want = prev ? prev.nextSibling : el.querySelector(".lrow");
        if (r !== want) el.insertBefore(r, want);
        prev = r;
      }
    };
    const a = $("#active"), h = $("#hist");
    if (!list.length) { a.innerHTML = `<div class="empty">Nothing downloading. Paste a link above: it lands in the library, named and sorted.</div>`; }
    else fill(a, list);
    if (!hist.length) h.innerHTML = "";
    else {
      if (!$(".msec", h)) h.innerHTML = `<div class="msec"><span class="caption mut">Finished</span><button class="kind mut" data-clear>Clear</button></div>`;
      fill(h, hist);
    }
  }
  // one status word per job, in a pill: what it's doing now, not what it did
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
      default: return ["Cancelled", "ok"];
    }
  }
  function jobHTML(j) {
    const total = j.total_bytes || j.size;
    const name = planTitle(j.plan, (j.dest || "").split("/").pop() || j.filename);
    const [word, cls] = jobStatus(j);
    let sub = [], right = "", bar = "";
    if (j.state === "downloading") {
      if (j.speed_bps) sub.push(speed(j.speed_bps));
      if (j.eta_s) sub.push(`${dur(j.eta_s)} left`);
      right = j.done_bytes ? `${bytes(j.done_bytes)} of ${bytes(total)}` : bytes(total);
      bar = j.progress || 0;
    } else if (j.state === "queued" || j.state === "paused") {
      if (j.plan?.light && j.state === "queued") sub.push("Starts after the film");
      if (j.state === "queued" && total && !j.plan?.light) sub.push(`About ${downloadTime(total - (j.done_bytes || 0))} to download`);
      right = j.done_bytes ? `${j.progress}%` : bytes(total);
      if (j.done_bytes) bar = j.progress || 0;
    } else if (j.state === "processing" || j.state === "converting") {
      if (word === "Queued") {
        sub.push("Waits for the job before it");
        // a guess before it runs: most files that need it get one Stereo AAC copy
        if (total) sub.push(`about ${dur(stdSecs(total, 1, stdRate()))}`);
      } else {
        if (j.phase && !j.phase.toLowerCase().startsWith(word.toLowerCase())) sub.push(j.phase);
        if (j.eta_s) sub.push(`${dur(j.eta_s)} left`);
      }
      right = j.progress ? `${j.progress}%` : "";
      if (j.progress) bar = j.progress;
    } else {
      sub.push(ago(j.finished || j.updated));
      if (j.state === "done" && j.started && j.finished > j.started) sub.push(`took ${dur(j.finished - j.started)}`);
      right = j.state === "done" ? bytes(total) : "";
    }
    const b = (act, ic, label) => `<button class="tool" data-act="${act}" title="${label}" aria-label="${label}">${icon(ic)}</button>`;
    const acts = [];
    if (j.state === "downloading") acts.push(b("pause", "Pause", "Pause"));
    if (j.state === "queued" && j.gid) acts.push(b("top", "SkipNext", "Download next"));
    if (j.state === "paused") acts.push(b("resume", "Play", "Resume"));
    if (["failed", "cancelled"].includes(j.state)) { acts.push(b("retry", "Retry", "Try again")); if (j.url) acts.push(b("newlink", "Link", "Use a fresh link")); }
    acts.push(ACTIVE.includes(j.state) ? b("cancel", "Close", "Cancel") : b("remove", "Close", "Remove from the list"));
    const msg = j.state === "failed" && j.message ? `<div class="warn more">${esc(j.message.replace(/^Failed: /, ""))}</div>` : "";
    const more = openJobs.has(j.id) ? `<div class="more"><div>${esc(j.filename || "")}</div>${j.dest ? `<div>Into ${esc(j.dest)}</div>` : ""}${j.url ? `<div>From ${esc(j.url)}</div>` : ""}
        <pre>${esc((j.log || []).join("\n"))}</pre></div>` : "";
    const pic = posterFor(j);
    return `<div class="thumb">${pic ? `<img src="${esc(pic)}" alt="" loading="lazy">` : ""}</div>
      <div class="main"><div class="jtop">${pill(word, cls)}<span class="label one title1">${esc(name)}</span></div>${sub.length ? `<div class="meta sub one">${sub.map(esc).join(" · ")}</div>` : ""}
        ${bar !== "" ? `<div class="jobbar"><i style="width:${bar}%"></i></div>` : ""}</div>
      ${right ? `<div class="meta size fig">${esc(right)}</div>` : ""}<div class="acts">${acts.join("")}</div>${msg}${more}`;
  }
  async function jobClick(e, row) {
    const id = row.dataset.id, btn = e.target.closest("button[data-act]");
    if (!btn) { openJobs.has(id) ? openJobs.delete(id) : openJobs.add(id); render(); return; }
    const j = S.jobs.find(x => x.id === id);
    let act = btn.dataset.act, body = {};
    if (act === "cancel") {
      const working = j.state === "processing" || j.state === "converting";
      const r = await ask({ title: "Cancel this?", text: working ? "This stops the work on it. Try again picks it up later." : "Keep what's downloaded to resume later, or delete it.", buttons: [
        { label: "Keep going", value: "" },
        ...(working ? [{ label: "Stop", value: "keep", cls: "danger" }] : [{ label: "Cancel and keep the part", value: "keep", cls: "danger" }, { label: "Cancel and delete it", value: "delete", cls: "danger" }])] });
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

  async function bodyClick(e) {
    const set = tab === "system" && e.target.closest("[data-set]");
    if (set) { setSetting(set.dataset.set, +set.dataset.v); return; }
    if (e.target.closest("[data-clear]")) { const r = await api("/api/clear", {}); note(`Cleared ${r.removed || 0}`); return; }
    const k = e.target.closest("[data-sec]");
    if (k) { sec = k.dataset.sec; if (sec === "music") loadMusic(); drawLibrary(); return; }
    if (e.target.closest("[data-needs]")) { needOnly = !needOnly; drawLibrary(); return; }
    const row = e.target.closest(".lrow");
    if (!row || e.target.closest(".more")) return;
    if (tab === "downloads") return jobClick(e, row);
    if (tab === "library") {
      const d = e.target.closest("[data-del]");
      if (d) { e.stopPropagation(); remove(d.dataset); return; }
      if (row.dataset.t) openSheet(row.dataset.t);
    }
  }

  // ---------- checking links ----------
  const urlsIn = text => [...new Set((text.match(/https?:\/\/[^\s<>"'`]+/g) || []).map(u => u.replace(/[.,;)\]>'"]+$/, "")))];
  async function check(grow) {
    const ta = $("#links"), urls = urlsIn(ta.value);
    if (!urls.length) { if (ta.value.trim()) note("There's no http(s) link in that"); return; }
    ta.value = ""; grow(); ta.blur();
    const cards = urls.map(u => {
      const el = document.createElement("section"); el.className = "panel"; el.innerHTML = loadingHTML(u);
      $("#probes").append(el);
      return [u, el];
    });
    allBar();
    let i = 0;
    const worker = async () => { while (i < cards.length) { const [u, el] = cards[i++]; await probeInto(u, el); } };
    await Promise.all([worker(), worker(), worker()]);
  }
  const loadingHTML = u => `<div class="facts" style="margin:0"><div class="loading s"></div><span class="one mut">Reading ${esc(u.length > 90 ? u.slice(0, 90) + "…" : u)}</span></div>`;
  // where it will play, in a sentence (the card's figures already say how long it takes)
  const verdict = p => {
    if (!p.media) return "Picture and sound details show after the download.";
    const cant = DEVICES.filter(([k]) => p.on?.[k] && !p.on[k].ok).map(([k, l]) => `${l === "This browser" ? "this browser" : "the " + l.toLowerCase()} can't show ${p.on[k].why}`);
    const fix = cant.length ? `${cant.join(", and ").replace(/^./, c => c.toUpperCase())}. A Light copy would play there. ` : "";
    const far = p.heavy ? "Away from home it needs a fast connection, or a Light copy. " : "";
    return (fix + far).trim() || "Plays everywhere as it is.";
  };

  async function probeInto(url, el) {
    const p = await probeLink(url);
    if (!p.ok) {
      el.innerHTML = `<div class="head"><div class="heading">That link didn't work</div><button class="tool" data-x aria-label="Dismiss">${icon("Close")}</button></div>
        <div class="meta mut file">${esc(url)}</div><div class="warn">${esc(p.error)}</div>
        <div class="btns" style="justify-content:flex-end"><button class="word" data-again>Try again</button></div>`;
      $("[data-x]", el).onclick = () => { el.remove(); allBar(); };
      $("[data-again]", el).onclick = () => { el.innerHTML = loadingHTML(url); probeInto(url, el); };
      allBar();
      return;
    }
    el._probe = p; el._kind = p.plan.kind; el._light = null; el._wantLight = false;
    drawProbe(el);
    allBar();
  }
  function drawProbe(el) {
    const p = el._probe, pl = p.plan, m = p.media;
    const single = el._kind === "movie" || el._kind === "tv" && planOf(el).episode !== "";
    const lightBox = p.heavy && single ? `<div class="mchoice">${optHTML("light", el._wantLight, "Add a Light copy", "A smaller version for slow connections, and for browsers that can't decode this one.")}
        ${el._wantLight ? `<input class="mlink" data-lightlink placeholder="Paste the Light copy's link" value="${esc(el._light?.url || "")}" autocomplete="off" autocapitalize="off" spellcheck="false">
        <div data-lightinfo>${lightInfo(el)}</div>` : ""}</div>` : "";
    const pickable = p.streams?.length && el._kind !== "music";
    if (pickable && !el._tracks) el._tracks = newPicker(p.streams);
    const trackBox = pickable ? `<div class="mchoice"><div class="mfold"><div class="mfold-t"><span class="label">Audio &amp; subtitles</span><span class="meta mut" data-trsum>${esc(pickedShort(el._tracks))}</span></div>
        <button type="button" class="word" data-trk aria-expanded="${!!el._trkOpen}">${el._trkOpen ? "Done" : "Choose tracks"}</button></div>${el._trkOpen ? `<div class="mtracks" data-tracks></div>` : ""}</div>` : "";
    el.innerHTML = `<div class="head"><div class="heading" data-title></div><button class="tool" data-x aria-label="Dismiss" title="Dismiss">${icon("Close")}</button></div>
      <div class="mest" data-est>${probeEstHTML(el)}</div>
      ${m ? mediaFacts(m, null) : ""}
      ${playsLine(p.on)}
      <p class="meta mut mline">${verdict(p)}</p>
      ${(p.warnings || []).map(w => `<div class="warn">${esc(w)}</div>`).join("")}
      <div class="mline meta mut"><span data-dest></span> <button class="kind mut medit" data-edit>${el._edit ? "Done" : "Change"}</button></div>
      <div data-fields ${el._edit ? "" : "hidden"}>
        <div class="kinds" data-kind><button type="button" class="kind" data-v="movie">Film</button><button type="button" class="kind" data-v="tv">Show</button><button type="button" class="kind" data-v="music">Music</button></div>
        <div class="fields">
          <label class="c4" data-f="title"><span></span><input name="title" autocomplete="off"></label>
          <label class="c2" data-f="year">Year<input name="year" inputmode="numeric" autocomplete="off"></label>
          <label class="c3" data-f="season">Season<input name="season" inputmode="numeric" autocomplete="off"></label>
          <label class="c3" data-f="episode">Episode (blank for a whole season)<input name="episode" inputmode="numeric" autocomplete="off"></label>
        </div></div>
      ${trackBox}
      ${lightBox}
      <div class="btns" style="justify-content:flex-end"><button class="play" data-go></button></div>`;
    const vals = el._vals || pl;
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
      if (o.dataset.opt === "light") { el._wantLight = !el._wantLight; }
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
  // the card's figures and its button follow every change: the kind, the tracks, the Light copy
  function drawEst(el) {
    const box = $("[data-est]", el); if (box) box.innerHTML = probeEstHTML(el);
    const go = $("[data-go]", el), p = el._probe; if (!go) return;
    const pk = el._kind !== "music" && p.streams?.length ? el._tracks : null;
    const both = el._wantLight && el._light?.probe;
    go.disabled = !!pk && !pickedOK(pk);
    go.textContent = both ? `Download both · ${bytes((p.size || 0) + (el._light.probe.size || 0))}` : p.size != null ? `Download · ${bytes(p.size)}` : "Download";
  }
  // before it downloads: how big, how long, what happens after, and whether it fits
  function probeEstHTML(el) {
    const p = el._probe, size = p.size, light = el._wantLight && el._light?.probe?.size || 0;
    if (size == null) return est("Size", "Unknown", "Read once it starts");
    const pk = el._kind !== "music" && p.streams?.length ? el._tracks : null;
    let after = ["Nothing to do", "Already standard"], stdS = 0;
    if (el._kind === "music") after = ["Sorted", "Into Music, by its tags"];
    else if (!p.streams?.length) after = ["After it lands", p.plan?.archive ? "Unpacked, then checked" : "Tracks are read then"];
    else if (pk && !pickedOK(pk)) after = ["Blocked", "Keep an audio track"];
    else {
      const tp = trackPlan(pk);
      // the engine's own estimate while every track is kept; a hand-made choice is re-estimated here
      const aac = tp ? aacSources(pk).size : p.std_aac || 0;
      stdS = tp ? (pickedNeeded(pk) ? stdSecs(size, aac, stdRate(p)) : 0) : p.std_est_sec || 0;
      if (stdS) after = [`About ${dur(stdS)}`, aac ? `Adds ${aac === 1 ? "a Stereo AAC track" : `${aac} Stereo AAC tracks`}` : "Tidies the tracks"];
    }
    const need = size + light + (stdS ? stdNeed(size) : 0);
    const free = p.free_bytes || (p.free_gb ? p.free_gb * 1e9 : 0);
    const short = free && need > free - 5e9;
    return est("Size", bytes(size + light), light ? "Film and Light copy" : p.resumable ? "Resumes if it drops" : "Restarts if it drops")
      + est("Download", `About ${downloadTime(size + light) || "—"}`, S?.settings?.avg_bps > 1e5 ? `At ${speed(S.settings.avg_bps)}` : "At a typical speed")
      + est("Standardize", after[0], after[1], pk && !pickedOK(pk) ? "bad" : "")
      + est("Space", `${bytes(need)} needed`, free ? `${bytes(free)} free` : "", short ? "bad" : "");
  }
  const optHTML = (key, on, name, detail) => `<button type="button" class="opt mopt" data-opt="${key}" aria-pressed="${on}"><span class="tick">${on ? icon("Check") : ""}</span><span class="name">${esc(name)}</span></button>
    ${detail ? `<div class="meta mut optd">${detail}</div>` : ""}`;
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
    const on = kept(pk, s), tags = [];
    if (s.default) tags.push(pill("Default"));
    if (s.forced) tags.push(pill("Forced"));
    if (s.sdh) tags.push(pill("SDH"));
    if (isCommentary(s)) tags.push(pill("Commentary"));
    if (on && adds.has(s.index)) tags.push(pill("+ Stereo AAC", "add"));
    return `<button type="button" class="mtrk ${on ? "" : "off"}" data-tr="${s.type === "audio" ? "a" : "s"}" data-ix="${s.index}" aria-pressed="${on}">
      <span class="tick">${on ? icon("Check") : ""}</span>
      <span class="mtrk-b"><span class="mtrk-n"><span class="one">${esc(trackName(s))}</span>${tags.join("")}</span>
        <span class="mtrk-d one">${esc(on ? trackDesc(s) : "Left out")}</span></span></button>`;
  }
  function tracksHTML(pk) {
    const a = tracksOf(pk, "audio"), su = tracksOf(pk, "subtitle"), adds = aacSources(pk);
    const pics = su.filter(s => s.picture).length;
    const bulk = opts => `<span class="mbulk">${opts.map(([v, l]) => `<button type="button" class="kind mut" data-bulk="${v}">${l}</button>`).join("")}</span>`;
    const cap = (word, set, list, extra) => `<div class="mtcap"><span class="caption mut">${word} <span class="fig">· ${set.size} of ${list.length} kept</span></span>${extra}</div>`;
    return `${a.length ? cap("Audio", pk.audio, a, a.length > 1 ? bulk([["a:all", "All"]]) : "") + `<div class="mtlist">${a.map(s => trackRow(pk, s, adds)).join("")}</div>` : ""}
      ${su.length ? cap("Subtitles", pk.subs, su, bulk([["s:all", "All"], ...(pics && pics < su.length ? [["s:text", "Text only"]] : []), ["s:none", "None"]])) + `<div class="mtlist">${su.map(s => trackRow(pk, s, adds)).join("")}</div>` : ""}
      ${!a.length && !su.length ? `<p class="meta mut mline">This file has no audio or subtitle tracks to choose from.</p>` : ""}
      ${pickedOK(pk) ? `<p class="meta mut mline">${esc(pickedSummary(pk))}</p>` : `<div class="warn mline">Keep at least one audio track, or there's no sound.</div>`}`;
  }
  // draws the picker into box and keeps it live; changed(pk) runs after every tick
  function drawTracks(box, pk, changed) {
    box.innerHTML = tracksHTML(pk);
    box.onclick = e => {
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
      drawTracks(box, pk, changed);
      if (b) $(`[data-ix="${b.dataset.ix}"][data-tr="${b.dataset.tr}"]`, box)?.focus();
      changed?.(pk);
    };
  }
  function lightInfo(el) {
    const l = el._light;
    if (!l) return "";
    if (l.loading) return `<div class="facts mline"><div class="loading s"></div><span class="mut meta">Reading the link</span></div>`;
    if (l.error) return `<div class="warn">${esc(l.error)}</div>`;
    const p = l.probe, m = p.media, film = el._probe.media;
    let line = "Details show after the download. It has to run as long as the film, or it's removed.";
    if (m) line = film?.dur && m.dur && Math.abs(film.dur - m.dur) <= 2 ? "Same length as the film. Downloads right after it." : "Downloads right after the film.";
    return `${m ? mediaFacts(m, p.size) : facts(["Size", bytes(p.size)])}<p class="meta mut mline">${line}</p>`;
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
    $("[data-f=title]", el).className = k === "movie" ? "c4" : "c6";
    $("[data-f=title] span", el).textContent = k === "music" ? "Artist (blank to read it from the tags)" : k === "tv" ? "Show" : "Title";
    $("[data-title]", el).textContent = planTitle(planOf(el), el._probe.filename).replace(" · Light copy", "");
    clearTimeout(el._t);
    el._t = setTimeout(async () => {
      const r = await api("/api/plan", { plan: planOf(el) });
      const d = $("[data-dest]", el); if (d) d.textContent = r.error ? r.error : `Goes to ${r.dest}`;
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
    note("Queued: " + (r.dest || planOf(el).title));
    tab = "downloads"; $("#body")._k = ""; history.replaceState(null, "", "#/manager"); render();
    return true;
  }
  function allBar() {
    const bx = $("#probes"); if (!bx) return;
    $(".allbar", bx)?.remove();
    const ready = $$(".panel", bx).filter(el => el._probe);
    if (ready.length < 2) return;
    const bar = document.createElement("div");
    bar.className = "btns allbar"; bar.style.justifyContent = "flex-end";
    bar.innerHTML = `<button class="play">Download all ${ready.length}</button>`;
    $("button", bar).onclick = async () => { for (const el of ready) if (!(await queue(el))) break; };
    bx.append(bar);
  }

  // ---------- library ----------
  let sec = "films", query = "", sort = "size", needOnly = false;
  async function loadMusic() {
    const r = await api("/api/library");
    if (!r.error) { LIB = r; if (tab === "library" && sec === "music") drawLibrary(); }
  }
  function titleLine(t) {
    if (t.type === "show") {
      const eps = t.episodes || [], first = eps[0]?.info || {};
      return [plural(t.seasons, "season"), plural(eps.length, "episode"), quality(first), videoWord(first), box(first)].filter(Boolean).join(" · ");
    }
    const m = t.info || {};
    return [quality(m), videoWord(m), box(m), t.light ? "has a Light copy" : ""].filter(Boolean).join(" · ");
  }
  function rowPlays(t) {
    if (t.type !== "show") return playsHere(t);
    const eps = t.episodes || [], n = eps.filter(e => e.on?.here?.ok).length;
    if (!eps.length) return "";
    return n === eps.length ? mark(true, "Plays here") : n ? mark(true, `${n} of ${eps.length} play here`) : mark(false, "Not in this browser");
  }
  // no AAC track yet: phones and browsers have no sound that plays until it's standardized
  const needsAAC = t => t.type === "show" ? (t.episodes || []).filter(e => e.needs_std).length : t.needs_std ? 1 : 0;
  function drawLibrary() {
    const body = $("#body"); if (!body || tab !== "library") return;
    if (body._k !== "lib") {
      body._k = "lib";
      body.innerHTML = `<div class="libbar"><div class="kinds" style="margin:0">${[["films", "Films"], ["shows", "Shows"], ["music", "Music"]].map(([v, l]) => `<button class="kind" data-sec="${v}">${l}</button>`).join("")}</div>
        <button type="button" class="fchip" data-needs aria-pressed="${needOnly}">Needs AAC<span class="fig" data-needn></span></button>
        <label class="query">${icon("Search")}<input id="libQ" type="search" placeholder="Search" autocomplete="off" spellcheck="false" value="${esc(query)}"></label>
        <select id="libSort" aria-label="Sort"><option value="size">Biggest first</option><option value="added">Newest first</option><option value="name">A–Z</option></select></div>
        <div id="libList"></div>`;
      $("#libSort").value = sort;
    }
    for (const b of $$("[data-sec]", body)) b.classList.toggle("on", b.dataset.sec === sec);
    const chip = $("[data-needs]", body), list = $("#libList");
    chip.hidden = sec === "music";
    chip.setAttribute("aria-pressed", needOnly);
    if (sec === "music") return drawMusic(list);
    if (!TITLES) { list.innerHTML = `<div class="empty">Loading</div>`; return; }
    const want = sec === "films" ? "movie" : "show";
    const ofKind = TITLES.filter(t => t.type === want), nNeed = ofKind.filter(needsAAC).length;
    $("[data-needn]", body).textContent = nNeed ? ` ${nNeed}` : "";
    const items = ofKind.filter(t => (!query || t.title.toLowerCase().includes(query)) && (!needOnly || needsAAC(t)))
      .sort((a, b) => sort === "size" ? b.size - a.size : sort === "name" ? a.title.localeCompare(b.title) : b.added - a.added);
    const badge = t => { const n = needsAAC(t); return !n ? "" : pill(t.type === "show" && n < (t.episodes || []).length ? `Needs AAC · ${n}` : "Needs AAC", "need"); };
    list.innerHTML = !items.length ? `<div class="empty">${query ? `Nothing here matches “${esc(query)}”.` : needOnly ? "Everything here already has sound that plays on phones and browsers." : "Downloads land here once they're done."}</div>`
      : items.map(t => `<div class="lrow" data-t="${t.id}"><div class="thumb">${t.poster ? `<img src="${img(t.poster, "w185")}" alt="" loading="lazy">` : ""}</div>
        <div class="main"><div class="jtop"><span class="label one title1">${esc(t.title)}${t.year ? ` <span class="mut mw">${t.year}</span>` : ""}</span>${badge(t)}</div>
        <div class="meta sub one">${esc(t.busy ? "A job is working on this" : titleLine(t))}</div></div>${rowPlays(t)}<div class="meta size fig">${bytes(t.size)}</div></div>`).join("");
  }
  function drawMusic(list) {
    if (!LIB) { list.innerHTML = `<div class="empty">Loading</div>`; return; }
    const out = [];
    for (const n of LIB.Music?.children || []) {
      const albums = (n.children || []).filter(c => c.dir);
      for (const a of albums) out.push({ node: a, artist: n.name, title: a.name });
      if (!albums.length || n.children.some(c => !c.dir && AUDIO.test(c.name))) out.push({ node: n, artist: n.name, title: albums.length ? "Singles" : n.name });
    }
    const hits = out.filter(x => !query || (x.title + " " + x.artist).toLowerCase().includes(query))
      .sort((a, b) => sort === "size" ? b.node.size - a.node.size : sort === "name" ? a.title.localeCompare(b.title) : b.node.added - a.node.added);
    list.innerHTML = !hits.length ? `<div class="empty">No music yet.</div>` : hits.map(x => `<div class="lrow"><div class="thumb">${x.node.cover ? `<img src="/api/cover?p=${encodeURIComponent(x.node.cover)}" alt="" loading="lazy">` : ""}</div>
      <div class="main"><div class="label one title1">${esc(x.title)}</div><div class="meta sub one">${esc(x.artist)} · ${plural(x.node.files, "file")}</div></div>
      <div class="meta size fig">${bytes(x.node.size)}</div><div class="acts"><button class="tool" data-del data-path="${esc(x.node.path)}" data-name="${esc(x.title)}" data-size="${x.node.size}" title="Delete" aria-label="Delete ${esc(x.title)}">${icon("Delete")}</button></div></div>`).join("");
  }

  // one title's sheet: its file, where it plays, and what can be done with it.
  // A fixed head and foot around a body that scrolls, so a long track list never hides the button.
  let sheetId = "", sheetEp = "", sheetStd = null; // sheetStd: the standardize view, {id, name, pk?, info?, srv?, error?}
  function closeSheet() { if (sheetStd) clearTimeout(sheetStd.t); sheetId = sheetEp = ""; sheetStd = null; $("#mgrSheet")?.remove(); $("#mgrScrim")?.remove(); removeEventListener("keydown", sheetKey, true); removeEventListener("hashchange", closeSheet); }
  const sheetKey = e => { if (e.key === "Escape" && !$(".ask")) { e.preventDefault(); e.stopPropagation(); sheetStd ? (sheetStd = null, drawSheet()) : sheetEp ? (sheetEp = "", drawSheet()) : closeSheet(); } };
  function openSheet(id) {
    sheetId = id; sheetEp = ""; sheetStd = null;
    if (!$("#mgrSheet")) {
      const scrim = document.createElement("div"); scrim.className = "scrim"; scrim.id = "mgrScrim"; scrim.onclick = closeSheet;
      const s = document.createElement("aside"); s.className = "sheet msheet"; s.id = "mgrSheet"; s.tabIndex = -1;
      s.setAttribute("role", "dialog"); s.setAttribute("aria-modal", "true");
      document.body.append(scrim, s);
      addEventListener("keydown", sheetKey, true);
      addEventListener("hashchange", closeSheet); // the page under it changed
      s.addEventListener("click", sheetClick);
      s.focus();
    }
    drawSheet();
  }
  const sheetHTML = (head, body, foot = "") => `<header class="shead">${head}</header><div class="sbody">${body}</div>${foot ? `<footer class="sfoot">${foot}</footer>` : ""}`;
  const sheetHead = (inner, close) => `<div class="head"><div style="min-width:0">${inner}</div>${close}</div>`;
  const fileSpecs = (f, label = "File") => {
    const m = f.info || {};
    // named languages first; a track the file doesn't name is counted, not listed as "Unknown"
    const all = m.subs || [], langs = all.filter(l => l && l !== "Unknown"), unnamed = all.length - langs.length;
    const subs = (all.length > 6 && langs.length > 5 ? `${langs.slice(0, 5).join(", ")} and ${all.length - 5} more`
      : [...langs, unnamed ? `${unnamed} unnamed` : ""].filter(Boolean).join(", ")) + (all.length && m.pgs ? " (some as pictures)" : "");
    return `${label === "File" ? playsRows(f.on) : ""}<div class="group"><div class="caption">${label}</div>
      ${[["Quality", quality(m)], ["Video", videoWord(m)], ["File", [box(m), bytes(f.size - (f.light?.size || 0))].filter(Boolean).join(" · ")], ["Audio", (m.tracks || []).map(t => t.replace(/ · .*$/, "")).filter((t, i, a) => a.indexOf(t) === i).join(", ") || m.audio || ""],
        ["Subtitles", subs]].filter(r => r[1]).map(([k, v]) => `<div class="spec ${v.length > 34 ? "long" : ""}"><span>${k}</span><span>${esc(v)}</span></div>`).join("")}</div>
      ${f.light ? `<div class="group"><div class="caption">Light copy</div>${[["Quality", quality(f.light.info)], ["Video", videoWord(f.light.info)], ["File", `${box(f.light.info)} · ${bytes(f.light.size)}`]]
        .filter(r => r[1]).map(([k, v]) => `<div class="spec"><span>${k}</span><span>${esc(v)}</span></div>`).join("")}</div>` : ""}`;
  };
  // an action: what it does in a few words, and a calm line under it on what that means
  const actCard = (attrs, title, desc, cls = "") => `<button class="mact ${cls}" ${attrs}><span class="t">${title}</span><span class="d">${desc}</span></button>`;
  const fileActions = f => {
    if (f.busy) return `<p class="meta mut mline">A job is working on this. Downloads shows how it's going.</p>`;
    const own = f.size - (f.light?.size || 0), guess = own ? ` Takes about ${dur(stdSecs(own, f.needs_std ? 1 : 0, stdRate()))}.` : "";
    return `<div class="group sactions"><div class="caption">Actions</div>
      ${actCard(`data-a="std" data-id="${f.id}" data-name="${esc(f.name)}"`, "Standardize audio &amp; subtitles",
        f.needs_std ? `Adds a Stereo AAC track so phones and browsers have sound, and cleans up subtitles.${guess}` : "Choose which tracks to keep, or clean up subtitles. The picture is never touched.", f.needs_std ? "lead" : "")}
      ${f.heavy && !f.light ? actCard(`data-a="light" data-id="${f.id}"`, "Add a Light copy", "A smaller 1080p version for slow connections and browsers that can't decode this one.") : ""}
      ${f.light ? actCard(`data-a="unlight" data-id="${f.id}"`, "Delete the Light copy", `Frees ${bytes(f.light.size)}. Slow connections and some browsers lose it.`, "danger") : ""}
      ${actCard(`data-del data-path="${esc(f.path)}" data-name="${esc(f.name)}" data-size="${f.size}"`, "Delete", `Permanently frees ${bytes(f.size)}. There's no undo.`, "danger")}</div>`;
  };
  function drawSheet() {
    const s = $("#mgrSheet"); if (!s) return;
    const t = TITLES?.find(x => x.id === sheetId);
    if (!t) { closeSheet(); return; }
    const close = `<button class="tool" data-close aria-label="Close" title="Close">${icon("Close")}</button>`;
    if (sheetStd) { drawStd(s, t, close); return; }
    const need = f => f.needs_std ? pill("Needs AAC", "need") : "";
    if (t.type === "movie") {
      s.innerHTML = sheetHTML(sheetHead(`<h2 class="title">${esc(t.title)}</h2><div class="meta mut sh-sub">${[t.year, t.added ? "added " + ago(t.added).replace(/^[A-Z]/, c => c.toLowerCase()) : ""].filter(Boolean).map(esc).join(" · ")}${need(t)}</div>`, close),
        fileSpecs(t) + fileActions({ ...t, name: t.title }));
      return;
    }
    const ep = sheetEp && (t.episodes || []).find(e => e.id === sheetEp);
    if (ep) {
      const name = `S${pad2(ep.season)}E${pad2(ep.episode)}`;
      s.innerHTML = sheetHTML(sheetHead(`<button class="kind mut" data-back>${esc(t.title)}</button><h2 class="title sh-t">${name} · ${esc(ep.title)}</h2>${ep.needs_std ? `<div class="sh-sub">${need(ep)}</div>` : ""}`, close),
        fileSpecs(ep) + fileActions({ ...ep, name: `${t.title} ${name}` }));
      return;
    }
    const bySeason = {};
    for (const e of t.episodes || []) (bySeason[e.season] ||= []).push(e);
    s.innerHTML = sheetHTML(sheetHead(`<h2 class="title">${esc(t.title)}</h2><div class="meta mut sh-sub">${[t.year, plural((t.episodes || []).length, "episode"), bytes(t.size)].filter(Boolean).map(esc).join(" · ")}</div>`, close),
      `${Object.entries(bySeason).map(([n, eps]) => `<div class="group"><div class="caption">${n === "0" ? "Specials" : "Season " + n}</div>
        ${eps.map(e => `<button class="frow mrow" data-ep="${e.id}"><span class="name meta">${e.episode} · ${esc(e.title)}</span>${e.needs_std ? pill("Needs AAC", "need") : ""}${e.on?.here?.ok === false ? mark(false, "Not here", howWord(e.on.here)) : ""}<span class="meta size fig">${bytes(e.size)}</span></button>`).join("")}</div>`).join("")}
      <div class="group sactions"><div class="caption">Actions</div>${actCard(`data-del data-path="${esc(t.path)}" data-name="${esc(t.title)}" data-size="${t.size}"`, "Delete the show", `Permanently frees ${bytes(t.size)}. There's no undo.`, "danger")}</div>`);
  }
  // the sheet's standardize view: the file's tracks, ticked to keep; the foot says what that does, how long, and whether it fits
  function drawStd(s, t, close) {
    const st = sheetStd, back = sheetEp ? "Back to the episode" : `Back to ${t.title}`;
    const head = sheetHead(`<button class="kind mut" data-stdback>${esc(back)}</button><h2 class="title sh-t">Standardize audio &amp; subtitles</h2>
        <div class="meta mut sh-sub">${esc(st.name)}</div>`, close);
    const body = st.error ? `<div class="warn mline">${esc(st.error)}</div>` : !st.pk ? `<div class="facts mline"><div class="loading s"></div><span class="mut meta">Reading the file's tracks</span></div>`
      : `<div class="group"><div class="mtracks" data-tracks></div></div>`;
    s.innerHTML = sheetHTML(head, body, st.pk ? `<div data-stdfoot class="sfoot-in">${stdFootHTML(st)}</div>` : "");
    const tb = $("[data-tracks]", s);
    if (tb) drawTracks(tb, st.pk, () => { drawStdFoot(); refreshStd(st); });
  }
  const planKey = pk => JSON.stringify(trackPlan(pk));
  function stdFootHTML(st) {
    const pk = st.pk, info = st.info || {};
    if (!pickedOK(pk)) return `<div class="sfsum"><div class="label warnc">No sound left</div><div class="meta mut">Keep at least one audio track to standardize.</div></div><button class="play" data-stdgo disabled>Standardize</button>`;
    // the engine's answer for exactly this choice once it's back; until then the page's own reading
    const r = st.srv && st.srv.key === planKey(pk) ? st.srv : null;
    const needed = r ? r.needs_standardize : pickedNeeded(pk);
    if (!needed) return `<div class="sfsum"><div class="label">Already standard</div><div class="meta mut">Nothing to change with these tracks.</div></div><button class="play" data-stdgo disabled>Standardize</button>`;
    const size = info.size || 0, free = info.free_bytes || 0;
    const secs = r ? r.est_sec : size ? stdSecs(size, aacSources(pk).size, stdRate(info)) : 0;
    const need = r ? r.need_bytes : stdNeed(size);
    const short = free && need > free;
    const what = r ? r.summary : pickedSummary(pk).split(". ")[0].replace(/\.$/, "");
    const line = [secs ? `About ${dur(secs)}` : "", need ? `needs ${bytes(need)} free` : "", free ? `${bytes(free)} free now` : ""].filter(Boolean).join(" · ");
    return `<div class="sfsum"><div class="label">${esc(what)}</div><div class="meta ${short ? "warnc" : "mut"}">${esc(short ? `Not enough space: needs ${bytes(need)}, ${bytes(free)} free` : line)}</div></div>
      <button class="play" data-stdgo ${short ? "disabled" : ""}>Standardize</button>`;
  }
  function drawStdFoot() { const f = $("#mgrSheet [data-stdfoot]"); if (f && sheetStd?.pk) f.innerHTML = stdFootHTML(sheetStd); }
  // asks the engine what this exact choice does (a quarter-second after the last tick)
  function refreshStd(st) {
    clearTimeout(st.t);
    st.t = setTimeout(async () => {
      if (!pickedOK(st.pk)) return;
      const tp = trackPlan(st.pk), key = planKey(st.pk);
      const r = await api(`/api/manager/tracks/${encodeURIComponent(st.id)}${tp ? `?audio=${tp.audio.join(",")}&subs=${tp.subs.join(",")}` : ""}`);
      if (sheetStd !== st || r.error) return;
      r.key = key; st.srv = r; drawStdFoot();
    }, 250);
  }
  async function openStd(id, name) {
    const st = sheetStd = { id, name };
    drawSheet();
    const r = await api(`/api/manager/tracks/${encodeURIComponent(id)}`);
    if (sheetStd !== st) return; // the sheet moved on meanwhile
    if (r.error) st.error = r.error;
    else { st.pk = newPicker(r.streams); st.info = r; st.srv = { ...r, key: planKey(st.pk) }; }
    drawSheet();
  }
  async function submitStd(btn) {
    const st = sheetStd; if (!st?.pk || !pickedOK(st.pk)) return;
    btn.disabled = true;
    const r = await api("/api/manager/standardize", { id: st.id, tracks: trackPlan(st.pk) });
    if (r.error) { note(r.error, true); btn.disabled = false; return; }
    closeSheet(); note("Queued standardization"); loadTitles();
  }
  async function sheetClick(e) {
    if (e.target.closest("[data-close]")) { closeSheet(); return; }
    if (e.target.closest("[data-stdback]")) { sheetStd = null; drawSheet(); return; }
    const go = e.target.closest("[data-stdgo]");
    if (go) { submitStd(go); return; }
    if (e.target.closest("[data-back]")) { sheetEp = ""; drawSheet(); return; }
    const epb = e.target.closest("[data-ep]");
    if (epb) { sheetEp = epb.dataset.ep; drawSheet(); return; }
    const d = e.target.closest("[data-del]");
    if (d) { if (await remove(d.dataset)) { sheetEp ? (sheetEp = "", drawSheet()) : closeSheet(); } return; }
    const a = e.target.closest("[data-a]"); if (!a) return;
    const id = a.dataset.id;
    if (a.dataset.a === "unlight") {
      const f = findFile(id);
      const r = await ask({ title: "Delete the Light copy?", text: `This frees ${bytes(f?.light?.size)}. Slow connections lose it, and so do browsers that can't decode the film itself.`, buttons: [{ label: "Keep it", value: "" }, { label: "Delete", value: "go", cls: "danger" }] });
      if (!r.value) return;
      const res = await api("/api/manager/light/delete", { id });
      if (res.error) { note(res.error, true); return; }
      note(`Deleted, ${bytes(res.freed)} freed`); loadTitles();
    }
    if (a.dataset.a === "light") addLight(id);
    if (a.dataset.a === "std") openStd(id, a.dataset.name);
  }
  const findFile = id => { for (const t of TITLES || []) { if (t.id === id) return t; const e = (t.episodes || []).find(x => x.id === id); if (e) return e; } return null; };
  async function addLight(id) {
    const f = findFile(id);
    const r = await ask({ title: "Add a Light copy", text: "Paste a link to a 1080p H.264 or HEVC file of the same cut. It's checked before it downloads.", input: true,
      buttons: [{ label: "Back", value: "" }, { label: "Check", value: "go" }] });
    if (!r.value || !r.input) return;
    note("Reading the link…");
    const p = await probeLink(r.input);
    if (!p.ok) { note(p.error, true); return; }
    const m = p.media, film = f?.info;
    if (m && !(/^(H\.264|HEVC)/.test(m.vcodec) && m.res !== "4K" && !m.hdr)) { note("That file is 4K or HDR, so it can't be a Light copy."); return; }
    const same = !m || !film?.dur || Math.abs(film.dur - m.dur) <= 2;
    const ok = await ask({ title: same ? "Download this Light copy?" : "Not the same cut", html: m ? mediaFacts(m, p.size) : "",
      text: same ? (m ? "Same length as the film." : "Its length is checked after the download.") : `That file runs ${dur(m.dur)} and the film ${dur(film.dur)}.`,
      buttons: same ? [{ label: "Back", value: "" }, { label: `Download · ${bytes(p.size)}`, value: "go" }] : [{ label: "Back", value: "" }] });
    if (ok.value !== "go") return;
    const res = await api("/api/manager/light", { id, probe: p });
    if (res.error) { note(res.error, true); return; }
    note("Queued the Light copy"); loadTitles();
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

  // ---------- system ----------
  function drawSystem() {
    const body = $("#body"); if (!body) return;
    if (!SYS || !S) { if (body._k !== "sys0") { body._k = "sys0"; body.innerHTML = `<div class="empty">Loading</div>`; } return; }
    const L = SYS.library, used = L.total - L.free;
    const pct = n => L.total ? Math.max(n > 0 ? .3 : 0, n / L.total * 100).toFixed(2) : 0;
    const other = Math.max(0, used - L.films - L.shows - L.music);
    // the bar shows everything that fills the disk, so what's left of it is what's free
    const parts = [["Films", L.films, "var(--ink)"], ["Shows", L.shows, "var(--muted)"], ["Music", L.music, "#5E636D"], ...(other > 5e9 ? [["Not the library", other, "#4A505B"]] : [])];
    const s = S.settings, seg = (key, vals) => `<div class="seg" role="radiogroup">${vals.map(([v, l]) => `<button role="radio" aria-checked="${s[key] === v}" data-set="${key}" data-v="${v}" class="${s[key] === v ? "on" : ""}">${l}</button>`).join("")}</div>`;
    const now = SYS.now || [];
    const days = SYS.uptime_s >= 2 * 86400 ? plural(Math.floor(SYS.uptime_s / 86400), "day") : dur(SYS.uptime_s).replace(/ \d+ min$/, "");
    const fig = (v, k, cls = "") => v ? `<div><div class="title fig ${cls}">${esc(v)}</div><div class="caption mut">${k}</div></div>` : "";
    const backup = SYS.backup_at ? ago(SYS.backup_at).split(", ") : ["None yet"];
    const line = (k, v, cls = "", sub = "") => `<div class="sline"><span class="one">${esc(k)}${sub ? `<small>${esc(sub)}</small>` : ""}</span><span class="meta fig ${cls}">${esc(v)}</span></div>`;
    const html = `<div class="sys">
      <section class="sdisk"><div class="sbig"><span class="fig">${bytes(L.free)}</span><span class="mut">free of ${bytes(L.total)}</span></div>
        <div class="mbar">${parts.map(([, n, c]) => `<i style="width:${pct(n)}%;background:${c}"></i>`).join("")}</div>
        <div class="slegend">${parts.map(([k, n, c]) => `<span><i class="mdot" style="background:${c}"></i>${k}<b class="fig">${bytes(n)}</b></span>`).join("")}${L.light ? `<span class="mut">Light copies take ${bytes(L.light)} of that</span>` : ""}</div></section>
      <section class="sfigs">${fig(SYS.cores ? `${Math.min(100, Math.round(SYS.load / SYS.cores * 100))}%` : "", "Processor")}${fig(SYS.temp_c ? `${Math.round(SYS.temp_c)}°` : "", "Temperature")}
        ${fig(bytes(SYS.mem_avail), "Memory free")}${fig(days, "Running")}${fig(backup[0], backup[1] ? `Backed up, ${backup[1]}` : "Last backup")}
        ${SYS.aria2 ? "" : fig("Stopped", "Downloader", "warnc")}</section>
      <div class="scols">
        <section><h3>Downloads</h3>
          <div class="sline"><span>Speed limit</span>${seg("limit_mbps", [[0, "None"], [5, "5 MB/s"], [10, "10 MB/s"], [20, "20 MB/s"]])}</div>
          <div class="sline"><span>At once</span>${seg("max_concurrent", [[1, "1"], [2, "2"], [3, "3"]])}</div></section>
        <section><h3>Apps</h3>
          ${(SYS.apps || []).map(([name, href, file, a]) => `<div class="sline"><span>${name}<small>${a?.version_name ? esc(a.version_name) : "No build yet"}</small></span>
            ${a?.version_name ? `<a class="word" href="${href}" download="${file}">Download</a>` : ""}</div>`).join("")}</section>
        ${now.length ? `<section><h3>Playing now</h3>${now.map(n => line(n.title, "", "", n.device)).join("")}</section>` : ""}
      </div></div>`;
    if (body._k === "sys" && body._h === html) return;
    body._k = "sys"; body._h = html; body.innerHTML = html;
  }
  async function setSetting(key, val) {
    const r = await api("/api/settings", { [key]: val });
    if (r.error) note(r.error, true); else { S.settings = r; render(); note("Saved"); }
  }

  return { connect, page, busy };
})();
window.Manager = Manager;
