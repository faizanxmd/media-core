import { getContext, setContext } from 'svelte';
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
  readonly changed = async () => {
    await this.shelf.look(true);
    this.version++;
  };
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
