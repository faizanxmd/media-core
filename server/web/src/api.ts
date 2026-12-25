// Talking to the server.

import { withKey } from './library.ts';

/** Why the server didn't do it, in words for the page. `status` 0: no answer. */
export class Failed extends Error {
  readonly status: number;
  constructor(status: number, why: string) {
    super(why);
    this.status = status;
  }
}

interface How {
  signal?: AbortSignal;
  /** Goes on when the page is closed. */
  keepalive?: boolean;
  patience?: number;
}

export type Asking = <T>(path: string, body?: object, how?: How) => Promise<T>;

/** `ask(path)` looks, `ask(path, body)` changes something. `refused`: this browser may not (any more). */
export function talker(key: () => string, refused: () => void, ask: typeof fetch = (...a) => fetch(...a)): Asking {
  return async <T>(path: string, body?: object, { signal, keepalive, patience = 60_000 }: How = {}) => {
    const late = AbortSignal.timeout(patience);
    let res: Response;
    try {
      res = await ask(path, {
        method: body ? 'POST' : 'GET',
        headers: { ...withKey(key()), ...(body && { 'Content-Type': 'application/json' }) },
        body: body && JSON.stringify(body),
        signal: signal ? AbortSignal.any([signal, late]) : late,
        keepalive,
      });
    } catch (e) {
      if (signal?.aborted) throw e;
      throw new Failed(0, late.aborted ? 'The server took too long to answer' : 'Can’t reach the server');
    }
    const said = await res.json().catch(() => null);
    if (res.ok && said) return said as T;
    if (res.status === 401 || (res.status === 403 && said?.error === 'admin')) refused();
    const why = res.status === 401 ? said?.message : said?.error;
    throw new Failed(res.status, why || `The server answered ${res.status}`);
  };
}

export const why = (e: unknown) => (e instanceof Error ? e.message : String(e));
