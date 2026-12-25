// Exercise the embedded manager script without starting a browser or server.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
const doors = path.join(__dirname, '../src/doors');
// web_page.rs names the script's files in order: take the list from there, so it can't drift.
const parts = [...fs.readFileSync(path.join(doors, 'web_page.rs'), 'utf8').matchAll(/include_str!\("(web\/[^"]+\.js)"\)/g)];
assert.ok(parts.length, 'web_page.rs names no script files');
const script = parts.map(m => fs.readFileSync(path.join(doors, m[1]), 'utf8')).join('')
  .replace(/^(?:initAppearance|start)\(\);$/gm, '');

// Values made in the page's realm, compared as plain data.
const plain = v => JSON.parse(JSON.stringify(v));

function manager(api) {
  const elements = new Map();
  function get(id) {
    if (!elements.has(id)) elements.set(id, {
      value: '', innerHTML: '', textContent: '', dataset: {}, classList: { toggle() {}, add() {}, remove() {} },
      showModal() { this.open = true; }, close() { this.open = false; }, focus() {},
    });
    return elements.get(id);
  }
  const notifications = [];
  const ctx = vm.createContext({
    window: { addEventListener() {} },
    document: { getElementById: get, querySelectorAll: () => [], addEventListener() {} },
    IntersectionObserver: class {}, setInterval() {}, request: api, notifications,
  });
  vm.runInContext(script, ctx);
  vm.runInContext(`
    api = request;
    toast = (text, opts) => notifications.push({ text, ...opts });
  `, ctx);
  return { ctx, get, elements, notifications };
}

for (const placing of [true, false]) {
  test('refresh once after ' + (placing ? 'placement' : 'direct completion'), async () => {
    let state = 'downloading', refreshes = 0;
    const { ctx, get } = manager(async path => {
      if (path === '/api/v2/library') { refreshes++; return {}; }
      return { jobs: [{ id: 'one', title: 'Forest', state }] };
    });
    await ctx.loadJobs();
    if (placing) {
      state = 'placing';
      await ctx.loadJobs();
      assert.match(get('jobs').innerHTML, /Moving into the library/);
      assert.doesNotMatch(get('jobs').innerHTML, /jobAct|Finished/);
      assert.equal(refreshes, 0);
    }
    state = 'done';
    await ctx.loadJobs();
    await ctx.loadJobs();
    assert.equal(refreshes, 1);
  });
}

test('a failed library read is retried on the next poll', async () => {
  let state = 'placing', attempts = 0;
  const { ctx } = manager(async path => {
    if (path === '/api/jobs') return { jobs: [{ id: 'one', state }] };
    if (!attempts++) throw Error('offline');
    return {};
  });
  await ctx.loadJobs();
  state = 'done';
  await assert.rejects(ctx.loadJobs(), /offline/);
  await ctx.loadJobs();
  await ctx.loadJobs();
  assert.equal(attempts, 2);
});

test('an older response cannot put a completed download back into placement', async () => {
  let release, count = 0;
  const { ctx, get } = manager(async () => {
    if (!count++) return new Promise(resolve => { release = resolve; });
    return { jobs: [{ id: 'one', state: 'done' }] };
  });
  const old = ctx.loadJobs();
  await ctx.loadJobs();
  release({ jobs: [{ id: 'one', state: 'placing' }] });
  await old;
  assert.match(get('jobs').innerHTML, /Finished/);
});

test('mixed results refresh once and announce only successful imports', async () => {
  let refreshes = 0;
  const jobs = ['Forest', 'Lake', 'Hill', 'River'].map(title => ({
    id: title, title, state: 'downloading',
  }));
  const { ctx, get, notifications } = manager(async path => {
    if (path === '/api/jobs') return { jobs };
    assert.equal(path, '/api/v2/library');
    refreshes++;
    return {};
  });
  await ctx.loadJobs();
  jobs[0].state = 'done';
  jobs[1].state = 'failed';
  jobs[1].error = 'File already exists';
  jobs[2].state = 'cancelled';
  jobs[3].state = 'done';
  await ctx.loadJobs();
  await ctx.loadJobs();
  assert.equal(refreshes, 1);
  assert.match(get('jobs').innerHTML, /File already exists/);
  assert.match(get('jobs').innerHTML, /Cancelled/);
  assert.equal(notifications.length, 2);
  assert.match(notifications[0].html, /Forest/);
  assert.match(notifications[1].html, /River/);
});

test('appearance follows the local choice on every screen and keeps a fixed favicon', () => {
  const { ctx, get } = manager();
  const read = file => fs.readFileSync(require.resolve('../../brand/' + file), 'utf8');
  const palette = JSON.parse(read('palette.json'));
  get('palette').textContent = read('palette.json');
  get('studio').textContent = read('studio.svg');
  get('horizon').textContent = read('horizon.svg');
  const logos = [{}, {}, {}], vars = {};
  ctx.document.documentElement = { style: { setProperty: (k, v) => { vars[k] = v; } } };
  ctx.document.querySelectorAll = sel => sel === '.lockup img' ? logos : [];
  let stored = 'unknown';
  ctx.localStorage = {
    getItem: key => key === 'mc_accent' ? stored : null,
    setItem(key, value) { assert.equal(key, 'mc_accent'); stored = value; },
  };
  ctx.initAppearance();
  assert.equal(ctx.currentAccent(), 'Neutral');
  const favicon = get('favicon').href;
  assert.ok(decodeURIComponent(favicon).endsWith(read('horizon.svg')));
  const names = Object.keys(palette);
  assert.deepEqual(names, ['Neutral', 'Mulberry', 'Dusty Rose', 'Sand', 'Denim']);
  for (const name of names) {
    ctx.setAccent(name);
    assert.equal(stored, name);
    assert.equal(ctx.currentAccent(), name);
    assert.equal(vars['--accent'], '#' + palette[name].accent);
    for (const img of logos) {
      const svg = decodeURIComponent(img.src);
      assert.ok(svg.includes('#' + palette[name].sky[0]));
      assert.ok(svg.includes('#' + palette[name].water[2]));
      assert.ok(svg.includes('#f4f2f0'));
    }
    assert.equal(get('favicon').href, favicon);
  }
  ctx.initAppearance();
  assert.equal(ctx.currentAccent(), 'Denim');
  delete ctx.localStorage;
  ctx.initAppearance();
  assert.equal(ctx.currentAccent(), 'Neutral');
  ctx.setAccent('Sand');
  assert.equal(ctx.currentAccent(), 'Sand');
});

test('Studio centres the O, glides the film and exposes every corner', () => {
  const { ctx } = manager();
  for (const [w, h] of [[360, 800], [1920, 1080], [1024, 768]]) {
    function frame(t) {
      const images = [], slots = [], clips = [], moves = [];
      const canvas = {
        save() {}, restore() {}, clearRect() {}, fillRect() {}, scale() {},
        beginPath() {}, fill() {}, rect() {}, moveTo() {},
        clip(rule) { assert.equal(rule, 'evenodd'); },
        translate(x, y) { moves.push([x, y]); },
        drawImage(...args) { images.push(args); },
        roundRect(x, y) { slots.push([x, y]); },
        arc(x, y, r) { clips.push([x, y, r]); },
      };
      ctx.studioFrame(canvas, w, h, t, 'studio', 'lens', 'ffffff');
      return { images, slots, clips, centre: moves[0] };
    }
    const word = frame(300);
    assert.deepEqual(word.images.map(i => i[0]), ['studio', 'lens']);
    const [, x, y, width, height] = word.images[0];
    assert.ok(Math.abs(word.centre[0] + x + width / 2 - w / 2) < 0.001);
    assert.ok(Math.abs(y + height / 2) < 0.001);
    const lens = frame(1000);
    assert.deepEqual(lens.centre, [w / 2, h / 2]);
    assert.equal(lens.images.length, 1);
    assert.deepEqual(lens.clips, []);
    // Four whole pitches: the holes end where they began.
    const before = frame(760), after = frame(1340);
    assert.equal(before.slots.length, 10);
    assert.deepEqual(after.slots, before.slots);
    assert.notDeepEqual(frame(1000).slots, before.slots);
    assert.deepEqual(frame(1700).clips, [[w / 2, h / 2, Math.hypot(w, h) / 2]]);
  }
});

test('Studio moves the film in one glide with no stops', () => {
  const { ctx } = manager();
  const offset = t => {
    const slots = [];
    const canvas = new Proxy({ roundRect(x) { slots.push(x); } }, {
      get: (target, key) => target[key] || (() => {}),
    });
    ctx.studioFrame(canvas, 360, 800, t, 'studio', 'lens', 'ffffff');
    return ((-(slots[0] + 5.7)) % 26 + 26) % 26;
  };
  let travel = 0, last = offset(760), fastest = 0, speed = 0, turns = 0, rising = true;
  for (let t = 776; t < 1356; t += 16) {
    const now = offset(Math.min(t, 1340));
    const step = (now - last + 26) % 26;
    if (t < 1340) assert.ok(step > 0, `film stalls at ${t} ms`);
    fastest = Math.max(fastest, step);
    // Speed rises once and falls once: a stepped advance would slow down between pitches.
    if (rising && step < speed - 1e-9) { rising = false; turns++; }
    else if (!rising && step > speed + 1e-9 && t < 1340) turns++;
    speed = step; travel += step; last = now;
  }
  assert.ok(Math.abs(travel - 104) < 0.01);
  assert.equal(turns, 1);
  // A 60 Hz frame never moves more than a fifth of a pitch.
  assert.ok(fastest < 26 / 5, `fastest frame ${fastest}`);
});

test('reduced motion bypasses Studio before requesting artwork', async () => {
  const { ctx } = manager();
  ctx.matchMedia = query => ({ matches: query === '(prefers-reduced-motion: reduce)' });
  await ctx.studioOpening();
});


test('linking progress requires confirming the cut, including when the old copy is gone', async () => {
  const editions = ['replacement', 'old'].map((id, i) => ({
    id, label: 'Default', available: !i, files: [{ filename: id + '.mkv', size: 1024 }],
  }));
  const posts = [];
  const { ctx, get } = manager(async (path, method, body) => {
    if (path === '/api/v2/title/title') return { title: { editions } };
    if (method === 'POST') { posts.push([path, { ...body }]); return {}; }
    if (/library|jobs/.test(path)) return {};
    throw Error(path);
  });
  await ctx.linkProgress('title', 'replacement');
  const modal = get('modal').innerHTML;
  assert.match(modal, /Current copy · Default · replacement.mkv/);
  assert.match(modal, /old.mkv · 1.0 KB · Unavailable/);
  assert.match(modal, /data-keep="replacement" data-absorb="old"/);
  ctx.confirm = () => false;
  assert.equal(await ctx.linkPick('replacement', 'old'), false);
  assert.equal(posts.length, 0);
  ctx.confirm = text => { assert.match(text, /No files will be deleted/); return true; };
  assert.equal(await ctx.linkPick('replacement', 'old'), true);
  assert.deepEqual(posts, [['/api/v2/editions/merge', { keep_edition_id: 'replacement', absorb_edition_id: 'old' }]]);
});

// A film that isn't in Titles yet, as the title page holds it.
const arrival = (editions = []) => ({
  t: editions.length ? { id: 'tt', title: 'Arrival', year: 2016, kind: 'movie' } : null,
  kind: 'movie', tmdb: 329865, details: { title: 'Arrival', year: 2016, overview: 'Linguist.' },
  seasons: [], editions, titleId: editions.length ? 'tt' : '',
  target: { kind: 'movie', tmdb: 329865 }, key: 'movie:329865',
});
const release = (hash, extra = {}) => ({
  hash, title: `Arrival.2016.${hash}.mkv`, filename: `Arrival.2016.${hash}.mkv`, label: hash, resolution: '2160p',
  size_bytes: 20e9, cached: true, eligible: true, excluded: false, checks: [], facts: { res: '2160p' }, ...extra,
});

test('the recommendation reason stays within 120 characters, whatever the server sends', async () => {
  const long = 'Dolby Vision and lossless English audio at the smallest size among the instant releases that meet every requirement you set for this film.';
  assert.ok(long.length > 120);
  const { ctx, get } = manager(async (path, method, body) => {
    assert.equal(path, '/api/releases/find');
    assert.deepEqual(plain(body), { kind: 'movie', tmdb: 329865, key: 'movie:329865', probe: false });
    return { recommended: 0, reason: long, probed: 1, releases: [release('aaa')] };
  });
  const d = arrival();
  ctx.held = d;
  vm.runInContext('page = { name: "title", data: held }', ctx);
  await ctx.findReleases(d);
  const html = get('main').innerHTML;
  const shown = html.match(/<div class="reason">[\s\S]*?<p>([^<]*)<\/p>/)[1];
  assert.ok([...shown].length <= 120, shown);
  assert.match(shown, /…$/);
  assert.match(html, /Recommended/);
  assert.match(html, /data-act="release:add" data-hash="aaa"/);
  for (const text of ['', 'short', 'x'.repeat(500), 'word '.repeat(60)]) assert.ok([...ctx.cap(text)].length <= 120);
});

test('what was asked for but not applied is shown, also when the reason is cut short', async () => {
  const { ctx, get } = manager(async () => ({
    recommended: 0, reason: 'x'.repeat(200), releases: [release('aaa')],
    asked: { rules: [], unsupported: ['a <b>commentary</b>'], notice: 'Used basic matching.' },
  }));
  const d = arrival();
  ctx.held = d;
  vm.runInContext('page = { name: "title", data: held }', ctx);
  await ctx.findReleases(d, { note: 'with a commentary' });
  const html = get('main').innerHTML;
  assert.match(html, /Not applied: a &lt;b&gt;commentary&lt;\/b&gt;\. Used basic matching\./);
  assert.match(html, /class="comparison"/);
  assert.doesNotMatch(html, /DeepSeek/);
});

test('releases outside the requirements stay hidden until asked for, and say so when nothing fits', async () => {
  const { ctx, get } = manager(async () => ({
    recommended: null, reason: 'No instant release has English audio.', releases: [release('bbb', { excluded: true, eligible: false })],
  }));
  const d = arrival();
  ctx.held = d;
  vm.runInContext('page = { name: "title", data: held }', ctx);
  await ctx.findReleases(d);
  let html = get('main').innerHTML;
  assert.match(html, /No release meets all requirements/);
  assert.match(html, /No instant release has English audio/);
  assert.doesNotMatch(html, /data-hash="bbb"/);
  assert.match(html, /Show 1 outside requirements/);
  vm.runInContext('relCache.get(relKey(page.data)).showOutside = true; paintTitlePage(page.data)', ctx);
  html = get('main').innerHTML;
  assert.match(html, /data-act="release:add" data-hash="bbb">Add anyway/);
});

test('adding a release grabs it once with the title, and Switch keeps the old copy', async () => {
  const posts = [];
  let ready = true;
  const { ctx, notifications } = manager(async (path, method, body) => {
    if (path === '/api/releases/find') return { recommended: 0, reason: 'Best.', releases: [release('ccc')] };
    if (method === 'POST') {
      posts.push([path, body]);
      if (path === '/api/torbox/grab') return { ready, title_id: 'tt', edition_id: 'new' };
      return {};
    }
    return {};
  });
  const owned = arrival([{ id: 'old', label: 'Default', is_default: true, available: true, files: [] }]);
  ctx.held = owned;
  vm.runInContext('page = { name: "title", data: held }', ctx);
  await ctx.findReleases(owned);
  await ctx.addRelease(owned, 'ccc', true);
  assert.deepEqual(posts.map(p => p[0]), ['/api/torbox/grab', '/api/v2/editions/default']);
  assert.deepEqual(plain(posts[0][1]), { hash: 'ccc', filename: 'Arrival.2016.ccc.mkv', mode: 'stream', kind: 'movie', title: 'Arrival', year: 2016, tmdb: 329865 });
  assert.deepEqual(plain(posts[1][1]), { title_id: 'tt', edition_id: 'new' });
  assert.ok(!posts.some(p => /delete|remove/.test(p[0])));
  assert.match(notifications.at(-1).text, /previous copy stays/);
  // Not ready yet: nothing becomes preferred.
  posts.length = 0; ready = false;
  await ctx.addRelease(owned, 'ccc', true);
  assert.deepEqual(posts.map(p => p[0]), ['/api/torbox/grab']);
});

// A page whose timers run when the test says so.
function deleter(api) {
  const m = manager(api);
  const timers = new Map();
  let n = 0;
  Object.assign(m.ctx, {
    setTimeout: fn => { timers.set(++n, fn); return n; }, clearTimeout: id => timers.delete(id),
    location: { hash: '' }, encodeURIComponent, scrollY: 0, scrollTo() {},
  });
  return { ...m, timers };
}

test('Delete can be undone, and is sent once when it no longer can', async () => {
  const posts = [];
  const { ctx, timers, notifications } = deleter(async (path, method, body, opts) => {
    if (method === 'POST') posts.push([path, body, opts?.keepalive]);
    if (path === '/api/v2/library') return { titles: [{ id: 'a', title: 'Arrival' }, { id: 'b', title: 'Sicario' }] };
    return { also: [] };
  });
  const names = () => plain(vm.runInContext('titles.map(t => t.title)', ctx));
  await ctx.loadLibrary();
  await ctx.remove({ id: 'a' }, 'Arrival');
  assert.deepEqual(names(), ['Sicario']);
  await ctx.loadLibrary();
  assert.deepEqual(names(), ['Sicario'], 'a refresh does not bring it back');
  assert.equal(posts.length, 0);
  assert.equal(notifications.at(-1).action, 'Undo');
  notifications.at(-1).onAction();
  await new Promise(r => setImmediate(r));
  assert.deepEqual(names(), ['Arrival', 'Sicario']);
  assert.equal(timers.size, 0);

  await ctx.remove({ id: 'a' }, 'Arrival');
  await [...timers.values()][0]();
  assert.deepEqual(plain(posts), [['/api/library/delete', { id: 'a' }, false]]);
  // Too late.
  notifications.at(-1).onAction();
  // Leaving the page doesn't lose one.
  await ctx.remove({ file_id: 'f' }, 'this copy');
  await ctx.removeAll(true);
  assert.deepEqual(plain(posts.slice(1)), [['/api/library/delete', { file_id: 'f' }, true]]);
});

test('Delete asks only when something else would go along', async () => {
  const posts = [];
  const { ctx, get, timers } = deleter(async (path, method, body) => {
    if (method === 'POST') posts.push(body);
    return path.startsWith('/api/library/delete?id=s1') ? { also: ['Dark season 2'] } : {};
  });
  await ctx.remove({ id: 's1' }, 'Dark season 1');
  assert.equal(timers.size, 0);
  assert.match(get('modal').innerHTML, /one download with Dark season 2/);
  await vm.runInContext('confirmAction()', ctx);
  await [...timers.values()][0]();
  assert.deepEqual(plain(posts), [{ id: 's1', also: true }]);
});

test('a title says in one line how much of it is stored, and offers no storage choices', async () => {
  const { ctx, get } = manager(async () => ({}));
  const shown = (kinds, cache_coverage) => {
    const file = { id: 'f', filename: 'a.mkv', size: 4e9, cache_coverage, locations: kinds.map(kind => ({ kind, available: true })) };
    ctx.d = arrival([{ id: 'e', label: 'Default', is_default: true, available: true, files: [file] }]);
    ctx.d.t = { id: 't', kind: 'movie', title: 'Arrival' };
    ctx.d.openCopy = 'f';
    vm.runInContext('page = { name: "title", data: d }; paintTitlePage(d)', ctx);
    const html = get('main').innerHTML;
    assert.doesNotMatch(html, /server|cache|TorBox|cloud|Download/i);
    assert.equal(html.match(/>Delete</g).length, 1);
    return html.match(/(Fully|Partly) stored at home/)?.[1];
  };
  assert.equal(shown(['local_permanent']), 'Fully');
  assert.equal(shown(['torbox_remote'], 1), 'Fully');
  assert.equal(shown(['torbox_remote'], 0.4), 'Partly');
  assert.equal(shown(['torbox_remote'], 0), undefined);
});

test('search shows titles already here and offers releases for the rest', async () => {
  const { ctx, get } = manager(async path => {
    if (path.startsWith('/api/tmdb/search?kind=multi')) {
      return {
        results: [
          { kind: 'movie', tmdb: 329865, title: 'Arrival', year: 2016 },
          { kind: 'show', tmdb: 70523, title: 'Arrival Show', year: 2017 },
        ],
      };
    }
    if (path.startsWith('/api/tmdb/search?kind=smart')) return { results: [] };
    throw Error(path);
  });
  vm.runInContext(`titles = [{ id: 't1', kind: 'movie', title: 'Arrival', year: 2016, tmdb_id: 329865 }]; page = { name: 'search' }`, ctx);
  get('q').value = 'arriv';
  ctx.paintSearch();
  await new Promise(r => setImmediate(r));
  const html = get('main').innerHTML;
  assert.equal((html.match(/<strong>Arrival<\/strong>/g) || []).length, 1);
  assert.match(html, /data-act="open" data-id="t1"/);
  assert.match(html, /In Titles/);
  assert.match(html, /data-act="tmdb" data-kind="show" data-tmdb="70523">Find releases/);
  assert.doesNotMatch(html, /data-act="tmdb" data-kind="movie" data-tmdb="329865">Find releases/);
});

test('fuzzy search opens a verified library match once and caches it', async () => {
  let calls = 0;
  const { ctx, get } = manager(async path => {
    calls++;
    return { results: path.includes('kind=smart') ? [{ kind: 'movie', tmdb: 42, title: 'Arrival' }] : [] };
  });
  vm.runInContext("titles = [{ id: 'mine', kind: 'movie', title: 'Arrival', tmdb_id: 42 }]; page = { name: 'search' }", ctx);
  get('q').value = 'arivl';
  await ctx.runSearch('arivl');
  assert.match(get('main').innerHTML, /data-act="open" data-id="mine"/);
  const afterFirst = calls;
  await ctx.runSearch('arivl');
  assert.equal(calls, afterFirst);
});

test('search renders multi results immediately without waiting for AI and skips AI for short titles', async () => {
  const calls = [];
  let finishSmart;
  const { ctx, get } = manager(async path => {
    const kind = new URL(path, 'http://localhost').searchParams.get('kind');
    calls.push(kind);
    if (kind === 'smart') return new Promise(r => { finishSmart = () => r({ results: [{ kind: 'movie', tmdb: 2, title: 'Up (AI)' }] }); });
    return { results: [{ kind: 'movie', tmdb: 1, title: 'Up' }] };
  });
  vm.runInContext("page = { name: 'search' }", ctx);
  get('q').value = 'Up 2009';
  const running = ctx.runSearch('Up 2009');
  await new Promise(r => setImmediate(r));
  assert.match(get('main').innerHTML, /<strong>Up<\/strong>/);
  assert.match(get('main').innerHTML, /Checking AI matches/);
  finishSmart();
  await running;
  assert.deepEqual(calls, ['multi', 'smart']);
  assert.match(get('main').innerHTML, /<strong>Up \(AI\)<\/strong>/);
  calls.length = 0;
  get('q').value = 'Up';
  await ctx.runSearch('Up');
  assert.deepEqual(calls, ['multi']);
  assert.match(get('main').innerHTML, /<strong>Up<\/strong>/);
});

test('playback attempts show elapsed events and distinguish interrupted stalls from recovery', () => {
  const { ctx, get } = manager();
  ctx.paintAttempts({ recent: [{ attempt: 'demo', archived: true, saved_at: 1, client: {
    dropped_events: 3, events: [
      [45414, 'skip', 'by_ms=19435'], [46499, 'seek_frame', ''],
      [48005, 'stall', ''], [52487, 'phase', 'ready'],
      [53000, 'stall', ''], [54000, 'commit_scrub', 'to_ms=507514'],
      [55000, 'phase', 'ready'], [56000, 'error', '<bad>'],
    ],
  } }] });
  const html = get('attempts').innerHTML;
  assert.match(html, /3 earlier events omitted/);
  assert.match(html, /45\.414 s.*Skip · \+19\.435 s/);
  assert.match(html, /1\.085 s after last seek/);
  assert.match(html, /Ready · stall ended after 4\.482 s/);
  assert.match(html, /Scrub released · to 8:27 · stall ended after 1\.000 s/);
  assert.equal(html.match(/stall ended/g).length, 2);
  assert.match(html, /&lt;bad&gt;/);
  assert.equal(ctx.playbackTimeline({ client: {} }), '');
});

test('playback timeline aligns engine/cache/upstream layers and shows QoE with unknown UI warnings', () => {
  const { ctx, get } = manager();
  ctx.paintAttempts({
    recent: [{
      attempt: '2153-demo',
      began_unix_ms: 100000,
      client: {
        outcome: 'closed',
        age_ms: 199000,
        first_frame_ms: 600,
        stalls: 8,
        stall_ms: 19890,
        network_trouble: 0,
        head_started: true,
        events: [
          [600, 'first_frame', ''],
          [45000, 'skip', 'by_ms=19000 pos_ms=2371000 buf_ms=1200'],
          [46100, 'seek_frame', 'pos_ms=2390000 buf_ms=800'],
          [48000, 'stall', 'pos_ms=2392000 buf_ms=0'],
          [52500, 'phase', 'ready pos_ms=2392000 buf_ms=2500'],
        ],
      },
      qoe: {
        interruption_ms: 19890,
        viewing_stalls: 8,
        navigation_count: 8,
        seek_to_frame_p50_ms: 1100,
        time_to_sustained_p50_ms: 7500,
        longest_uninterrupted_ms: 44300,
        confirmed_network_trouble: 0,
        ui_telemetry: 'unknown',
        prewarmed: true,
        index_warmth: 'forked',
        cache_warmth: 'partial',
        cache_before_pct: 25,
        cache_after_pct: 75,
      },
      engine: [{
        conn: 1,
        kind: 'cloud_core',
        warmth: 'forked',
        opened_unix_ms: 89000,
        events: [
          [0, 'manifest', 'open_ms=40 warmth=forked'],
          [56000, 'seek', 'to_ms=2390000 wait_ms=850 cache=miss net_b=1048576'],
          [58900, 'upstream_timeout', 'from=100000 failures=1'],
        ],
      }],
    }],
  });
  const html = get('attempts').innerHTML;
  assert.match(html, /Viewing interruptions: <b>19\.890 s<\/b> \(8 stalls\)/);
  assert.match(html, /TV UI warnings\/spinner: <b>unknown<\/b>/);
  assert.match(html, /had a head start · index forked · cache partial \(25% → 75%\)/);
  assert.match(html, /-11\.000 s.*Engine.*Manifest sent/);
  assert.match(html, /45\.000 s.*Cache.*Seek · to 39:50 · wait 0\.850 s · cache miss/);
  assert.match(html, /47\.900 s.*Upstream.*Upstream timeout/);
});

test('thumbnail jobs panel renders 64/690 checkpoint, partial preview availability and retry info', () => {
  const { ctx, get } = manager();
  ctx.paintThumbJobs({
    jobs: [{
      file_id: 'f-64-690',
      source: 'cloud',
      state: 'failed',
      done: 64,
      total: 690,
      frames: 64,
      partial_available: true,
      yields: 2,
      last_error: 'reading a keyframe: io',
      retry_at: 1700003600,
    }],
  });
  const html = get('thumbJobs').innerHTML;
  assert.match(html, /f-64-690/);
  assert.match(html, /64\/690 \(9%\)/);
  assert.match(html, /partial preview available/);
  assert.match(html, /yielded 2×/);
  assert.match(html, /reading a keyframe: io/);
});

const seasonPage = () => ({
  kind: 'show', tmdb: 42, key: 'show:42', season: 2, episode: 0, seasons: [1, 2], total: 3,
  details: { title: 'Forest', year: 2020 }, eps: [], editions: [],
  target: { kind: 'show', tmdb: 42, season: 2, episode: 0 },
});
const pack = { hash: 'a'.repeat(40) };

test('series open at season scope and episode deep links retain the season', async () => {
  const { ctx, get } = manager(async path => {
    assert.match(path, /^\/api\/tmdb\/details/);
    return { title: 'Forest', seasons: [{ season: 1, episodes: 2 }, { season: 2, episodes: 3 }] };
  });
  ctx.location = { hash: '#tmdb/show/42/2' };
  vm.runInContext('page = readHash()', ctx);
  await ctx.paintTitle();
  assert.match(get('main').innerHTML, /Find season packs/);
  assert.match(get('main').innerHTML, /aria-pressed="true" aria-label="Full season"/);
  assert.doesNotMatch(get('main').innerHTML, /S02E00|releases:find/);
  ctx.location.hash = '#' + ctx.showRoute(2, 3);
  vm.runInContext('page = readHash()', ctx);
  assert.equal((await ctx.loadTitleData()).episode, 3);
  assert.equal(ctx.showRoute(1), 'tmdb/show/42/1');
});

test('season discovery keeps to releases of the whole season', async () => {
  const seen = [];
  const { ctx, get } = manager(async path => {
    if (!path.startsWith('/api/torbox/discover')) return {};
    seen.push(path);
    const series = { hash: 'b'.repeat(40), title: 'Forest collection' };
    if (path.includes('season=1&')) return { releases: [series] };
    return { releases: [series, { hash: pack.hash, title: 'Forest.S02' }, { hash: String(seen.length).repeat(40), title: 'Individual' }] };
  });
  ctx.d = seasonPage();
  vm.runInContext("page = {name:'title',data:d}", ctx);
  await ctx.findSeason(ctx.d);
  assert.match(seen[0], /season=2&episode=1/);
  assert.match(seen[1], /season=2&episode=3/);
  assert.match(get('main').innerHTML, /Forest\.S02/);
  assert.doesNotMatch(get('main').innerHTML, /Individual|Forest collection|server/);
});

test('Settings links open isolated subpages with only their own requests', async () => {
  const paths = [];
  const { ctx, get } = manager(async path => { paths.push(path); return {}; });
  ctx.location = {hash:'#settings'};
  const open = async hash => {
    ctx.location.hash = hash;
    await vm.runInContext('page = readHash(); paintSettings()', ctx);
    await new Promise(resolve => setImmediate(resolve));
    return get('main').innerHTML;
  };
  const index = await open('#settings');
  assert.equal((index.match(/href="#settings\//g) || []).length, 8);
  assert.deepEqual(paths, []);
  assert.match(await open('#settings/devices'), /id="devs"/);
  assert.deepEqual(paths, []);
  assert.match(await open('#settings/activity'), /id="jobs"/);
  assert.deepEqual(paths, ['/api/playing']);
  paths.length = 0;
  const health = await open('#settings/playback');
  assert.match(health, /id="attempts"/);
  assert.doesNotMatch(health, /id="devs"/);
  assert.deepEqual(paths, ['/api/v2/journal/plays', '/api/v2/journal/health']);
});

test('adding a season puts the pack in Titles to stream and downloads nothing', async () => {
  const posts = [];
  let ready = true;
  const { ctx, get, notifications } = manager(async (path, method, body) => {
    if (method === 'POST') posts.push([path, body]);
    if (path === '/api/torbox/grab') return { ready, torrent_id:7, file_id:9 };
    return {};
  });
  ctx.d = seasonPage();
  ctx.pack = {...pack, title:'Forest.S02'};
  vm.runInContext("page = {name:'title',data:d}; seasonPacks.set(relKey(d), {packs:[pack]}); paintTitlePage(d)", ctx);
  assert.match(get('main').innerHTML, /season:add[^>]*>Add season/);
  await ctx.addSeason(ctx.d, pack.hash);
  assert.deepEqual(plain(posts), [['/api/torbox/grab', {hash:pack.hash, mode:'stream', kind:'show', tmdb:ctx.d.tmdb, title:'Forest', year:2020}]]);
  assert.notEqual(get('modal').open, true);
  assert.equal(notifications[0].text, 'Added to Titles.');
  ready = false;
  await ctx.addSeason(ctx.d, pack.hash);
  assert.match(notifications[1].text, /fetching this season/);
});
