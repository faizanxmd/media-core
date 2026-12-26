import assert from 'node:assert/strict';
import { test } from 'node:test';
import { details, doubts, fits, has, kindOf, packs, reasonOf, rows, soundOf, suggested, weight, type Release } from '../src/releases.ts';

let n = 0;
const release = (title: string, more: Partial<Release> = {}): Release => ({
  hash: String(++n).padStart(40, '0'),
  title,
  filename: '',
  cached: true,
  facts: {},
  ...more,
});

test('a release stands in the row of its kind', () => {
  const kinds = {
    'Low.Tide.2022.2160p.UHD.BluRay.REMUX.HEVC': 'Untouched disc',
    'Low.Tide.2022.COMPLETE.UHD.BLURAY': 'Untouched disc',
    'Low.Tide.2022.1080p.BluRay.x265': 'Disc encode',
    'Low Tide 2022 BDRip': 'Disc encode',
    'Low.Tide.2022.2160p.WEB-DL.DDP5.1': 'Streaming',
    'Low.Tide.2022.WEBRip': 'Streaming',
    'Low.Tide.2022.WEB.h264': 'Streaming',
    'Low.Tide.2022.HDTV': 'Other',
    'The.Webster.Papers.2022.HDTV': 'Other',
  };
  for (const [title, kind] of Object.entries(kinds)) assert.equal(kindOf(release(title)), kind, title);
  assert.equal(kindOf(release('Low.Tide', { facts: { source: 'remux' } })), 'Untouched disc');
});

test('dots stand by bitrate on one scale, or by size when a bitrate is missing', () => {
  const a = release('A.REMUX', { facts: { mbps: 80 }, size_bytes: 80 });
  const b = release('B.WEB-DL', { facts: { mbps: 20 }, size_bytes: 30 });
  const c = release('C.WEB-DL', { facts: { mbps: 10 }, size_bytes: 40 });
  const [disc, web] = rows([a, b, c]);
  assert.deepEqual([disc!.kind, web!.kind], ['Untouched disc', 'Streaming']);
  assert.deepEqual(web!.dots.map(d => d.release), [c, b]);
  assert.ok(Math.abs(disc!.dots[0]!.at / web!.dots[1]!.at - 4) < 0.01);
  const bySize = rows([a, b, { ...c, facts: {} }])[1]!;
  assert.deepEqual(bySize.dots.map(d => d.release.title), ['B.WEB-DL', 'C.WEB-DL']);
  assert.deepEqual(rows([]), []);
});

test('what was read out of the file goes before what the name says', () => {
  const byName = release('Low.Tide.2160p.DV.Atmos.IMAX', { hdr: 'DV · HDR10' });
  assert.ok(has(byName, 'Dolby Vision') && has(byName, 'Atmos') && has(byName, 'IMAX'));
  const read = { ...byName, facts: { probed: true, hdr: '', audio: 'DD+ 5.1', tracks: ['DD+ 5.1 · English'] } };
  assert.ok(!has(read, 'Dolby Vision') && !has(read, 'Atmos'));
  assert.equal(soundOf(read), 'DD+ 5.1');
  assert.ok(fits(byName, ['Atmos']) && !fits(read, ['Atmos']) && !fits({ ...byName, excluded: true }, []));
});

test('one is suggested, also when a filter rules out the server’s choice', () => {
  const [remux, unsure, web, plain] = [
    release('Low.Tide.REMUX.DV', { eligible: true }),
    release('Low.Tide.BluRay.Atmos', { eligible: false }),
    release('Low.Tide.WEB-DL.Atmos', { eligible: true }),
    release('Low.Tide.WEB-DL', { eligible: true }),
  ] as const;
  const releases = [remux, unsure, web, plain];
  assert.equal(suggested({ releases, recommended: 0 }, []), remux);
  assert.equal(suggested({ releases, recommended: 0 }, ['Atmos']), web);
  assert.equal(suggested({ releases, recommended: 0 }, ['IMAX']), undefined);
  // Their own copy is as good, until they ask for something else.
  assert.equal(suggested({ releases, recommended: null, keep_current: true }, []), undefined);
  assert.equal(suggested({ releases, recommended: null, keep_current: true }, ['Atmos']), web);
  // The server found none that will do.
  assert.equal(suggested({ releases, recommended: null }, ['Atmos']), undefined);
});

test('estimates are marked, and what isn’t known is empty', () => {
  assert.equal(weight(release('x', { facts: { mbps: 28, mbps_from: 'size' } })), '≈ 28 Mbps');
  assert.equal(weight(release('x', { facts: { mbps: 28.4, mbps_from: 'file', probed: true } })), '28.4 Mbps');
  assert.equal(weight(release('x', { size_text: '12 GB' })), '12 GB');
  assert.equal(weight(release('x')), '—');
  const known = Object.fromEntries(details(release('Low.Tide', { resolution: '4K', cached: false, seeders: 0 })));
  assert.equal(known['Frame'], '4K, by its name');
  assert.equal(known['Frame rate'], '');
  assert.equal(known['Visible picture'], '');
  assert.equal(known['Sharing it now'], 'Nobody known');
});

test('there are doubts about made-up frames, dubs and what breaks a rule', () => {
  assert.deepEqual(doubts(release('Low.Tide.2160p.WEB-DL')), []);
  assert.match(doubts(release('Low.Tide.AI.Upscaled.60FPS'))[0]!, /AI Upscaled/);
  assert.match(doubts(release('Low.Tide.60fps', { facts: { probed: true, fps: 59.94 } }))[0]!, /^60 fps/);
  assert.deepEqual(doubts(release('Low.Tide.60fps', { facts: { probed: true, fps: 23.976 } })), []);
  assert.match(doubts(release('x', { facts: { dub: true } }))[0]!, /Dubbed/);
  const rule = { label: 'English audio', required: true, state: 'unmet' as const, note: 'French' };
  assert.deepEqual(doubts(release('x', { excluded: true, checks: [rule] })), ['Not as you asked: English audio · French.']);
  assert.equal(doubts(release('x', { excluded: true })).length, 1);
});

test('a season pack is listed for the first and the last episode, and not for the next season', () => {
  const ep = release('Low.Tide.S01E01');
  const pack = release('Low.Tide.S01.2160p', { cached: false });
  const ready = release('Low.Tide.S01.1080p');
  const several = release('Low.Tide.S01-S03');
  const everything = release('Low.Tide.1080p');
  const first = [ep, pack, ready, several, everything];
  assert.deepEqual(packs(first, [pack, ready, several, everything], [everything]), [ready, pack]);
});

test('a wish that wasn’t applied is told once, not again in the reason', () => {
  const reason = 'The smallest that fits. Not applied: a commentary';
  assert.equal(reasonOf({ releases: [], reason, asked: { unsupported: ['a commentary'] } }), 'The smallest that fits.');
  assert.equal(reasonOf({ releases: [], reason: 'It fits.', asked: { unsupported: [] } }), 'It fits.');
  assert.equal(reasonOf({ releases: [] }), '');
});
