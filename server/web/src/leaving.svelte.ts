import { SvelteMap } from 'svelte/reactivity';
import { why, type Asking } from './api.ts';

/** A title, season or episode, or one copy of it. */
export type What = { id: string } | { file_id: string };

/** What stands at the foot of the page for a moment. */
export interface Note {
  text: string;
  bad?: boolean;
  /** What can still be done about it. */
  act?: { label: string; run: () => void };
  /** A question. It stays until it is answered. */
  asks?: boolean;
}

/** How long Undo is offered. */
export const OFFER = 9000;

/**
 * Deleting. The server deletes at once and everywhere, so it is told only when Undo is over,
 * when the page is closed, or before something is added. Until then the title is only hidden.
 */
export class Leaving {
  note = $state.raw<Note>();
  #going = new SvelteMap<string, { what: What & { also?: true }; timer: ReturnType<typeof setTimeout>; sent?: Promise<void> }>();
  #ask: Asking;
  #changed: () => Promise<void>;
  #noteOver: ReturnType<typeof setTimeout> | undefined;

  constructor(ask: Asking, changed: () => Promise<void>) {
    this.#ask = ask;
    this.#changed = changed;
  }

  gone = (id: string) => this.#going.has(id);
  get pending() {
    return this.#going.size > 0;
  }

  say(note: Note | undefined, ms = note?.bad ? 8000 : note?.act ? OFFER : 5000) {
    clearTimeout(this.#noteOver);
    this.note = note;
    if (note && !note.asks) this.#noteOver = setTimeout(() => (this.note = undefined), ms);
  }
  fail = (e: unknown) => this.say({ text: why(e), bad: true });

  /** `then`: what the page does once it is hidden. Not called if the answer is no. */
  async remove(what: What, name: string, then: () => void = () => {}) {
    const [[kind, id]] = Object.entries(what) as [[string, string]];
    if (this.gone(id)) return;
    try {
      const { also = [] } = await this.#ask<{ also?: string[] }>(`/api/library/delete?${kind}=${encodeURIComponent(id)}`);
      const go = (more: { also?: true }) => {
        this.#hide(id, { ...what, ...more }, name);
        then();
      };
      if (!also.length) return go({});
      this.say({
        text: `${name} came in one download with ${also.join(', ')}. Deleting it deletes ${also.length > 1 ? 'them' : 'that'} too.`,
        asks: true,
        act: { label: 'Delete all', run: () => go({ also: true }) },
      });
    } catch (e) {
      this.fail(e);
    }
  }

  #hide(id: string, what: What & { also?: true }, name: string) {
    const timer = setTimeout(() => this.#send(id), OFFER);
    this.#going.set(id, { what, timer });
    this.say({
      text: `${name} deleted`,
      act: {
        label: 'Undo',
        run: () => {
          const it = this.#going.get(id);
          if (it?.timer !== timer || it.sent) return;
          clearTimeout(timer);
          this.#going.delete(id);
          this.say(undefined);
        },
      },
    });
  }

  #send(id: string, keepalive = false): Promise<void> {
    const it = this.#going.get(id);
    if (!it) return Promise.resolve();
    clearTimeout(it.timer);
    return (it.sent ??= (async () => {
      if (this.note?.act?.label === 'Undo') this.say(undefined);
      try {
        await this.#ask('/api/library/delete', it.what, { keepalive });
      } catch (e) {
        this.fail(e);
      }
      await this.#changed();
      this.#going.delete(id);
    })());
  }

  /** Deletes what is still waiting, now. */
  finish = (keepalive = false) => Promise.all([...this.#going.keys()].map(id => this.#send(id, keepalive)));
}
