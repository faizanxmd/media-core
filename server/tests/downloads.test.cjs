// Exercise the embedded manager script without starting a browser or server.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const html = fs.readFileSync(require.resolve('../src/doors/web.html'), 'utf8');
const script = html.split('<script>')[1].split('</script>')[0].replace(/^(?:initAppearance|start)\(\);$/gm, '');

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
      if (path === '/api/library') return {};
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
    if (path === '/api/library') return {};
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

test('a failed refresh retries only the list after the form closes', async () => {
  let posts = 0, reads = 0;
  const { ctx, get, elements, notifications } = manager(async (_, method) => {
    if (method === 'POST') { posts++; return { job: { id: 'one', state: 'queued' } }; }
    if (!reads++) throw Error('offline');
    return { jobs: [] };
  });
  get('ckKind').value = 'movie';
  Object.defineProperty(get('check'), 'innerHTML', { set() { elements.set('ckGo', null); } });
  await vm.runInContext("startCheck(checking = { url: 'https://example.com/forest' })", ctx);
  const retry = notifications.find(n => n.action === 'Retry');
  assert.ok(retry);
  await retry.onAction();
  assert.equal(posts, 1);
  assert.equal(reads, 2);
});

test('a rejected submission keeps the form usable', async () => {
  const { ctx, get, notifications } = manager(async () => { throw Error('cannot save'); });
  await vm.runInContext("startCheck(checking = { url: 'https://example.com/forest' })", ctx);
  assert.equal(get('ckGo').disabled, false);
  assert.equal(notifications[0].text, 'cannot save');
});

test('double submit sends one request and a late success leaves a new form open', async () => {
  let release, posts = 0;
  const { ctx } = manager(async (path, method) => {
    if (method !== 'POST') return { jobs: [] };
    posts++;
    return new Promise(resolve => { release = resolve; });
  });
  const first = vm.runInContext("startCheck(checking = { url: 'https://example.com/forest' })", ctx);
  await vm.runInContext('startCheck(checking)', ctx);
  vm.runInContext("checking = { url: 'https://example.com/river' }", ctx);
  release({ job: { id: 'one', state: 'queued' } });
  await first;
  assert.equal(posts, 1);
  assert.equal(vm.runInContext('checking.url', ctx), 'https://example.com/river');
});

