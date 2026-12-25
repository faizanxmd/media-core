import { askLibrary, shelf, type Title, type Trouble } from './library.ts';

/** The films as this browser last heard of them. Every page looks at the same ones. */
export class Shelf {
  films = $state.raw<Title[]>();
  /** Why there are none to show. */
  trouble = $state<Trouble>();
  asking = $state(false);
  readonly key: string;

  constructor(key: string) {
    this.key = key;
  }

  look = async () => {
    if (this.asking) return;
    this.asking = true;
    const said = await askLibrary(this.key);
    this.asking = false;
    if ('titles' in said) {
      this.films = shelf(said.titles);
      this.trouble = undefined;
      return;
    }
    // Posters already here stay while the server is away, but not once this browser may not see them.
    const mayNot = said.trouble === 'signin' || said.trouble === 'notadmin';
    if (mayNot) this.films = undefined;
    if (!this.films) this.trouble = said.trouble;
  };
}
