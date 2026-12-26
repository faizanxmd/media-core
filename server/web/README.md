# The Web Manager

The manager uses the apps’ graphite and Mulberry theme with the [original layout](../src/doors/web/redesign/README.md), at `/`. The manager before it is at `/old`, with the same addresses after the `#`, and the foot of every page leads to the same page there.

Only the old one has: release preferences for one title, "Fix match", linking progress between titles, and playback health.

Search looks through what is here at once and asks TMDB by name once the typing rests. It never asks the server's AI (`kind=smart`). A written wish for a release goes to the server as `note` when it is sent. The server turns it into rules and chooses; the page shows what it couldn't apply.

The manager asks `/api/releases/find` for a background check of up to three ready releases. It reads frame ratios and picture samples from `/api/releases/progress` as each arrives, then asks for the final ranking with `probe: false`. The server remembers up to 512 file observations for six hours in `v2/release-measurements.json`, keyed by torrent hash and filename. A sample describes one scene and can differ from other scenes.

The server deletes at once and everywhere, so the page keeps a delete to itself while Undo is offered (`src/leaving.svelte.ts`). It sends it then, when the page is closed, and before anything is added.

It is Svelte, TypeScript and plain CSS. `npm run build` leaves plain files in `dist`, which are kept in git and built into the server (`../src/doors/web_page.rs`), so building or running the server needs no Node.

```sh
npm ci
npm run check && npm test
npm run build      # then commit dist as well
```

To work on it with a server running, start `MEDIA_CORE=http://10.0.0.5:8790 npm run dev` and open the address it prints. That shows the real library of that server. Sign in there with a device key: run `localStorage.mc_token = '…'` in the browser's console.

A new file in `dist` needs a line in `web_page.rs`; the test `the_web_manager_is_there_before_pairing_and_the_old_one_beside_it` fails until it has one.

Figtree is under the [SIL Open Font License](src/figtree-OFL.txt).
