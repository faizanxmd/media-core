// The releases of a title (`/api/releases/find`), sorted into rows, and what fits.

import { frameRatio, shape, shortHdr, shortSound, type Info } from './titles.ts';
import { bytes } from './words.ts';

export interface Release {
  hash: string;
  title: string;
  filename: string;
  resolution?: string;
  hdr?: string;
  size_text?: string;
  size_bytes?: number;
  seeders?: number;
  /** TorBox has it already. */
  cached: boolean;
  facts: Info & {
    source?: string;
    /** "file": read out of the file. "size": worked out from the size and the running time. */
    mbps_from?: 'file' | 'size';
    languages?: string[];
    /** One frame that was measured, and at which second. */
    spot?: { ratio: number; at: number };
    /** The file itself was looked into. Otherwise all of this is from the name. */
    probed?: boolean;
    dub?: boolean;
  };
  checks?: { label: string; required: boolean; state: 'confirmed' | 'labelled' | 'unmet' | 'unknown'; note?: string }[];
  /** It lacks something that is required. */
  excluded?: boolean;
  /** It is known to have all that is required. */
  eligible?: boolean;
}

export interface Found {
  releases: Release[];
  recommended?: number | null;
  keep_current?: boolean;
  reason?: string;
  pending?: Pick<Release, 'hash' | 'filename'>[];
  /** What the server made of the written wish. */
  asked?: { unsupported?: string[]; notice?: string };
}

/** Why this one, or why none. The part of the wish that wasn't applied is told on its own. */
export function reasonOf({ reason = '', asked }: Found): string {
  return asked?.unsupported?.length ? reason.replace(/\s*Not applied: .*$/s, '') : reason;
}

export const KINDS = ['Untouched disc', 'Disc encode', 'Streaming', 'Other'] as const;
export type KindOf = (typeof KINDS)[number];

const name = (r: Release) => `${r.title} ${r.filename}`;

export function kindOf(r: Release): KindOf {
  for (const s of [r.facts.source ?? '', name(r)]) {
    if (/remux|bdmv|complete[ ._-]*(uhd[ ._-]*)?blu/i.test(s)) return 'Untouched disc';
    if (/blu[-. ]?ray|\b(bd|br)rip\b/i.test(s)) return 'Disc encode';
    if (/\bweb([-. ]?(dl|rip))?\b/i.test(s)) return 'Streaming';
  }
  return 'Other';
}

/** The HDR it has: what the file says, else what its name does. */
export const hdrOf = (r: Release) => shortHdr(r.facts.probed ? r.facts.hdr : r.facts.hdr || r.hdr);

export function soundOf(r: Release): string {
  if (r.facts.probed) return shortSound(r.facts.audio || r.facts.tracks?.[0]);
  if (/atmos/i.test(name(r))) return 'Atmos';
  return shortSound(r.facts.audio);
}

export const FILTERS = ['IMAX', 'Dolby Vision', 'Atmos'] as const;
export type Filter = (typeof FILTERS)[number];

const HAS: Record<Filter, (r: Release) => boolean> = {
  IMAX: r => /\bimax\b/i.test(name(r)) || !!r.checks?.some(c => /^expanded imax$/i.test(c.label) && c.state === 'confirmed'),
  'Dolby Vision': r => hdrOf(r) === 'Dolby Vision',
  Atmos: r => (r.facts.probed ? !!r.facts.tracks?.some(t => /atmos/i.test(t)) : soundOf(r) === 'Atmos'),
};
export const has = (r: Release, f: Filter) => HAS[f](r);

export const fits = (r: Release, filters: readonly Filter[]) => !r.excluded && filters.every(f => has(r, f));

/**
 * The one to get: the server's choice, or the next best when a filter rules that out. The server
 * lists the best first. None when it found none that will do, or when the copy they have is as good.
 */
export function suggested({ releases, recommended, keep_current }: Found, filters: readonly Filter[]): Release | undefined {
  const best = recommended == null ? undefined : releases[recommended];
  if (best && fits(best, filters)) return best;
  if (!best && !(keep_current && filters.length)) return undefined;
  return releases.find(r => r.eligible && fits(r, filters));
}

export const sizeOf = (r: Release) => r.size_text || (r.size_bytes ? bytes(r.size_bytes) : '');

/** Its bitrate, or its size when no running time is known. "About": worked out, not read. */
export function weight(r: Release): string {
  const { mbps, mbps_from } = r.facts;
  if (!mbps) return sizeOf(r) || '—';
  return `${mbps_from === 'file' ? '' : '≈ '}${mbps} Mbps`;
}

export interface Row {
  kind: KindOf;
  dots: { release: Release; /** Percent of the way along. */ at: number }[];
}

