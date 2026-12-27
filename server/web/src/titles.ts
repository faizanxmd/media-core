// A title as its own page needs it (`/api/v2/title/{id}`), and what TMDB says of it.

import type { Kind } from './library.ts';

/** What was read out of a file. Anything may be missing. */
export interface Info {
  res?: string;
  hdr?: string;
  mbps?: number;
  audio?: string;
  /** "TrueHD Atmos 7.1 · English" */
  tracks?: string[];
  track_titles?: string[];
  subs?: string[];
  vcodec?: string;
  vbits?: number;
  fps?: number;
  w?: number;
  h?: number;
  /** Whole frame after correcting for non-square pixels. */
  dar?: number;
  /** The visible picture, measured. */
  ar?: number;
  dur?: number;
  container?: string;
}

export interface Place {
  kind: string;
  available: boolean;
  infohash?: string;
}

export interface MediaFile {
  id: string;
  identity_key?: string;
  filename: string;
  size: number;
  info?: Info;
  locations?: Place[];
  /** 0 to 1: how much of it is stored for playback. */
  cache_coverage?: number;
  best?: string;
}

export interface Edition {
  id: string;
  label: string;
  is_default: boolean;
  available: boolean;
  files: MediaFile[];
}

/** TMDB's facts. */
export interface Facts {
  title?: string;
  year?: number;
  overview?: string;
  tagline?: string;
  poster?: string;
  /** An episode's picture. */
  still?: string;
  /** Out of ten. */
  rating?: number;
  genres?: string[];
  cast?: { name: string; role?: string }[];
  /** From what age it is for. */
  cert?: string;
  /** The day it came out, `2021-10-20`. */
  date?: string;
  director?: string[];
  creator?: string[];
  cinematography?: string[];
  studio?: string;
  language?: string;
  /** Minutes. */
  runtime?: number;
  seasons?: { season: number; episodes: number }[];
}

export interface Whole {
  id: string;
  kind: Kind | 'season' | 'episode';
  title: string;
  year?: number;
  season?: number;
  episode?: number;
  tmdb_id?: number;
  meta?: Facts;
  available?: boolean;
  editions?: Edition[];
  children?: Whole[];
}

/** The copies that play, the preferred one first. */
export const playable = (t?: Whole): Edition[] =>
  (t?.editions ?? []).filter(e => e.available && e.files.length).sort((a, b) => Number(b.is_default) - Number(a.is_default));

export const bestFile = (e: Edition): MediaFile => e.files.find(f => f.best === 'local_permanent') ?? e.files[0]!;

const stands = (f: MediaFile, kind: string) => !!f.locations?.some(l => l.kind === kind && l.available);

/** Where a file is. How much of it is at home is up to the server. */
export function kept(f: MediaFile): string {
  if (stands(f, 'local_permanent') || (f.cache_coverage ?? 0) >= 0.999) return 'Stored at home';
  return (f.cache_coverage ?? 0) >= 0.01 ? 'Partly stored at home' : 'In TorBox';
}

/** Whether one of these copies came from that release. */
export const hasHash = (editions: Edition[], hash: string) =>
  editions.some(e =>
    e.files.some(
      f => f.identity_key?.toLowerCase().startsWith(`torbox:${hash}`) || f.locations?.some(l => l.infohash?.toLowerCase() === hash),
    ),
  );

export function shortHdr(hdr = ''): string {
  if (/dolby|dovi|\bdv\b/i.test(hdr)) return 'Dolby Vision';
  if (/10\+/.test(hdr)) return 'HDR10+';
  if (/hdr10/i.test(hdr)) return 'HDR10';
  if (/hlg/i.test(hdr)) return 'HLG';
  return /hdr/i.test(hdr) ? 'HDR' : '';
}

/** The sound in a word or two: "Atmos", or "DD+ 5.1". */
export const shortSound = (sound = '') => (/atmos/i.test(sound) ? 'Atmos' : (sound.split(' · ')[0] ?? ''));

const SHAPES: [number, string][] = [[4 / 3, '1.33:1'], [16 / 9, '1.78:1'], [1.85, '1.85:1'], [2.35, '2.35:1'], [2.39, '2.39:1']];

export const shape = (r: number) => SHAPES.find(([x]) => Math.abs(r - x) < 0.018)?.[1] ?? `${r.toFixed(2)}:1`;

/** The frame may include black bars. Only a measurement describes the picture inside. */
export function frameRatio(i: Info): string {
  if (i.dar && i.dar > 0) return shape(i.dar);
  return i.w && i.h && i.w > 0 && i.h > 0 ? shape(i.w / i.h) : '';
}

export function framing(i: Info): [string, string] {
  return i.ar && i.ar > 0 ? ['Visible picture', shape(i.ar)] : ['Frame ratio', frameRatio(i)];
}

/** What the box beside a title says. Only what is known. */
export function glance(i: Info = {}): [string, string][] {
  const all: [string, string][] = [
    ['Picture', i.res ?? ''],
    ['HDR', i.res ? shortHdr(i.hdr) || 'None' : ''],
    ['Sound', shortSound(i.audio || i.tracks?.[0])],
    ['Bitrate', i.mbps ? `${i.mbps} Mbps` : ''],
    framing(i),
    ['Codec', codec(i)],
    ['Subtitles', some(i.subs)],
  ];
  return all.filter(([, v]) => v);
}

/** "HEVC, 10-bit" */
export const codec = (i: Info) =>
  [i.vcodec?.replace(/ (Main|High|Baseline)\b.*/, ''), i.vcodec && i.vbits && `${i.vbits}-bit`].filter(Boolean).join(', ');

/** The first of a list, and how many more there are: "English +3". */
const some = (all: string[] = []) => {
  const each = [...new Set(all)];
  return each.length > 1 ? `${each[0]} +${each.length - 1}` : (each[0] ?? '');
};

export interface Season {
  number: number;
  /** The library's id of it, when something of it is here. */
  id?: string;
  /** How many episodes TMDB knows. */
  episodes: number;
}

/** A series' seasons, those here and those TMDB knows. Specials are left out. */
export function seasons(t: Whole | undefined, facts: Facts, gone: (id: string) => boolean): Season[] {
  const all = new Map((facts.seasons ?? []).map(s => [s.season, { number: s.season, episodes: s.episodes } as Season]));
  for (const s of t?.children ?? []) {
    const number = s.season ?? 0;
    if (!gone(s.id)) all.set(number, { number, episodes: all.get(number)?.episodes ?? 0, id: s.id });
  }
  return [...all.values()].filter(s => s.number > 0).sort((a, b) => a.number - b.number);
}
