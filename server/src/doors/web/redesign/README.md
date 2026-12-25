# The web manager's new look

This is the approved design of the web manager, as pages you can click through. Everything in it is made up: titles, posters, releases and devices. The server does not include or serve this folder. The real pages are made in [server/web](../../../../web/README.md), one at a time, and stand at `/new` until they can replace the site.

Open `page.html` in a browser. `page.html#check` clicks through every page and prints the result in the console.

## The design

- Near-black everywhere. A title's own page takes a dark colour from its poster. Light, dim and surface shades are all mixed from that one colour (`--g` in `style.css`).
- Archivo, heavy and tight for headings. Square corners. No cards, side panels, tables or helper text.
- **Films** shows posters and nothing else: no captions, states or buttons.
- **A title's page** says what is happening only while something is. It should get simpler, not fuller.
- **Releases** are dots placed by size, in a row for each kind. A dot that breaks a rule fades but stays in place. A hollow dot has to be fetched by TorBox first. The light row is the suggestion; a title you already have gets none.
- **Delete** is one click, with Undo instead of a question.
- **Notifications** holds only what needs you, then earlier problems.
- No watching here: that is what the apps are for.

## Connecting it

Read the page being replaced first (`titles.js`, `title.js`, `releases.js`, `manage.js`, `settings.js` in the folder above). It handles cases this design skips. `sample.js` describes the data each page needs and goes away at the end.

1. Films (`/api/v2/library`) and search (`/api/tmdb/search`). Done.
2. A title's page (`/api/v2/title/{id}`, `/api/tmdb/details`) and its releases (`/api/releases/find`, `interpret`, `prefs`).
3. Its actions: get (`/api/torbox/grab`, `add`), switch (`/api/v2/editions/default`), save (`/api/torbox/download`), remove from the server (`/api/v2/files/remove-local`), delete (`/api/library/delete`, `/api/torbox/delete`), wrong film (`/api/library/match`), progress (`/api/jobs`).
4. Series: seasons, episodes and whole-season packs (`/api/torbox/discover`).
5. Notifications: devices asking to join (`/api/pair/*`), stopped downloads, problems (`/api/v2/journal/problems`).
6. Settings (`/api/releases/prefs`, `/api/devices`, `/api/system`, `/api/v2/cache`, `/api/v2/journal/plays`). Then these files replace the old ones and this folder goes.

## Still to decide

- **Waiting and failing.** Films and search have their waiting, failing and empty states. Finding releases takes seconds, and TorBox, TMDB or the server can be down. The other pages have no waiting or error state yet.
- **Undo.** The server deletes at once. The request has to wait until Undo is over, also when the page is closed first.
- **Checking files.** The server answers quickly, then reads a few files and may change its suggestion. A row must not move just as you click it.
- **Page colour.** Something has to pick it from the poster, dark enough for light text.
- **Not designed:** first setup and sign-in, filters and sorting, merging copies, clearing the playback cache, many downloads at once, what is playing now, and playback timelines.
