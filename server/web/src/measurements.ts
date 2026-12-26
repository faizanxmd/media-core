// Only the aspect ratios change while the server reads the files. Re-rank once,
// at the end, so an open release doesn't move with each arriving measurement.
import type { Asking } from './api.ts';
import type { Found, Release } from './releases.ts';

type Measurement = Pick<Release, 'hash' | 'filename'> & Pick<Release['facts'], 'w' | 'h' | 'dar' | 'spot'>;
interface Progress {
  reading: boolean;
  measurements: Measurement[];
}

export function measured(found: Found, updates: Measurement[]): Found {
  let changed = false;
  const releases = found.releases.map(r => {
    const item = updates.find(m => m.hash === r.hash && m.filename === r.filename);
    if (!item) return r;
    const f = r.facts;
    const { w = f.w, h = f.h, dar = f.dar, spot = f.spot } = item;
    if (w === f.w && h === f.h && dar === f.dar && spot?.ratio === f.spot?.ratio && spot?.at === f.spot?.at) return r;
    changed = true;
    return { ...r, facts: { ...f, w, h, dar, spot } };
  });
  return changed ? { ...found, releases } : found;
}

/** The first answer already contains all the releases. A failed refresh leaves it usable. */
export async function follow(
  first: Found,
  body: object,
  ask: Asking,
  current: () => boolean,
  show: (answer: Found) => void,
) {
  const files = first.pending;
  if (!files?.length) return;
  let shown = first;
  const until = Date.now() + 180_000;
  let delay = 250;
  while (current() && Date.now() < until) {
    await new Promise(resolve => setTimeout(resolve, delay));
    if (!current()) return;
    const progress = await ask<Progress>('/api/releases/progress', { files }, { patience: 5_000 }).catch(() => undefined);
    if (!current()) return;
    if (!progress) break;
    const next = measured(shown, progress.measurements);
    if (next !== shown) show(next);
    shown = next;
    if (!progress.reading) break;
    delay = Math.min(delay + 100, 1000);
  }
  if (!current()) return;
  const final = await ask<Found>('/api/releases/find', { ...body, probe: false }).catch(() => undefined);
  if (current() && final) show(final);
}
