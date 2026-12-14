// Exercise the embedded manager script without starting a browser or server.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const html = fs.readFileSync(require.resolve('../src/web.html'), 'utf8');
const script = html.split('<script>')[1].split('</script>')[0].replace(/^(?:initAppearance|start)\(\);$/gm, '');

function manager(api) {
  const elements = new Map();
  function get(id) {
    if (!elements.has(id)) elements.set(id, {
      value: '', innerHTML: '', classList: { toggle() {}, add() {} },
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
    tab = 'downloads';
    api = request;
    toast = (text, opts) => notifications.push({ text, ...opts });
    paintFilters = paintLibrary = () => {};
  `, ctx);
  return { ctx, get, elements, notifications };
}

for (const placing of [true, false]) {
  test('refresh once after ' + (placing ? 'placement' : 'direct completion'), async () => {
    let state = 'downloading', refreshes = 0;
    const { ctx, get } = manager(async path => {
      if (path === '/api/library') { refreshes++; return {}; }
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
    assert.equal(path, '/api/library');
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
  const read = file => fs.readFileSync(require.resolve('../../../brand/' + file), 'utf8');
  const palette = JSON.parse(read('palette.json'));
  get('palette').textContent = read('palette.json');
  get('studio').textContent = read('studio.svg');
  get('horizon').textContent = read('horizon.svg');
  const picker = get('accent'), options = [], logos = [{}, {}, {}], vars = {};
  picker.add = opt => options.push(opt.value);
  ctx.Option = class { constructor(label, value) { this.value = value; } };
  ctx.document.documentElement = { style: { setProperty: (k, v) => { vars[k] = v; } } };
  ctx.document.querySelectorAll = sel => sel === '.lockup img' ? logos : [];
  let stored = 'unknown';
  ctx.localStorage = {
    getItem: () => stored,
    setItem(key, value) { assert.equal(key, 'mc_accent'); stored = value; },
  };
  ctx.initAppearance();
  assert.deepEqual(options, ['Neutral', 'Mulberry', 'Dusty Rose', 'Sand', 'Denim']);
  assert.equal(picker.value, 'Neutral');
  const favicon = get('favicon').href;
  assert.ok(decodeURIComponent(favicon).endsWith(read('horizon.svg')));
  for (const name of options) {
    picker.value = name;
    picker.onchange();
    assert.equal(stored, name);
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
  assert.equal(picker.value, 'Denim');
  delete ctx.localStorage;
  ctx.initAppearance();
  assert.equal(picker.value, 'Neutral');
  picker.value = 'Sand';
  picker.onchange();
  assert.equal(picker.value, 'Sand');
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
