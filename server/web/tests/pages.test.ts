import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Failed, talker } from '../src/api.ts';
import { rulesOf, whole } from '../src/prefs.ts';
import { tint } from '../src/tint.ts';
import { glance, kept, playable, seasons, shape, type Edition, type Whole } from '../src/titles.ts';
import { inOld, read, within, type TitlePlace } from '../src/where.ts';
import { bytes } from '../src/words.ts';

const at = (address: string) => {
  const { search, hash } = new URL(address, 'http://10.0.0.5');
  return read({ search, hash });
};

test('every address the old manager knew leads somewhere', () => {
  assert.deepEqual(at('/'), { page: 'films' });
  assert.deepEqual(at('/#titles'), { page: 'films' });
  assert.deepEqual(at('/#search'), { page: 'films', find: true });
  assert.deepEqual(at('/?q=low%20%20tide'), { page: 'search', text: 'low tide' });
  assert.deepEqual(at('/#title/t_1'), { page: 'title', id: 't_1', season: 0, episode: 0 });
  assert.deepEqual(at('/#title/t%201/2/3'), { page: 'title', id: 't 1', season: 2, episode: 3 });
  assert.deepEqual(at('/?q=x#tmdb/show/7/2'), { page: 'title', kind: 'show', tmdb: 7, season: 2, episode: 0 });
  assert.deepEqual(at('/#library/abc'), { page: 'title', app: 'abc', season: 0, episode: 0 });
  for (const h of ['#/pair/ABC234', '#downloads', '#settings/activity', '#notifications']) assert.deepEqual(at(`/${h}`), { page: 'notifications' });
  assert.deepEqual(at('/#devices'), { page: 'settings', part: 'devices' });
  assert.deepEqual(at('/#settings'), { page: 'settings', part: 'releases' });
  assert.deepEqual(at('/#settings/storage'), { page: 'settings', part: 'storage' });
  assert.deepEqual(at('/#settings/playback'), { page: 'settings', part: 'system' });
  assert.deepEqual(at('/#settings/nonsense'), { page: 'settings', part: 'releases' });
  assert.deepEqual(at('/#%'), { page: 'films' });
});

test('a page leads to its like in the old manager, and to its seasons', () => {
  for (const [here, old] of [
    ['/#title/t_1/2/3', '/old#title/t_1/2/3'],
    ['/#tmdb/movie/12', '/old#tmdb/movie/12'],
    ['/#notifications', '/old#settings/activity'],
    ['/#settings/storage', '/old#settings/storage'],
    ['/?q=tide', '/old'],
  ])
    assert.equal(inOld(at(here!)), old);
  const show = at('/#tmdb/show/7') as TitlePlace;
  assert.equal(within(show, 2), '/#tmdb/show/7/2');
  assert.equal(within({ ...show, id: 't_1' }, 2, 5), '/#title/t_1/2/5');
});

test('the server’s own words reach the page, and a refusal is told', async () => {
  let refused = 0;
  const say = (status: number, body: string) =>
    talker(
      () => 'k',
      () => refused++,
      async () => new Response(body, { status }),
    );
  await assert.rejects(say(409, '{"ok":false,"error":"Busy"}')('/x', {}), (e: Failed) => e.status === 409 && e.message === 'Busy');
  await assert.rejects(say(403, '{"error":"cross-site request refused"}')('/x'));
  assert.equal(refused, 0);
  await assert.rejects(say(403, '{"error":"admin"}')('/x'));
  await assert.rejects(say(401, '{"error":"pair","message":"Not paired"}')('/x'), /Not paired/);
  assert.equal(refused, 2);
  const sent: RequestInit[] = [];
  const ask = talker(() => '', () => {}, async (_, how) => (sent.push(how!), new Response('{"ok":true}')));
  await ask('/x', { a: 1 }, { keepalive: true });
  assert.deepEqual([sent[0]!.method, sent[0]!.body, sent[0]!.keepalive], ['POST', '{"a":1}', true]);
  assert.deepEqual(sent[0]!.headers, { 'Content-Type': 'application/json' });
});

