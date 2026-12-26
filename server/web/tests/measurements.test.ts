import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { Asking } from '../src/api.ts';
import { follow, measured } from '../src/measurements.ts';
import { aspect, type Found } from '../src/releases.ts';

const file = { hash: 'pack', filename: 'episode.mkv' };
const one = { ...file, title: 'One', cached: true, facts: { hdr: 'HDR10' } };
const other = { ...one, filename: 'other.mkv' };
const first: Found = { releases: [one, other], pending: [file], recommended: 0 };
const frame = { ...file, w: 1920, h: 1080, dar: 1.778 };
const sample = { ...file, spot: { at: 200, ratio: 2.39 } };

test('a header arrives before the sample without changing the selected file or its neighbours', () => {
  const withFrame = measured(first, [frame]);
  assert.equal(aspect(withFrame.releases[0]!), '1.78:1 frame');
  assert.equal(measured(withFrame, [frame]), withFrame);
  const updated = measured(withFrame, [sample]);
  assert.equal(aspect(updated.releases[0]!), '2.39:1 sample');
  assert.equal(updated.releases[0]?.facts.dar, 1.778);
  assert.equal(updated.releases[0]?.facts.hdr, 'HDR10');
  assert.equal(updated.releases[1], other);
  assert.equal(updated.recommended, 0);
  assert.equal(aspect(one), '');
});

test('progress updates precede a single final ranking without another probe', async () => {
  const shown: Found[] = [];
  const calls: object[] = [];
  const ask: Asking = async <T>(path: string, body?: object) => {
    calls.push(body!);
    if (path.endsWith('/find')) return { ...first, recommended: 1 } as T;
    return { reading: calls.length === 1, measurements: [calls.length === 1 ? frame : sample] } as T;
  };
  await follow(first, { tmdb: 1 }, ask, () => true, answer => shown.push(answer));
  assert.deepEqual(calls, [{ files: [file] }, { files: [file] }, { tmdb: 1, probe: false }]);
  assert.deepEqual(shown.map(f => f.recommended), [0, 0, 1]);
  assert.equal(aspect(shown[1]!.releases[0]!), '2.39:1 sample');
});

test('a superseded search cannot overwrite a newer result or request a final ranking', async () => {
  let current = true;
  const ask: Asking = async <T>() => {
    assert.ok(current);
    current = false;
    return { reading: false, measurements: [frame] } as T;
  };
  await follow(first, {}, ask, () => current, () => assert.fail('stale answer'));
  assert.equal(current, false);
});
