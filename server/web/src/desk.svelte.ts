import type { Asking } from './api.ts';
import type { Shelf } from './shelf.svelte.ts';

export interface Waiting {
  code: string;
  name: string;
  kind: string;
  address?: string;
}
export interface Device {
  id: string;
  name: string;
  kind: string;
  role: string;
  /** Unix seconds. */
  seen?: number;
}
export interface Job {
  id: string;
  title?: string;
  year?: number;
  season?: number;
  episode?: number;
  state: 'queued' | 'downloading' | 'paused' | 'placing' | 'done' | 'failed' | 'cancelled';
  total_bytes: number;
  done_bytes: number;
  error?: string;
}
export interface System {
  version: string;
  uptime: number;
  update?: { latest?: string; available?: boolean };
  machine?: { disk?: { total: number; free: number }; memory?: { total: number; available: number }; cpu?: number };
  library_bytes?: number;
  library_storage_ok?: boolean;
  problems?: number;
  tmdb_ok?: boolean;
  torbox_ok?: boolean;
  deepseek_ok?: boolean;
}
export interface Torrent {
  id: number;
  name: string;
  hash: string;
  /** 0 to 1. */
  progress: number;
  ready: boolean;
}

/** A release somebody pressed Get on, while TorBox fetches it. */
export interface Fetching {
  torrent: number;
  /** What it is of: `movie:12`, `show:12:1:3` or `show:12:1`. */
  of: string;
  name: string;
  href: string;
  /** The same question again brings it into the library under the right name once it is there. */
  grab: object;
  prefer: boolean;
}
export interface Grabbed {
  ready: boolean;
  torrent_id: number;
  title_id?: string;
  edition_id?: string;
}

export const KIND: Record<string, string> = { tv: 'TV', phone: 'Phone', macos: 'Mac', web: 'Browser', cli: 'Command line' };
export const live = (j: Job) => ['queued', 'downloading', 'paused', 'placing'].includes(j.state);

const FETCHING = 'web-manager-fetching';
const LOW = 15 * 1024 ** 3;

/** What goes on around the films: devices that want in, downloads, and how the server is. */
export class Desk {
  waiting = $state.raw<Waiting[]>([]);
  devices = $state.raw<Device[]>();
  jobs = $state.raw<Job[]>([]);
  system = $state.raw<System>();
  tools = $state.raw<{ id: string; feature: string; installed: boolean }[]>([]);
  torrents = $state.raw<Torrent[]>();
  fetching = $state.raw<Fetching[]>(stored());
  /** The page that lists everything TorBox fetches is open. */
  watched = $state(false);

  readonly warnings = $derived.by(() => {
    const out: [string, string][] = [];
    const s = this.system;
    if (s?.library_storage_ok === false) out.push(['The library can’t be written', 'Nothing can be changed until its disk works again.']);
    for (const t of this.tools) if (!t.installed) out.push([`${t.id} is missing on the server`, t.feature]);
    const free = s?.machine?.disk?.free;
    if (free !== undefined && free < LOW) out.push(['The disk is almost full', `${(free / 1024 ** 3).toFixed(1)} GB is free.`]);
    if (s?.torbox_ok === false) out.push(['TorBox isn’t set up', 'Its key is set on the server.']);
    if (s?.tmdb_ok === false) out.push(['TMDB isn’t set up', 'Films have no posters, and new ones can’t be found. Its key is set on the server.']);
    return out;
  });
  readonly failed = $derived(this.jobs.filter(j => j.state === 'failed'));
  readonly news = $derived(this.waiting.length + this.warnings.length + this.failed.length);

  #ask: Asking;
  #shelf: Shelf;
  #arrived: (what: Fetching, ok: boolean) => void;
  #tick = 0;
  #busy = false;

  constructor(ask: Asking, shelf: Shelf, arrived: (what: Fetching, ok: boolean) => void) {
    this.#ask = ask;
    this.#shelf = shelf;
    this.#arrived = arrived;
  }

  /** Called every two seconds while the page is seen. */
  tick = () => {
    const n = this.#tick++;
    const quiet = (p: Promise<unknown>) => void p.catch(() => {});
    if (n % 3 === 0) quiet(this.lookDevices());
    if (n % 5 === 0 || this.jobs.some(live)) quiet(this.lookJobs());
    if (n % 15 === 0) quiet(this.lookSystem());
    if (n % 5 === 0 && (this.watched || this.fetching.length)) quiet(this.lookTorBox());
  };

  lookDevices = async () => {
    const r = await this.#ask<{ devices?: Device[]; waiting?: Waiting[] }>('/api/devices');
    this.devices = r.devices ?? [];
    this.waiting = r.waiting ?? [];
  };

  lookSystem = async () => {
    this.system = await this.#ask<System>('/api/system');
    this.tools = (await this.#ask<{ tools?: Desk['tools'] }>('/api/tools')).tools ?? [];
  };

  lookJobs = async () => {
    const was = new Set(this.jobs.filter(live).map(j => j.id));
    this.jobs = (await this.#ask<{ jobs?: Job[] }>('/api/jobs')).jobs ?? [];
    if (this.jobs.some(j => was.has(j.id) && j.state === 'done')) await this.#shelf.look(true);
  };

  lookTorBox = async () => {
    if (this.#busy) return;
    this.#busy = true;
    try {
      this.torrents = (await this.#ask<{ torrents?: Torrent[] }>('/api/torbox')).torrents ?? [];
      for (const f of this.fetching) {
        const t = this.torrents.find(t => t.id === f.torrent);
        if (t && !t.ready) continue;
        let ok = false;
        if (t) {
          const g = await this.#ask<Grabbed>('/api/torbox/grab', f.grab);
          if (!g.ready) continue;
          if (f.prefer && g.title_id && g.edition_id)
            await this.#ask('/api/v2/editions/default', { title_id: g.title_id, edition_id: g.edition_id });
          ok = true;
        }
        this.#keep(this.fetching.filter(x => x !== f));
        this.#arrived(f, ok);
      }
    } finally {
      this.#busy = false;
    }
  };

  fetch(what: Fetching) {
    this.#keep([...this.fetching.filter(f => f.torrent !== what.torrent), what]);
    this.lookTorBox().catch(() => {});
  }

  /** Percent, once TorBox said it. */
  progress(f: Fetching): number | undefined {
    const t = this.torrents?.find(t => t.id === f.torrent);
    return t && Math.floor(t.progress * 100);
  }

  #keep(list: Fetching[]) {
    this.fetching = list;
    try {
      localStorage.setItem(FETCHING, JSON.stringify(list));
    } catch {}
  }
}

function stored(): Fetching[] {
  try {
    const list = JSON.parse(localStorage.getItem(FETCHING) ?? '[]');
    return Array.isArray(list) ? list : [];
  } catch {
    return [];
  }
}
