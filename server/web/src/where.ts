// Which page an address means. The addresses after `#` are the ones the old manager uses too, so
// links people have kept (and the one in a device's pairing code) go on working.

import type { Kind } from './library.ts';

export const PARTS = ['releases', 'storage', 'devices', 'connections', 'system'] as const;
export type Part = (typeof PARTS)[number];

export interface TitlePlace {
  page: 'title';
  /** The library's id, for a title that is here. */
  id?: string;
  /** The id the apps know it by, in older links. */
  app?: string;
  /** TMDB's, for one that isn't (yet). */
  kind?: Kind;
  tmdb?: number;
  /** 0: the first there is. */
  season: number;
  /** 0: the whole season. */
  episode: number;
}

export type Place =
  | { page: 'films'; find?: boolean }
  | { page: 'search'; text: string }
  | TitlePlace
  | { page: 'notifications' }
  | { page: 'settings'; part: Part };

const OLD_PARTS: Record<string, Part> = { playback: 'system', appearance: 'releases' };

export function read({ search, hash }: { search: string; hash: string }): Place {
  let h = hash.slice(1);
  try {
    h = decodeURIComponent(h);
  } catch {}
  if (h.startsWith('/pair/') || ['notifications', 'downloads', 'settings/activity'].includes(h)) return { page: 'notifications' };
  if (h === 'devices' || h === 'system') return { page: 'settings', part: h };
  let m = h.match(/^settings(?:\/(\w+))?$/);
  if (m) {
    const asked = m[1] ?? '';
    return { page: 'settings', part: PARTS.find(p => p === asked) ?? OLD_PARTS[asked] ?? 'releases' };
  }
  const numbers = (season?: string, episode?: string) => ({ season: Number(season ?? 0), episode: Number(episode ?? 0) });
  m = h.match(/^title\/([^/]+)(?:\/(\d+)(?:\/(\d+))?)?$/);
  if (m) return { page: 'title', id: m[1], ...numbers(m[2], m[3]) };
  m = h.match(/^tmdb\/(movie|show)\/(\d+)(?:\/(\d+)(?:\/(\d+))?)?$/);
  if (m) return { page: 'title', kind: m[1] as Kind, tmdb: Number(m[2]), ...numbers(m[3], m[4]) };
  m = h.match(/^library\/(.+)$/);
  if (m) return { page: 'title', app: m[1], season: 0, episode: 0 };
  if (h === 'search') return { page: 'films', find: true };
  const text = h ? '' : tidy(new URLSearchParams(search).get('q') ?? '');
  return text ? { page: 'search', text } : { page: 'films' };
}

export const tidy = (typed: string) => typed.trim().replace(/\s+/g, ' ');
export const searchFor = (text: string) => (text ? `/?q=${encodeURIComponent(text)}` : '/');

/** Another season or episode of the same series. */
export function within(p: TitlePlace, season: number, episode = 0): string {
  const base = p.id ? `/#title/${encodeURIComponent(p.id)}` : `/#tmdb/show/${p.tmdb}`;
  return `${base}/${season}${episode ? `/${episode}` : ''}`;
}

/** The same page in the old manager. */
export function inOld(p: Place): string {
  switch (p.page) {
    case 'title': {
      const base = p.id ? `title/${encodeURIComponent(p.id)}` : p.app ? `library/${encodeURIComponent(p.app)}` : `tmdb/${p.kind}/${p.tmdb}`;
      return `/old#${base}${p.season ? `/${p.season}${p.episode ? `/${p.episode}` : ''}` : ''}`;
    }
    case 'notifications':
      return '/old#settings/activity';
    case 'settings':
      return `/old#settings/${p.part}`;
    default:
      return '/old';
  }
}
