import { getContext, setContext, tick } from 'svelte';
import { talker } from './api.ts';
import { Desk } from './desk.svelte.ts';
import { Finds } from './finds.svelte.ts';
import { Leaving } from './leaving.svelte.ts';
import { Shelf } from './shelf.svelte.ts';

/** What every page shares. */
export class Manager {
  readonly shelf: Shelf = new Shelf(id => this.leaving.gone(id));
  readonly ask = talker(
    () => this.shelf.key,
    () => void this.shelf.look(),
  );
  /** Goes up when a title's page has to be read again. */
  version = $state(0);
  /** Over once the open page has it too, so that nothing deleted shows up again in between. */
  readonly changed = async () => {
    await this.shelf.look(true);
    this.version++;
    await tick();
    await Promise.allSettled(this.#reads);
  };
  #reads = new Set<Promise<unknown>>();
  /** A page reads what it shows. */
  reads<T>(what: Promise<T>): Promise<T> {
    this.#reads.add(what);
    const over = () => this.#reads.delete(what);
    what.then(over, over);
    return what;
  }
  readonly leaving = new Leaving(this.ask, this.changed);
  readonly finds = new Finds(this.ask);
  readonly desk = new Desk(this.ask, this.shelf, (f, ok) => {
    this.leaving.say(ok ? { text: `${f.name} is here` } : { text: `TorBox doesn’t have ${f.name} any more`, bad: true });
    void this.changed();
  });
  /** Opens a page of the manager. */
  go: (href: string, how?: { replace?: boolean }) => void = href => location.assign(href);
}

const HERE = Symbol('manager');
export const provide = (m: Manager): Manager => setContext(HERE, m);
export const useManager = () => getContext<Manager>(HERE);
