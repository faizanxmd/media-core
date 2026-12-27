// Numbers and times as people read them.

export function bytes(n = 0): string {
  const units = ['bytes', 'KB', 'MB', 'GB', 'TB'];
  let at = 0;
  while (n >= 1024 && at < units.length - 1) (n /= 1024), at++;
  return `${at < 1 || n >= 100 ? Math.round(n) : n.toFixed(1)} ${units[at]}`;
}

/** Minutes, as "2h 05m". */
export const hm = (min: number) => (min < 60 ? `${min} min` : `${Math.floor(min / 60)}h ${String(min % 60).padStart(2, '0')}m`);

/** A day, from TMDB's `2021-10-20`. */
export function day(date = ''): string {
  const at = new Date(`${date}T12:00:00`);
  return date && !isNaN(+at) ? at.toLocaleDateString(undefined, { day: 'numeric', month: 'short', year: 'numeric' }) : '';
}

export const count = (n: number, what: string) => `${n} ${what}${n === 1 ? '' : 's'}`;

/** How long something has been running, from seconds. */
export function lasted(s: number): string {
  if (s >= 86400) return count(Math.floor(s / 86400), 'day');
  if (s >= 3600) return count(Math.floor(s / 3600), 'hour');
  return count(Math.max(1, Math.floor(s / 60)), 'minute');
}

/** When something was, from Unix seconds. */
export function ago(at: number, now = Date.now() / 1000): string {
  const s = now - at;
  if (s < 120) return 'just now';
  if (s < 86400) return `${lasted(s)} ago`;
  return new Date(at * 1000).toLocaleDateString(undefined, { month: 'long', day: 'numeric' });
}
