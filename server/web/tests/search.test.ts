import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { Title } from '../src/library.ts';
import { askTmdb, searchTitles, fit, isLink, results, type Hit } from '../src/search.ts';

const film = (id: string, title: string, year: number, more: Partial<Title> = {}): Title => ({
  id,
  kind: 'movie',
  title,
  year,
  available: true,
  ...more,
});
const hit = (tmdb: number, title: string, year: number, kind: Hit['kind'] = 'movie'): Hit => ({ tmdb, title, year, kind });
const names = (text: string, films: Title[], hits: Hit[], asked = text) =>
  results(text, films, hits, asked).map(f => f.title);
const never = new AbortController().signal;

test('a name is found as people type it', () => {
  for (const [typed, title] of [
    ['copper', 'Copper Sky'],
    ['sky copper', 'Copper Sky'],
    ['copper sky 2024', 'Copper Sky'],
    ['amelie', 'Amélie'],
    ['spiderman', 'Spider-Man'],
    ['spider man', 'Spider-Man'],
    ['oceans', "Ocean's Eleven"],
    ['interligt', 'Interlight'],
    ['東京', '東京物語'],
  ] as const)
    assert.ok(fit(typed, title, 2024), `${typed} -> ${title}`);
  for (const [typed, title] of [
    ['copper', 'Low Tide'],
    ['tide', 'Time'],
    ['...', 'Copper Sky'],
  ] as const)
    assert.equal(fit(typed, title, 2024), 0, `${typed} -> ${title}`);
});

test('films here come first, and only once', () => {
  const films = [film('a', 'The Low Tide', 2001), film('b', 'Low Tide', 1990, { tmdb_id: 7 }), film('c', 'Copper Sky', 2024)];
  const hits = [hit(9, 'Low Tide Rising', 2020), hit(7, 'Low Tide', 1990), hit(7, 'Low Tide', 2022, 'show'), hit(9, 'Low Tide Rising', 2020)];
  const found = results('low tide', films, hits, 'low tide');
  assert.deepEqual(
    found.map(f => [f.id, f.href, f.owned]),
    [
      ['b', '/#title/b', true],
      ['a', '/#title/a', true],
      ['show:7', '/#tmdb/show/7', false],
      ['movie:9', '/#tmdb/movie/9', false],
    ],
  );
});

test('a film here counts when TMDB finds it under another name', () => {
  const films = [film('a', 'Paper Lanterns', 2000, { tmdb_id: 5 })];
  assert.deepEqual(names('kami no akari', films, [hit(6, 'Kami no Akari 2', 2004), hit(5, 'Paper Lanterns', 2000)]), [
    'Paper Lanterns',
    'Kami no Akari 2',
  ]);
});

test('an answer to an earlier text shows only what fits the new one', () => {
  const hits = [hit(1, 'Copper Sky', 2024), hit(2, 'Copenhagen Nights', 2010)];
  assert.deepEqual(names('copper', [], hits, 'cop'), ['Copper Sky']);
  assert.deepEqual(names('salt', [], hits, 'cop'), []);
});

test('TMDB is asked by name only, never the AI', async () => {
  const asked: string[] = [];
  const said = await askTmdb('low & tide', '', never, async url => {
    asked.push(String(url));
    return new Response('{"results":[]}');
  });
  assert.deepEqual(said, { hits: [] });
  assert.deepEqual(asked, ['/api/tmdb/search?kind=multi&q=low%20%26%20tide']);
});

test('each way of failing is told apart', async () => {
  const trouble = async (ask: typeof fetch) => {
    const said = await askTmdb('x', '', never, ask);
    return 'trouble' in said ? said.trouble : 'none';
  };
  const status = (n: number, body = '{"ok":false}') => async () => new Response(body, { status: n });
  assert.equal(await trouble(status(401)), 'refused');
  assert.equal(await trouble(status(403)), 'refused');
  assert.equal(await trouble(status(503)), 'off');
  assert.equal(await trouble(status(502)), 'silent');
  assert.equal(await trouble(status(200, 'hm')), 'silent');
  assert.equal(await trouble(async () => Promise.reject(new TypeError('refused'))), 'offline');
});

test('links are kept here', () => {
  for (const link of ['https://example.com/a', 'magnet:?xt=urn:btih:abc', 'www.example.com']) assert.ok(isLink(link));
  assert.ok(!isLink('Magnet Hill'));
});

test('a failed full title can recover with one word and still exclude unrelated titles', async () => {
  const title = 'Guardians of the Galaxy';
  const guardians = hit(1, title, 2014);
  const other = hit(2, 'Rise of the Guardians', 2012);
  for (const query of [title, 'Guardians of the Galxay']) {
    const calls: string[] = [];
    const found = await searchTitles(query, 'demo', never, new Map(), async (url, init) => {
      const q = new URL(String(url), 'http://10.0.0.5').searchParams.get('q')!;
      calls.push(q);
      assert.equal(new Headers(init?.headers).get('authorization'), 'Bearer demo');
      return q === query ? new Response(null, { status: 502 }) : Response.json({ results: [other, guardians] });
    });
    assert.deepEqual(calls, [query, 'guardians']);
    assert.deepEqual(found, { hits: [guardians] });
  }
  const sequel = film('vol2', title + ' Vol. 2', 2017);
  assert.equal(names(title, [sequel, film('first', title, 2014)], [])[0], title);
});

test('earlier matches survive an empty or failed lookup, but never a refusal or cancellation', async () => {
  const movie = hit(1, 'Copper Sky', 2024);
  const saved = new Map([['Copper', [movie, hit(2, 'Copper Lake', 2023)]]]);
  for (const status of [200, 502, 401, 403, 503]) {
    let calls = 0;
    const answer = await searchTitles('Copper Sky', '', never, saved, async () => {
      calls++;
      return Response.json({ results: [] }, { status });
    });
    assert.equal(calls, 1);
    assert.deepEqual(answer, [200, 502].includes(status) ? { hits: [movie] } : { trouble: status === 503 ? 'off' : 'refused' });
  }
  const controller = new AbortController();
  let calls = 0;
  await searchTitles('Copper Sky', '', controller.signal, new Map(), async () => {
    calls++;
    controller.abort();
    return Response.json({ results: [] });
  });
  assert.equal(calls, 1);
});