const edition = (id: string, more: Partial<Edition> = {}): Edition => ({
  id,
  label: 'Default',
  is_default: false,
  available: true,
  files: [{ id: `f_${id}`, filename: `${id}.mkv`, size: 1 }],
  ...more,
});

test('the preferred copy that plays comes first', () => {
  const t = { id: 't', kind: 'movie', title: 'Low Tide', editions: [edition('a'), edition('b', { is_default: true }), edition('c', { available: false })] } as Whole;
  assert.deepEqual(
    playable(t).map(e => e.id),
    ['b', 'a'],
  );
  assert.deepEqual(playable(undefined), []);
});

test('where a file is kept is said in a few words', () => {
  const f = edition('a').files[0]!;
  assert.equal(kept({ ...f, locations: [{ kind: 'local_permanent', available: true }] }), 'Stored at home');
  assert.equal(kept({ ...f, cache_coverage: 1 }), 'Stored at home');
  assert.equal(kept({ ...f, cache_coverage: 0.4 }), 'Partly stored at home');
  assert.equal(kept(f), 'In TorBox');
});

test('only what is known stands beside a title', () => {
  assert.deepEqual(glance({}), []);
  assert.deepEqual(glance({ res: '4K', hdr: 'Dolby Vision P8.1', audio: 'TrueHD Atmos 7.1', mbps: 71.4, w: 3840, h: 1600 }), [
    ['Picture', '4K'],
    ['HDR', 'Dolby Vision'],
    ['Sound', 'Atmos'],
    ['Bitrate', '71.4 Mbps'],
    ['Framing', '2.39:1'],
  ]);
  // A 16:9 frame may have black bars in it.
  assert.ok(!glance({ res: '4K', w: 3840, h: 2160 }).some(([what]) => what === 'Framing'));
  assert.equal(shape(1.9), '1.90:1');
});

test('seasons here and at TMDB make one list, without specials and what was deleted', () => {
  const t = { id: 't', kind: 'show', title: 'Low Tide', children: [{ id: 's0', season: 0 }, { id: 's1', season: 1 }, { id: 's3', season: 3 }] } as Whole;
  const facts = { seasons: [{ season: 1, episodes: 8 }, { season: 2, episodes: 10 }] };
  assert.deepEqual(
    seasons(t, facts, id => id === 's1').map(s => [s.number, s.episodes, s.id]),
    [
      [1, 8, undefined],
      [2, 10, undefined],
      [3, 0, 's3'],
    ],
  );
});

test('a page takes the colour of its poster, and none from a grey one', () => {
  const px = (r: number, g: number, b: number) => new Uint8ClampedArray(Array.from({ length: 60 }, () => [r, g, b, 255]).flat());
  assert.equal(tint(px(90, 90, 90)).ground, 'oklch(0.19 0 0)');
  const hue = (t: { ground: string }) => Number(t.ground.match(/ (\d+)\)/)![1]);
  assert.ok(Math.abs(hue(tint(px(200, 40, 30))) - 29) < 12);
  assert.ok(Math.abs(hue(tint(px(30, 60, 200))) - 264) < 12);
});

test('wishes are rules, and one that needs a number waits for it', () => {
  assert.deepEqual(rulesOf({ hdr: { value: 'any' }, picture: { value: '4k' }, note: 'x' }), { picture: { value: '4k' } });
  assert.equal(whole({ size: { value: 'max', param: ' ' } }), false);
  assert.equal(whole({ size: { value: 'max', param: '30' }, hdr: { value: 'dv' } }), true);
});

test('sizes are counted as the server counts them', () => {
  assert.equal(bytes(30 * 1024 ** 3), '30.0 GB');
  assert.equal(bytes(0), '0 bytes');
  assert.equal(bytes(500 * 1024 ** 3), '500 GB');
});
