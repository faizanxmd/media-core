// The library as the server tells it (`/api/v2/library`), and which of it stands on the shelf.

export type Kind = 'movie' | 'show';

/** What these pages read of a title. */
export interface Title {
  id: string;
  kind?: Kind;
  tmdb_id?: number;
  title: string;
  year?: number;
  /** TMDB's name for the picture, like `/abc.jpg`. Missing until the title is matched. */
  poster?: string;
  /** Unix seconds. */
  added_at?: number;
  /** Whether there is a copy that plays. */
  available?: boolean;
  /** How many episodes of a series are here. */
  episodes?: number;
  /** The ids the apps know it by. */
  v1_ids?: string[];
  storage?: { bytes?: number };
  /** Picture and sound at a glance. `mixed`: not all files are like that. */
  quality?: { res?: string; hdr?: string; audio?: string; mixed?: boolean };
  /** What it is in the server's own folder, if it is there. */
  on_server?: { match?: 'ok' | 'none' | 'pending' | 'off' };
}

export type Trouble =
  /** Not paired, or not any more. */
  | 'signin'
  /** Paired, but only for watching. */
  | 'notadmin'
  /** No answer. */
  | 'offline'
  /** An answer, but not the library. */
  | 'broken';

export type Answer = { titles: Title[] } | { trouble: Trouble };

/** The key of a browser that signed in with one. A paired browser has a cookie instead. */
export function savedKey(): string {
  try {
    return localStorage.getItem('mc_token') ?? '';
  } catch {
    return '';
  }
}

export const withKey = (key: string): HeadersInit => (key ? { Authorization: `Bearer ${key}` } : {});

const PATIENCE = 20_000;

export async function askLibrary(key: string, ask: typeof fetch = fetch): Promise<Answer> {
  let res: Response;
  try {
    res = await ask('/api/v2/library', { headers: withKey(key), signal: AbortSignal.timeout(PATIENCE) });
  } catch {
    return { trouble: 'offline' };
  }
  if (res.status === 401) return { trouble: 'signin' };
  if (res.status === 403) return { trouble: 'notadmin' };
  const said = res.ok ? await res.json().catch(() => null) : null;
  return Array.isArray(said?.titles) ? { titles: said.titles } : { trouble: 'broken' };
}

/**
 * Films and series that can be played, newest first, as in the apps. The server goes on listing
 * a title after its last copy is deleted, and one that TorBox is still fetching.
 */
export function shelf(titles: Title[]): Title[] {
  return titles
    .filter(t => t.available)
    .sort((a, b) => (b.added_at ?? 0) - (a.added_at ?? 0) || a.title.localeCompare(b.title));
}

/** Where the server keeps a poster, at one of the widths it has (342 and 500 among them). */
export const posterUrl = (poster: string, width: number) =>
  `/api/v1/img/w${width}/${encodeURIComponent(poster.replace(/^\//, ''))}`;

/** A title's page. */
export const titlePage = (id: string) => `/#title/${encodeURIComponent(id)}`;
