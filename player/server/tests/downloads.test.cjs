// Exercise the embedded manager script without starting a browser or server.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const html = fs.readFileSync(require.resolve('../src/web.html'), 'utf8');
const script = html.split('<script>')[1].split('</script>')[0].replace(/^start\(\);$/m, '');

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
