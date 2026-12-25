// Finding a title by its name: first among the films here, then at TMDB (`/api/tmdb/search`).

import { titlePage, withKey, type Kind, type Title } from './library.ts';

/** A title as TMDB has it. */
export interface Hit {
  tmdb: number;
  kind: Kind;
  title: string;
  year?: number;
  poster?: string;
}

/** One result, from here or from TMDB. */
export interface Found {
  id: string;
  href: string;
  title: string;
  year?: number;
  poster?: string;
  show: boolean;
  owned: boolean;
}

export type Trouble =
  /** The server doesn't answer. */
  | 'offline'
  /** The server has no TMDB key. */
  | 'off'
  /** TMDB doesn't answer the server. */
  | 'silent'
  /** This browser may not ask (any more). */
  | 'refused';

export type Answer = { hits: Hit[] } | { trouble: Trouble };

/** Only letters and digits, without accents: how names are compared. */
export const plain = (s: string) =>
  s
    .normalize('NFD')
    .toLowerCase()
    .replace(/[\p{M}'’]/gu, '')
    .replace(/[^\p{L}\p{N}]+/gu, ' ')
    .trim();

/** Whether two words are a slip of the finger apart: a letter too many, too few, or two wrong. */
function near(a: string, b: string): boolean {
  if (a.length < 5 || Math.abs(a.length - b.length) > 1) return false;
  let start = 0;
  let [x, y] = [a.length, b.length];
  while (start < x && start < y && a[start] === b[start]) start++;
  while (x > start && y > start && a[x - 1] === b[y - 1]) (x--, y--);
  return Math.max(x, y) - start <= (x === y ? 2 : 1);
}

/** How well a title fits what was typed. 0: not at all, 1: but for a typo, up to 4: it begins so. */
export function fit(text: string, title: string, year?: number): number {
  const asked = plain(text);
  if (!asked) return 0;
  const name = plain(`${title} ${year || ''}`);
  if (name.startsWith(asked)) return 4;
  const words = asked.split(' ');
  if (words.every(w => name.includes(w))) return 3;
  // "Spiderman" and "Spider-Man"
  const joined = asked.replaceAll(' ', '');
  if (joined.length > 3 && name.replaceAll(' ', '').includes(joined)) return 2;
  const names = name.split(' ');
  return words.every(w => names.some(n => n.startsWith(w) || near(w, n))) ? 1 : 0;
}

/**
 * What to show for `text`: the films here first, best fit first, then TMDB's. `hits` answered
 * `asked`; while that is an earlier text, only those that fit the new one too are shown.
 */
export function results(text: string, films: Title[], hits: Hit[], asked: string): Found[] {
  const same = (h: Hit) => films.find(f => f.tmdb_id === h.tmdb && f.kind === h.kind);
  const fresh = asked === text;
  const theirs = fresh ? hits : hits.filter(h => fit(text, h.title, h.year));
  const scores = new Map(films.map(f => [f, fit(text, f.title, f.year)]));
  // TMDB knows other names of a film: one of ours that it found counts, whatever we call it.
  for (const h of theirs) {
    const f = same(h);
    if (f && !scores.get(f)) scores.set(f, 0.5);
  }
  const score = (f: Title) => scores.get(f) ?? 0;
  const mine = films
    .filter(score)
    .sort((a, b) => score(b) - score(a) || (b.year ?? 0) - (a.year ?? 0))
    .map(f => ({ ...pick(f), id: f.id, href: titlePage(f.id), show: f.kind === 'show', owned: true }));

  const seen = new Set<string>();
  const others = theirs
    .filter(h => {
      const id = `${h.kind}:${h.tmdb}`;
      return !same(h) && !seen.has(id) && seen.add(id);
    })
    .map(h => ({ ...pick(h), id: `${h.kind}:${h.tmdb}`, href: `/#tmdb/${h.kind}/${h.tmdb}`, show: h.kind === 'show', owned: false }));
  // TMDB puts well-known titles first, also before the one with exactly this name.
  const exact = (f: Found) => Number(plain(f.title) === plain(text));
  return [...mine, ...others.sort((a, b) => exact(b) - exact(a))];
}

const pick = ({ title, year, poster }: Title | Hit) => ({ title, year, poster });

/** A pasted link is no title, and may be private: it isn't sent on. */
export const isLink = (text: string) => /:\/\/|^magnet:|^www\./i.test(text);

const PATIENCE = 20_000;

/** Films and series by name. `kind=multi` is TMDB alone; the server's AI answers only `kind=smart`. */
export async function askTmdb(text: string, key: string, stop: AbortSignal, ask: typeof fetch = fetch): Promise<Answer> {
  let res: Response;
  try {
    res = await ask(`/api/tmdb/search?kind=multi&q=${encodeURIComponent(text)}`, {
      headers: withKey(key),
      signal: AbortSignal.any([stop, AbortSignal.timeout(PATIENCE)]),
    });
  } catch {
    return { trouble: 'offline' };
  }
  if (res.status === 401 || res.status === 403) return { trouble: 'refused' };
  if (res.status === 503) return { trouble: 'off' };
  const said = res.ok ? await res.json().catch(() => null) : null;
  return Array.isArray(said?.results) ? { hits: said.results } : { trouble: 'silent' };
}
