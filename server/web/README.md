# The new Web Manager

The manager in its [approved design](../src/doors/web/redesign/README.md), made one page at a time. The server hands it out at `/new`; the manager at `/` stays the one in use until this one can do everything. So far there are **Films** and **Search**. A title, Notifications and Settings open in the manager in use, and so does signing in.

Search looks through the films here at once and asks TMDB by name once the typing rests. It never asks the server's AI (`kind=smart`).

It is Svelte, TypeScript and plain CSS. `npm run build` leaves plain files in `dist`, which are kept in git and built into the server (`../src/doors/web_page.rs`), so building or running the server needs no Node.

```sh
npm ci
npm run check && npm test
npm run build      # then commit dist as well
```

To work on it with a server running, start `MEDIA_CORE=http://10.0.0.5:8790 npm run dev` and open the address it prints. That shows the real library of that server. Sign in there with a device key: run `localStorage.mc_token = '…'` in the browser's console.

A new file in `dist` needs a line in `web_page.rs`; the test `the_new_web_manager_stands_beside_the_one_in_use` fails until it has one.

Archivo is under the [SIL Open Font License](src/archivo-OFL.txt).