/** One row for each kind there is. A dot's place is its bitrate, on one scale for all rows. */
export function rows(all: Release[]): Row[] {
  const byRate = all.every(r => r.facts.mbps);
  const heavy = (r: Release) => (byRate ? r.facts.mbps : r.size_bytes) || 0;
  const most = Math.max(1, ...all.map(heavy)) * 1.04;
  return KINDS.map(kind => ({
    kind,
    dots: all
      .filter(r => kindOf(r) === kind)
      .map(release => ({ release, at: Math.max(1, (heavy(release) / most) * 100) }))
      .sort((a, b) => a.at - b.at),
  })).filter(row => row.dots.length);
}

/** Why to think twice before getting it. */
export function doubts(r: Release): string[] {
  const out = (r.checks ?? []).filter(c => c.required && c.state === 'unmet').map(c => `Not as you asked: ${c.label}${c.note ? ` · ${c.note}` : ''}.`);
  if (r.excluded && !out.length) out.push('It doesn’t have what you asked for.');
  const { fps = 0, probed, dub } = r.facts;
  if (fps > 45) out.push(`${Math.round(fps)} fps. The extra frames may have been made up by a computer.`);
  else if (!probed) {
    const said = name(r).match(/\b(?:60|120)[ .]?fps\b|\bAI[ ._-]?(?:upscaled?|enhanced)\b/i);
    if (said) out.push(`Its name says “${said[0].replace(/[._]/g, ' ')}”.`);
  }
  if (dub) out.push('Dubbed. The original language may be missing.');
  return out;
}

const STATE = { confirmed: 'Yes', labelled: 'Yes, by its name', unmet: 'No', unknown: 'Unknown' };

/** A release name may give dimensions before the file can be opened. IMAX and 4K alone say nothing about its shape. */
function namedRatio(r: Release): string {
  if (r.facts.probed) return '';
  const text = name(r);
  const ratio = text.match(/\b([123]\.\d{1,3})\s*:\s*1\b/);
  if (ratio) return shape(Number(ratio[1]));
  const pixels = text.match(/\b(\d{3,4})\s*[×x]\s*(\d{3,4})\b/i);
  return pixels ? frameRatio({ w: Number(pixels[1]), h: Number(pixels[2]) }) : '';
}

export function aspect(r: Release): string {
  const f = r.facts;
  if (f.spot && f.spot.ratio > 0) return `${shape(f.spot.ratio)} sample`;
  const frame = frameRatio(f);
  if (frame) return `${frame} frame`;
  const named = namedRatio(r);
  return named ? `${named} by name` : '';
}

/** Only list details we can report. */
export function details(r: Release): [string, string][] {
  const f = r.facts;
  const by = f.probed ? '' : ', by its name';
  const said = (s?: string) => (s ? s + by : '');
  const all: [string, string][] = [
    ['Release', r.title],
    ['Bitrate', f.mbps ? `${f.mbps} Mbps, ${f.mbps_from === 'file' ? 'average' : 'worked out from its size'}` : ''],
    ['Frame', f.w && f.h ? `${f.w} × ${f.h}` : said(f.res || r.resolution)],
    ['Frame ratio', frameRatio(f) || said(namedRatio(r))],
    ['Visible picture', f.spot && f.spot.ratio > 0 ? `${shape(f.spot.ratio)} in the one frame measured` : ''],
    ['Frame rate', f.fps ? `${f.fps} fps` : ''],
    ['HDR', said(hdrOf(r)) || (f.probed ? 'None' : '')],
    ['Sound', f.tracks?.join(', ') || said(soundOf(r))],
    ['Subtitles', f.subs?.join(', ') ?? ''],
  ];
  if (!f.tracks && f.languages?.length) all.push(['Languages', said(f.languages.join(', '))]);
  for (const c of r.checks ?? []) all.push([`${c.required ? 'Required' : 'Preferred'}: ${c.label}`, STATE[c.state] + (c.note ? ` · ${c.note}` : '')]);
  if (!r.cached) all.push(['Sharing it now', r.seeders ? String(r.seeders) : 'Nobody known']);
  return all.filter(([, value]) => value);
}

// Whole seasons.

export interface Listed {
  hash: string;
  title: string;
  resolution?: string;
  hdr?: string;
  cached: boolean;
}

/**
 * Season packs, out of what is listed for a season's first and last episode: what both have.
 * That is no proof that every episode is in it. What a season next to it lists too is several
 * seasons at once.
 */
export function packs(first: Listed[], last: Listed[], neighbours: Listed[]): Listed[] {
  const inLast = new Set(last.map(r => r.hash));
  const more = new Set(neighbours.map(r => r.hash));
  const several = /complete[ ._-]+series|all[ ._-]+seasons|(?:s|seasons?[ ._-]*)\d+\s*[-–+&]\s*s?\d+/i;
  return first
    .filter(r => inLast.has(r.hash) && !more.has(r.hash) && /^[a-f0-9]{40}$/i.test(r.hash) && !several.test(r.title))
    .sort((a, b) => Number(b.cached) - Number(a.cached));
}
