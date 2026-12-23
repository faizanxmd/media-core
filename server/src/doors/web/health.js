/* One line per playback attempt (newest first): what the app saw beside what the engine sent.
   Sent bytes are only what left the server; the playhead is what the app reports. */
const OUTCOME = { starting: 'Starting', playing: 'Playing', ended: 'Finished', closed: 'Stopped', failed_start: "Didn't start", failed: 'Failed', abandoned_start: 'Left before start' };
function playbackTimeline(a) {
  const c = a.client || {}, events = c.events || [], engines = a.engine || [];
  const hasEngineEvs = engines.some(e => (e.events || []).length > 0);
  if (!events.length && !hasEngineEvs) return '';
  const seconds = ms => (ms / 1000).toFixed(3) + ' s';
  const fmtSignedSec = ms => (ms < 0 ? '-' : '') + (Math.abs(ms) / 1000).toFixed(3) + ' s';
  const labels = new Map([
    ['first_frame', 'First frame'], ['first_audio', 'First audio'], ['seek_frame', 'Frame after seek'],
    ['commit_scrub', 'Scrub released'], ['choice_audio', 'Audio'], ['choice_subtitle', 'Subtitles'],
    ['stall', 'Stall began'], ['scrub', 'Scrub started'], ['video_stall', 'Decoder stall'],
    ['ui_spinner', 'TV spinner'], ['ui_warning', 'TV warning'], ['ui_freeze', 'Silent freeze'],
    ['manifest', 'Manifest sent'], ['upstream_resp', 'Upstream response'],
    ['upstream_timeout', 'Upstream timeout'], ['upstream_fallback', 'Bounded range fallback'],
    ['upstream_reconnect', 'Upstream reconnect'], ['upstream_fail', 'Upstream failure'],
  ]);
  const fmtKv = raw => {
    if (!raw) return '';
    const out = [];
    for (const tok of raw.split(/\s+/)) {
      const m = tok.match(/^([a-z_]+)=(.+)$/);
      if (!m) { if (tok) out.push(tok); continue; }
      const [, k, v] = m;
      if (k === 'pos_ms') out.push('pos ' + clock(Number(v)));
      else if (k === 'buf_ms') out.push('buf ' + seconds(Number(v)));
      else if (k === 'buf_b') out.push('buf ' + bytes(Number(v)));
      else if (k === 'wait_ms') out.push('wait ' + seconds(Number(v)));
      else if (k === 'first_byte_ms') out.push('first byte ' + seconds(Number(v)));
      else if (k === 'to_ms') out.push('to ' + clock(Number(v)));
      else if (k === 'kf_ms') out.push('keyframe ' + clock(Number(v)));
      else if (k === 'cache') out.push('cache ' + v);
      else if (k === 'disk_b' && Number(v) > 0) out.push('disk ' + bytes(Number(v)));
      else if (k === 'mem_b' && Number(v) > 0) out.push('mem ' + bytes(Number(v)));
      else if (k === 'net_b' && Number(v) > 0) out.push('net ' + bytes(Number(v)));
      else if (k === 'range_bytes') out.push('range ' + bytes(Number(v)));
      else if (k === 'dropped' && Number(v) > 0) out.push('dropped ' + v);
      else if (k === 'shown') out.push('frames ' + v);
      else if (k === 'vstalls' && Number(v) > 0) out.push('decoder stalls ' + v);
      else if (k === 'open_ms') out.push('open ' + v + ' ms');
      else if (k === 'warmth') out.push('index ' + v);
      else if (k === 'end') out.push('end ' + v);
      else if (k === 'kind' || k === 'reason') out.push(v);
    }
    return out.join(' · ');
  };
  let seek, stall;
  const timeline = [];
  events.forEach(([ms, kind, rawDetail], idx) => {
    let detail = rawDetail || '';
    const jump = ['seek', 'skip', 'commit_scrub'].includes(kind);
    const firstTok = detail.split(/\s+/)[0] || '';
    const restTok = detail.slice(firstTok.length).trim();
    const ready = kind === 'phase' && firstTok === 'ready';
    let label = labels.get(kind) || kind.replaceAll('_', ' ');
    let layer = kind.startsWith('ui_') ? 'TV UI' : 'Player';
    if (kind === 'phase') { label = firstTok; detail = restTok ? fmtKv(restTok) : ''; }
    else if (kind.startsWith('ui_')) {
      const parts = detail.split('|').filter(Boolean);
      const state = parts[0] || '';
      const meta = parts.slice(1).map(p => {
        if (p.startsWith('dur_ms=')) return seconds(Number(p.slice(7)));
        if (p.startsWith('pos_ms=')) return 'pos ' + clock(Number(p.slice(7)));
        if (p.startsWith('kind=')) return p.slice(5);
        if (p.startsWith('net=')) return p === 'net=true' ? 'confirmed network trouble' : 'no network trouble';
        return p;
      }).join(' · ');
      detail = [state, meta].filter(Boolean).join(' · ');
    } else if (/^by_ms=-?\d+$/.test(firstTok)) {
      const by = Number(firstTok.slice(6));
      detail = [(by > 0 ? '+' : '') + seconds(by), restTok ? fmtKv(restTok) : ''].filter(Boolean).join(' · ');
    } else if (/^to_ms=\d+$/.test(firstTok)) {
      detail = ['to ' + clock(Number(firstTok.slice(6))), restTok ? fmtKv(restTok) : ''].filter(Boolean).join(' · ');
    } else if (kind.startsWith('choice_')) detail = detail.replaceAll('|', ' · ');
    else if (kind === 'stall' || kind === 'video_stall' || kind === 'network') {
      detail = fmtKv(detail);
    }
    if (jump) seek = ms;
    if (kind === 'seek_frame' && seek != null) {
      detail = [seconds(ms - seek) + ' after last seek', rawDetail ? fmtKv(rawDetail) : ''].filter(Boolean).join(' · ');
      seek = null;
    }
    if (kind === 'stall') stall = ms;
    if (stall != null && (ready || jump || kind === 'close' || (kind === 'phase' && ['ended', 'failed'].includes(label)))) {
      detail = [detail, 'stall ended after ' + seconds(ms - stall)].filter(Boolean).join(' · ');
      stall = null;
    }
    const text = label.charAt(0).toUpperCase() + label.slice(1) + (detail ? ' · ' + detail : '');
    const errCls = kind === 'stall' || kind === 'error' || kind === 'video_stall' || kind === 'ui_freeze' || (kind === 'network' && firstTok === 'trouble');
    timeline.push({ ms, order: idx, layer, text, err: errCls, aligned: true });
  });

  let unalignedEngine = false;
  let engineDropped = 0;
  for (const e of engines) {
    engineDropped += e.dropped_events || 0;
    const eEvs = e.events || [];
    if (!eEvs.length) continue;
    const aligned = e.opened_unix_ms != null && a.began_unix_ms != null;
    const offset = aligned ? (e.opened_unix_ms - a.began_unix_ms) : 0;
    if (!aligned) unalignedEngine = true;
    eEvs.forEach(([ems, kind, rawDetail], idx) => {
      const layer = kind.startsWith('upstream_') ? 'Upstream'
        : (rawDetail || '').includes('cache=') ? 'Cache' : 'Engine';
      const label = labels.get(kind) || kind.replaceAll('_', ' ');
      const detail = fmtKv(rawDetail || '');
      const text = label.charAt(0).toUpperCase() + label.slice(1) + (detail ? ' · ' + detail : '');
      const errCls = kind === 'upstream_timeout' || kind === 'upstream_fail' || kind === 'upstream_reconnect';
      timeline.push({
        ms: aligned ? offset + ems : ems,
        order: 10000 + idx,
        layer,
        text,
        err: errCls,
        aligned,
      });
    });
  }
  timeline.sort((x, y) => (x.aligned !== y.aligned ? (x.aligned ? -1 : 1) : x.ms - y.ms || x.order - y.order));
  const rows = timeline.map(ev =>
    `<div><span>${ev.aligned ? fmtSignedSec(ev.ms) : '+' + seconds(ev.ms)}</span><span class="playLayer">${esc(ev.layer)}</span><span class="${ev.err ? 'err' : ''}">${esc(ev.text)}</span></div>`
  );

  // QoE & evidence summary (server-provided `a.qoe` when present; never invent zeros for unknown metrics).
  const q = a.qoe;
  let qoeHtml = '';
  if (q) {
    const pills = [];
    if (q.interruption_ms != null) pills.push(`Viewing interruptions: <b>${seconds(q.interruption_ms)}</b> (${q.viewing_stalls ?? 0} stalls)`);
    if (q.navigation_count) {
      const navBits = [
        q.seek_to_frame_p50_ms != null ? `frame p50 ${seconds(q.seek_to_frame_p50_ms)}` : '',
        q.time_to_sustained_p50_ms != null ? `sustained p50 ${seconds(q.time_to_sustained_p50_ms)} (3 s observed)` : '',
      ].filter(Boolean).join(', ');
      pills.push(`Navigation: <b>${q.navigation_count}</b>${navBits ? ' (' + navBits + ')' : ''}`);
    }
    pills.push(`Longest uninterrupted: <b>${q.longest_uninterrupted_ms != null ? seconds(q.longest_uninterrupted_ms) : 'unknown'}</b>`);
    pills.push(`Confirmed network trouble: <b>${q.confirmed_network_trouble ?? 'unknown'}</b>`);
    if (q.ui_telemetry === 'reported') {
      pills.push(`TV UI warnings: <b>${q.ui_warning_count}</b> (${seconds(q.ui_warning_ms || 0)}) · spinner ${seconds(q.ui_spinner_ms || 0)}`);
    } else {
      pills.push(`TV UI warnings/spinner: <b>unknown</b> (not reported by this app build)`);
    }
    if (q.decoder_stalls != null) pills.push(`Decoder stalls: <b>${q.decoder_stalls}</b>`);
    if (q.frames_shown != null && q.frames_dropped != null) pills.push(`Dropped frames: <b>${q.frames_dropped}/${q.frames_shown + q.frames_dropped}</b>`);
    const headStarted = q.head_started ?? q.prewarmed; // Older journals call it `prewarmed`.
    const warmthBits = [
      headStarted != null ? (headStarted ? 'had a head start' : 'cold session') : '',
      q.index_warmth && q.index_warmth !== 'unknown' ? `index ${q.index_warmth}` : '',
      q.cache_warmth && q.cache_warmth !== 'unknown'
        ? `cache ${q.cache_warmth}` + (q.cache_before_pct != null ? ` (${q.cache_before_pct}%${q.cache_after_pct != null ? ' → ' + q.cache_after_pct + '%' : ''})` : '')
        : '',
    ].filter(Boolean);
    if (warmthBits.length) pills.push(`Warmth: <b>${esc(warmthBits.join(' · '))}</b>`);
    qoeHtml = `<div class="playQoe">${pills.map(p => `<span>${p}</span>`).join('')}</div>`;
  }
  const gaps = [];
  if (a.began_unix_ms != null && engines.some(e => e.opened_unix_ms != null)) gaps.push('engine timing is approximate because player reports take time to arrive');
  if (engines.some(e => e.cached)) gaps.push('byte totals include concurrent reads and prefetch for this file');
  if (c.dropped_events) gaps.push(`${c.dropped_events} earlier player events omitted`);
  if (engineDropped) gaps.push(`${engineDropped} earlier engine events omitted`);
  if (!engines.length && a.attempt) gaps.push('no linked engine connection');
  if (unalignedEngine) gaps.push('engine events shown relative to connection open (wall-clock alignment unavailable)');
  const gapSummary = c.dropped_events ? ` · ${esc(c.dropped_events)} earlier events omitted` : '';
  const gapBanner = gaps.length ? `<div class="playGap">Gaps / uncertainty: ${esc(gaps.join(' · '))}</div>` : '';
  return `<details data-attempt="${esc(a.attempt || '')}"><summary>Player timeline · ${timeline.length} events${gapSummary}</summary>
    <small>Elapsed since playback attempt began · ${esc(a.attempt || 'engine only')}</small>
    ${qoeHtml}${gapBanner}
    <div class="playEvents" tabindex="0">${rows.join('')}</div></details>`;
}
function paintThumbJobs(th) {
  const el = $('thumbJobs');
  if (!el) return;
  const jobs = th?.jobs || [];
  setHtml(el, jobs.length ? jobs.map(j => {
    const pct = j.total > 0 ? Math.round((j.done / j.total) * 100) : 0;
    const progress = j.total > 0 ? `${j.done}/${j.total} (${pct}%)` : `${j.frames || 0} frames`;
    const bits = [
      j.source && j.source !== 'unknown' ? j.source : '',
      progress,
      j.partial_available ? 'partial preview available' : '',
      j.yields ? `yielded ${j.yields}×` : '',
      j.last_progress_at ? 'last write ' + when(j.last_progress_at) : '',
      j.retry_at ? 'retry ' + when(j.retry_at) : '',
    ].filter(Boolean).join(' · ');
    const why = j.last_error ? ` · ${j.last_error}` : '';
    return line(`<strong>${esc(j.file_id)}</strong><small class="${j.state === 'failed' ? 'err' : ''}">${esc(j.state || 'unknown')}${esc(why)}</small>`, `<span class="x">${esc(bits)}</span>`);
  }).join('') : '<p class="faint">No active or paused thumbnail jobs</p>');
}
function paintAttempts(dg) {
  const alone = (dg?.engine_only || []).map(e => ({
    ...e, engine: [e], began_s_ago: e.opened_s_ago,
    client: { outcome: e.open ? 'Connected' : e.end === 'ok' ? 'Disconnected' : e.end || 'Closed', seeks: e.seeks },
  }));
  const rows = [...(dg?.live || []), ...[...(dg?.recent || []), ...alone]
    .sort((a, b) => a.began_s_ago - b.began_s_ago)].slice(0, 12);
  const name = id => devices.find(d => d.id === id)?.name || id || 'This computer';
  const expanded = new Map(Array.from(document.querySelectorAll('#attempts details[open]'),
    el => [el.dataset.attempt, el.querySelector('.playEvents').scrollTop]));
  const changed = setHtml($('attempts'), rows.length ? rows.map(a => {
    const c = a.client || {}, e = (a.engine || [])[0] || {};
    const bad = /fail/.test(c.outcome || '');
    const bits = [
      a.archived ? when(a.saved_at) : '',
      a.engine && !a.attempt ? 'Server only' : '',
      e.open_ms != null && e.kind !== 'http' ? `open ${e.open_ms} ms` : '',
      c.first_frame_ms != null ? `start ${(c.first_frame_ms / 1000).toFixed(1)}s` : '',
      c.stalls ? `${c.stalls} stall${c.stalls > 1 ? 's' : ''}` : '',
      c.seeks ? `${c.seeks} seek${c.seeks > 1 ? 's' : ''}` : '',
      c.position_ms != null ? `at ${clock(c.position_ms)}` : '',
      e.media_bytes_sent ? `${bytes(e.media_bytes_sent)} sent` : '',
      e.kind === 'http' ? `HTTP, ${e.requests} requests` : '',
      e.warmth ? e.warmth + (e.cached ? ', cached' : '') : '',
    ].filter(Boolean).join(' · ');
    const why = bad ? ` · ${esc(c.cause || 'unknown')}${c.error ? ': ' + esc(c.error) : ''}` : '';
    return line(`<strong>${esc(a.archived ? a.platform || 'Server' : name(a.device))}</strong><small class="${bad ? 'err' : ''}" title="${esc(a.path || '')}">${esc(OUTCOME[c.outcome] || c.outcome || '?')}${why}</small>`, `<span class="x">${esc(bits)}</span>`) + playbackTimeline(a);
  }).join('') : '<p class="faint">None yet</p>');
  if (changed && expanded.size) for (const el of document.querySelectorAll('#attempts details')) {
    if (!expanded.has(el.dataset.attempt)) continue;
    el.open = true;
    el.querySelector('.playEvents').scrollTop = expanded.get(el.dataset.attempt);
  }
}
async function paintHealth() {
  const current = page;
  const h = await api('/api/v2/journal/health');
  if (current !== page || !$('health')) return;
  if (!h.enabled) { setHtml($('health'), '<p class="faint">Off (no state folder)</p>'); return; }
  $('keepHealth').checked = !!h.settings.diagnostics;
  const groups = h.groups || [];
  const alerts = (h.alerts || []).map(a => line(`<span class="${a.level === 'err' ? 'err' : ''}">${esc(a.message)}</span>`, '')).join('');
  setHtml($('health'), groups.length ? alerts + groups.map(g => {
    const o = g.outcomes || {}, bad = (o.failed_start || 0) + (o.failed || 0);
    const bits = [`${g.attempts} plays`, bad ? `${bad} failed` : '', g.startup_p50_ms != null ? `start ${(g.startup_p50_ms / 1000).toFixed(1)}s (90%: ${(g.startup_p90_ms / 1000).toFixed(1)}s)` : '', g.seek_p50_ms != null ? `seek ${(g.seek_p50_ms / 1000).toFixed(1)}s` : '', g.rebuffer_ratio ? `${(g.rebuffer_ratio * 100).toFixed(1)}% stalled` : ''].filter(Boolean).join(' · ');
    return line(`<strong>${esc(g.platform || '?')} ${esc(g.app_version || '')}</strong><small>${esc(g.source)}</small>`, `<span class="x">${esc(bits)}</span>`);
  }).join('') + (h.regressions || []).filter(r => r.verdict === 'worse').map(r => line(`<strong>${esc(r.platform)} ${esc(r.version)}</strong><small class="err">Worse than ${esc(r.against)}</small>`, `<span class="x">${esc((r.findings || []).join(' · '))}</span>`)).join('') : '<p class="faint">Nothing yet</p>');
}
