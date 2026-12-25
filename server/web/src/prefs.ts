// What is wanted of every release (`/api/releases/prefs`).

export interface Rule {
  value: string;
  required?: boolean;
  param?: string;
}
export type Prefs = Record<string, Rule | string>;

export interface Said {
  defaults: Record<string, Rule | string>;
  criteria: { key: string; values: string[] }[];
  ai: boolean;
  ai_ready: boolean;
}

const NAMES: Record<string, [string, Record<string, string>]> = {
  framing: ['Framing', { original: 'Original', imax: 'IMAX', open_matte: 'Open matte', ratio: 'A ratio' }],
  picture: ['Picture', { '4k': '4K', '1080p': '1080p', disc: 'Untouched disc' }],
  hdr: ['HDR', { hdr: 'Any HDR', dv: 'Dolby Vision', hdr10: 'HDR10', sdr: 'No HDR' }],
  language: ['Language', { english: 'English', original: 'Original language', other: 'Another language' }],
  audio: ['Sound', { lossless: 'Lossless', atmos: 'Atmos' }],
  size: ['Size', { max: 'At most' }],
};
export const criterion = (key: string) => NAMES[key]?.[0] ?? key;
export const choice = (key: string, value: string) => NAMES[key]?.[1][value] ?? value;

/** The choices that need a word or number with them, and what stands in its empty field. */
export const PARAM: Record<string, string> = { ratio: '1.90', other: 'Spanish', max: 'GB' };

/** The rules without the written note that is saved beside them. */
export function rulesOf(p: Record<string, Rule | string> = {}): Record<string, Rule> {
  return Object.fromEntries(Object.entries(p).filter((e): e is [string, Rule] => typeof e[1] === 'object' && e[1].value !== 'any'));
}

export const whole = (rules: Record<string, Rule>) =>
  Object.values(rules).every(r => !(r.value in PARAM) || !!r.param?.trim());
