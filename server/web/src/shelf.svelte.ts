import { askLibrary, savedKey, shelf, type Title, type Trouble } from './library.ts';

/** The library as this browser last heard of it. Every page looks at the same one. */
export class Shelf {
  /** Every title the server lists, also one whose last copy is gone. */
  all = $state.raw<Title[]>();
  /** Why there are none to show. */
  trouble = $state<Trouble>();
  asking = $state(false);
  key = $state(savedKey());
  /** Those that are being deleted don't count any more. */
  readonly films = $derived.by(() => this.all && shelf(this.all.filter(t => !this.#gone(t.id))));
  #gone: (id: string) => boolean;
  #again = false;

  constructor(gone: (id: string) => boolean = () => false) {
    this.#gone = gone;
  }

  /** `changed`: an answer that is already under way may be too old. */
  look = async (changed = false): Promise<void> => {
    if (this.asking) {
      this.#again ||= changed === true;
      return;
    }
    this.asking = true;
    const said = await askLibrary(this.key);
    this.asking = false;
    if ('titles' in said) {
      this.all = said.titles;
      this.trouble = undefined;
    } else {
      // Posters already here stay while the server is away, but not once this browser may not see them.
      const mayNot = said.trouble === 'signin' || said.trouble === 'notadmin';
      if (mayNot) this.all = undefined;
      if (!this.all) this.trouble = said.trouble;
    }
    if (this.#again) {
      this.#again = false;
      await this.look();
    }
  };
}
