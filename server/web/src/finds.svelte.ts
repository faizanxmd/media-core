import { why, Failed, type Asking } from './api.ts';
import type { Kind } from './library.ts';
import type { Filter, Found, Release } from './releases.ts';
import { bestFile, type Edition } from './titles.ts';

export interface Target {
  kind: Kind;
  tmdb: number;
  season?: number;
  episode?: number;
}
export const targetKey = (t: Target) => [t.kind, t.tmdb, t.season, t.episode].filter(x => x !== undefined).join(':');

/** Looking for a title's releases: what came of it, and what is asked of them. */
export class Find {
  found = $state.raw<Found>();
  busy = $state(false);
  /** The server looks into a few of the files before it is sure. */
  reading = $state(false);
  trouble = $state<{ status: number; text: string }>();
  /** The written wish. */
  asked = $state('');
  filters = $state<Filter[]>([]);
  open = $state('');
  #ask: Asking;
  #target: Target;
  #turn = 0;
  #plain: Found | undefined;

  constructor(ask: Asking, target: Target) {
    this.#ask = ask;
    this.#target = target;
  }

  get releases(): Release[] {
    return this.found?.releases ?? [];
  }
  get best(): Release | undefined {
    const { recommended, releases = [] } = this.found ?? {};
    return recommended == null ? undefined : releases[recommended];
  }

  /** `owned`: the copies there are, so that the server can compare. `text`: a written wish. */
  async look(owned: Edition[], text = '') {
    const turn = ++this.#turn;
    this.busy = true;
    this.reading = false;
    this.trouble = undefined;
    this.asked = text;
    try {
      const t = this.#target;
      const key = `${t.kind}:${t.tmdb}`;
      const body = { ...t, key, ...current(owned), ...(text && { note: text }) };
      const first = await this.#ask<Found>('/api/releases/find', { ...body, probe: false }, { patience: 120_000 });
      if (turn !== this.#turn) return;
      this.#take(first, text);
      if (!first.needs_probe) return;
      this.reading = true;
      const sure = await this.#ask<Found>('/api/releases/find', { ...body, probe: true }, { patience: 180_000 }).catch(() => undefined);
      if (turn !== this.#turn) return;
      if (sure) this.#take(sure, text);
      this.reading = false;
    } catch (e) {
      if (turn !== this.#turn) return;
      this.trouble = { status: e instanceof Failed ? e.status : 0, text: why(e) };
    } finally {
      if (turn === this.#turn) this.busy = false;
    }
  }

  #take(found: Found, text: string) {
    this.found = found;
    this.busy = false;
    if (!text) this.#plain = found;
  }

  /** Back to how it was before anything was asked. */
  reset() {
    this.filters = [];
    this.open = '';
    if (!this.asked) return;
    this.#turn++;
    this.busy = this.reading = false;
    this.asked = '';
    this.trouble = undefined;
    this.found = this.#plain;
  }
}

/** The copy that plays now, as `/api/releases/find` wants to hear of it. */
function current(owned: Edition[]): object {
  if (!owned[0]) return {};
  const f = bestFile(owned[0]);
  const [from, hash] = (f.identity_key ?? '').split(':');
  return {
    current: {
      hash: f.locations?.find(l => l.infohash)?.infohash ?? (from === 'torbox' ? hash : ''),
      label: owned[0].label,
      filename: f.filename,
      res: f.info?.res ?? '',
      dar: f.info?.dar,
      w: f.info?.w,
      h: f.info?.h,
      hdr: f.info?.hdr ?? '',
      tracks: f.info?.tracks ?? [],
      audio: f.info?.audio ?? '',
      mbps: f.info?.mbps ?? 0,
      size_bytes: f.size,
    },
  };
}

/** What was found stays while the page is open, so going back and forth doesn't look again. */
export class Finds {
  #all = new Map<string, Find>();
  #ask: Asking;
  constructor(ask: Asking) {
    this.#ask = ask;
  }
  of(t: Target): Find {
    const key = targetKey(t);
    let find = this.#all.get(key);
    if (!find) this.#all.set(key, (find = new Find(this.#ask, t)));
    return find;
  }
  /** Other wishes, other answers. */
  forget = () => this.#all.clear();
}
