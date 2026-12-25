import assert from 'node:assert/strict';
import { test } from 'node:test';
import { askLibrary, posterUrl, shelf, titlePage, type Title } from '../src/library.ts';

const answers = (status: number, body: string) => async () => new Response(body, { status });

test('the shelf has what can be played, newest first', () => {
  const titles: Title[] = [
    { id: 'old', title: 'Low Tide', added_at: 10, available: true },
    { id: 'deleted', title: 'Marrow Hill', added_at: 40, available: false },
    { id: 'new', title: 'Copper Sky', added_at: 30, available: true },
    { id: 'b', title: 'Velvet Static', added_at: 20, available: true },
    { id: 'a', title: 'Night Orchard', added_at: 20, available: true },
  ];
  assert.deepEqual(
    shelf(titles).map(t => t.id),
    ['new', 'a', 'b', 'old'],
  );
});

test('the library is asked for with the saved key, if there is one', async () => {
  const sent: unknown[] = [];
  const ask = async (_: unknown, init?: RequestInit) => {
    sent.push(init?.headers);
    return new Response('{"titles":[]}');
  };
  assert.deepEqual(await askLibrary('mc_made-up', ask), { titles: [] });
  await askLibrary('', ask);
  assert.deepEqual(sent, [{ Authorization: 'Bearer mc_made-up' }, {}]);
});

test('each way of failing is told apart', async () => {
  const trouble = async (ask: typeof fetch) => {
    const said = await askLibrary('', ask);
    return 'trouble' in said ? said.trouble : 'none';
  };
  assert.equal(await trouble(answers(401, '{"ok":false,"error":"pair"}')), 'signin');
  assert.equal(await trouble(answers(403, '{"ok":false,"error":"admin"}')), 'notadmin');
  assert.equal(await trouble(answers(500, '{"ok":false}')), 'broken');
  assert.equal(await trouble(answers(200, '<html>')), 'broken');
  assert.equal(await trouble(answers(200, '{}')), 'broken');
  assert.equal(await trouble(async () => Promise.reject(new TypeError('refused'))), 'offline');
});

test('addresses', () => {
  assert.equal(posterUrl('/abc_1.jpg', 342), '/api/v1/img/w342/abc_1.jpg');
  assert.equal(titlePage('t_a/b'), '/#title/t_a%2Fb');
});