test('mixed results refresh once and announce only successful imports', async () => {
  let refreshes = 0;
  const jobs = ['Forest', 'Lake', 'Hill', 'River'].map(title => ({
    id: title, title, state: 'downloading',
  }));
  const { ctx, get, notifications } = manager(async path => {
    if (path === '/api/jobs') return { jobs };
    if (path === '/api/library') return {};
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
    if (path === '/api/releases/find') return { recommended: 0, reason: 'Best.', prefs: { storage: 'stream' }, releases: [release('ccc')] };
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
  // Save to server goes along when chosen.
  posts.length = 0; ready = true;
  vm.runInContext("addMode['movie:329865'] = 'server'", ctx);
  await ctx.addRelease(owned, 'ccc', false);
  assert.equal(posts[0][1].mode, 'server');
  assert.equal(posts.length, 1);
});

test('removing a server copy asks first, and only says last for the only copy', async () => {
  const posts = [];
  const { ctx, get } = manager(async (path, method, body) => {
    if (method === 'POST') posts.push([path, body]);
    return {};
  });
  const file = (id, kinds) => ({ id, filename: id + '.mkv', size: 4e9, locations: kinds.map(kind => ({ kind, available: true, torbox_torrent_id: 7 })) });
  const d = arrival([{ id: 'e', label: 'Default', is_default: true, available: true, files: [file('both', ['local_permanent', 'torbox_remote']), file('only', ['local_permanent'])] }]);
  ctx.removeLocal(d, 'both');
  assert.equal(posts.length, 0);
  assert.match(get('modal').innerHTML, /stays available through TorBox/);
  await vm.runInContext('confirmAction()', ctx);
  ctx.removeLocal(d, 'only');
  assert.match(get('modal').innerHTML, /only copy of only.mkv[\s\S]*for good/);
  await vm.runInContext('confirmAction()', ctx);
  assert.deepEqual(plain(posts.filter(p => p[0] === '/api/v2/files/remove-local').map(p => p[1])), [{ file_id: 'both', last: false }, { file_id: 'only', last: true }]);
  ctx.removeTorbox(d, 'both');
  assert.match(get('modal').innerHTML, /whole TorBox upload[\s\S]*server copy stays/);
  assert.ok(!posts.some(p => p[0] === '/api/torbox/delete'));
  await vm.runInContext('confirmAction()', ctx);
  assert.deepEqual(plain(posts.find(p => p[0] === '/api/torbox/delete')[1]), { torrent_id: 7 });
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

test('several pasted links queue at once, and one link is checked first', async () => {
  const posts = [];
  const { ctx } = manager(async (path, method, body) => {
    if (method === 'POST') { posts.push([path, body]); return { job: { id: String(posts.length), state: 'queued' } }; }
    return { jobs: [] };
  });
  assert.deepEqual(plain(vm.runInContext('linksIn', ctx)('see <https://example.com/a.mkv>, magnet:?xt=urn:btih:abc and https://example.com/a.mkv')), ['https://example.com/a.mkv', 'magnet:?xt=urn:btih:abc']);
  await ctx.addLinks('https://example.com/a.mkv\nhttps://example.com/b.mkv');
  assert.deepEqual(posts.map(p => p[1].url), ['https://example.com/a.mkv', 'https://example.com/b.mkv']);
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
        prewarmed: true,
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
  assert.match(html, /session prewarmed · index forked · cache partial \(25% → 75%\)/);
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
const packFile = (short_name, id) => ({ short_name, id, size: 1000, is_video: true });
const pack = {
  id: 7, hash: 'a'.repeat(40), ready: true,
  files: [packFile('Forest.S01E01.mkv', 9), packFile('Forest.S02E03.mkv', 4),
    packFile('Forest.S02E01.mkv', 0), packFile('Forest.2x02.mkv', 3)],
};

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

test('season file checks reject incomplete and ambiguous packs and isolate one episode', () => {
  const { ctx } = manager();
  const d = seasonPage();
  assert.deepEqual(plain(ctx.seasonFiles(pack, d)).map(([n, f]) => [n, f.id]), [[1, 0], [2, 3], [3, 4]]);
  assert.deepEqual(plain(ctx.seasonFiles(pack, d, 2)).map(([, f]) => f.id), [3]);
  assert.throws(() => ctx.seasonFiles({ files: pack.files.slice(1, 3) }, d), /2 of 3/);
  for (const name of ['Forest.S02E01.mkv', 'Forest.S02E01E02.mkv']) {
    assert.throws(() => ctx.seasonFiles({ files: [...pack.files, packFile(name, 5)] }, d), /Ambiguous/);
  }
});

test('season discovery checks the pack, skips local and active episodes, and queues only after confirmation', async () => {
  const downloads = [], seen = [];
  const { ctx, get } = manager(async (path, method, body) => {
    if (path.startsWith('/api/torbox/discover')) {
      seen.push(path);
      const series = { hash: 'b'.repeat(40), title: 'Forest collection' };
      if (path.includes('season=1&')) return { releases: [series] };
      return { releases: [series, { hash: pack.hash, title: 'Forest.S02' }, { hash: String(seen.length).repeat(40), title: 'Individual' }] };
    }
    if (path === '/api/torbox') return { torrents: [pack] };
    if (path === '/api/v2/title/one') return { title: { editions: [{ files: [{ locations: [{kind:'local_permanent',available:true}] }] }] } };
    if (path === '/api/torbox/download') { downloads.push(body); return {job:{id:'queued',state:'queued'}}; }
    return {};
  });
  ctx.d = seasonPage();
  ctx.d.eps = [{ id: 'one', episode: 1 }];
  vm.runInContext("page = {name:'title',data:d}; jobs = [{state:'queued',title:'Forest',season:2,episode:2}]", ctx);
  await ctx.findSeason(ctx.d);
  assert.match(seen[0], /season=2&episode=1/);
  assert.match(seen[1], /season=2&episode=3/);
  assert.doesNotMatch(get('main').innerHTML, /Individual|Forest collection/);
  await ctx.checkSeason(ctx.d, pack.hash);
  assert.equal(downloads.length, 0);
  assert.match(get('modal').innerHTML, /Download 1 episode/);
  await vm.runInContext("page = {name:'titles'}; confirmAction()", ctx);
  assert.deepEqual(plain(downloads), [{torrent_id:7,file_id:4,kind:'show',title:'Forest',year:2020,season:2,episode:3}]);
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
  assert.equal((index.match(/href="#settings\//g) || []).length, 9);
  assert.deepEqual(paths, []);
  assert.match(await open('#settings/devices'), /id="devs"/);
  assert.deepEqual(paths, []);
  assert.match(await open('#settings/activity'), /id="jobs"/);
  assert.deepEqual(paths, ['/api/playing']);
  paths.length = 0;
  const health = await open('#settings/playback');
  assert.match(health, /id="attempts"/);
  assert.doesNotMatch(health, /id="viewing"|id="devs"/);
  assert.deepEqual(paths, ['/api/v2/diag', '/api/v2/telemetry']);
  paths.length = 0;
  assert.match(await open('#settings/privacy'), /id="viewing"/);
  assert.deepEqual(paths, ['/api/v2/telemetry', '/api/v1/profiles']);
});

test('saving an episode selects its own file even when grab returns a different season', async () => {
  const calls = [];
  const { ctx } = manager(async (path, method, body) => {
    if (method === 'POST') calls.push([path, body]);
    if (path === '/api/torbox/grab') return { ready:true, torrent_id:7, file_id:9 };
    if (path === '/api/torbox') return { torrents:[pack] };
    if (path === '/api/torbox/download') return { job:{id:'two',state:'queued'} };
    return {};
  });
  ctx.d = seasonPage();
  ctx.d.episode = ctx.d.target.episode = 2;
  ctx.pack = pack;
  vm.runInContext("relCache.set(relKey(d), {prefs:{storage:'server'}, releases:[pack]})", ctx);
  await ctx.addRelease(ctx.d, pack.hash, false);
  assert.equal(calls.length, 2);
  assert.equal(calls[0][1].mode, 'stream');
  assert.equal(calls[1][0], '/api/torbox/download');
  assert.equal(calls[1][1].file_id, 3);
  assert.equal(calls[1][1].episode, 2);
});

test('a season continues after a failed job and names the episode needing retry', async () => {
  const calls = [];
  const { ctx, notifications } = manager(async (path, method, body) => {
    if (path === '/api/torbox/download') {
      calls.push(body.episode);
      if (body.episode === 2) throw Error('Unavailable');
      return { job:{id:String(body.episode),state:'queued'} };
    }
    return {};
  });
  await ctx.queueSeason(seasonPage(), [1, 2, 3].map(n => [n, {id:n,torrent:7}]));
  assert.deepEqual(calls, [1, 2, 3]);
  assert.match(notifications[0].text, /2 queued.*episodes 2/);
});

test('checking a new pack asks separately before a cloud addition and before server downloads', async () => {
  let added = false;
  const posts = [];
  const { ctx, get } = manager(async (path, method, body) => {
    if (method === 'POST') posts.push([path, body]);
    if (path === '/api/torbox/add') { added = true; return {}; }
    if (path === '/api/torbox') return { torrents: added ? [pack] : [] };
    return {};
  });
  ctx.d = seasonPage();
  ctx.pack = {...pack, title:'Forest.S02'};
  vm.runInContext("page = {name:'title',data:d}; seasonPacks.set(relKey(d), {packs:[pack]})", ctx);
  await ctx.checkSeason(ctx.d, pack.hash);
  assert.match(get('modal').innerHTML, /Add to TorBox/);
  assert.equal(posts.length, 0);
  await vm.runInContext('closeModal(); confirmAction()', ctx);
  assert.deepEqual(plain(posts), [['/api/torbox/add', {magnet:'magnet:?xt=urn:btih:' + pack.hash}]]);
  assert.match(get('modal').innerHTML, /Download Season 2/);
  assert.match(get('modal').innerHTML, /Episodes 1, 2, 3/);
});
