# Engine API

Two ports. The site's port (8780) serves the website and the admin API under `/api/`. The apps' port (8790) serves the apps' API under `/api/v1/`, streaming, the download page and WebDAV. Both answer the home network only, and every route needs a device key (`Authorization: Bearer mc_…`, or the browser's session cookie) except the open ones below. JSON in, JSON out; errors are `{"ok": false, "error": "<code>", "message": "<for people>"}`.

**Stability.** Everything under `/api/v1/` is the apps' API: stable across 1.x, versioned by `"api"` in `hello` (now 1), which goes up only when an older app can no longer talk to the server. Everything else under `/api/` belongs to the website and may change in any release; scripts should use the `media-core-engine` commands instead. `engine/apidoc_test.go` fails if a `/api/v1` route is missing from this page.

Finding the server: besides `hello`, the apps send the UDP message `media-core?` to port 8790 as a broadcast, and the server answers devices on the home network with the same JSON as `hello`.

## Open (no key)

| Route | What |
| --- | --- |
| `GET /api/v1/hello` | name, `lan` addresses, `remote` addresses (when an add-on serves them), `api`, `pair`, `version`, the TV app's version |
| `POST /api/v1/pair/start` `{kind: tv\|phone\|macos\|web, name}` | a code to show: `{code, poll, url, expires_in, interval}` |
| `POST /api/v1/pair/poll` `{poll}` | `{state: pending\|approved\|denied\|expired}`; on approved, an app gets `{token, role, name}` once (a browser gets its cookie instead) |
| `GET /api/v1/prove?k=<16 hex>&n=<nonce>` | `{mac}`: HMAC-SHA256 of the nonce, keyed by the hash of the key whose hash starts with k; 404 if none. Lets an app check the server before sending its key |
| `GET /api/setup/state` | `{claimed, name, locked_s?}` |
| `POST /api/setup/claim` `{code, name}` | turns the setup code into the first admin (this browser) |
| `GET /api/v1/app`, `/api/v1/phone-app` | the apps' versions; `app.apk`, `phone-app.apk` the files |
| `GET /` on 8790 | the download page |
| `/dav/…` | read-only WebDAV, with its own password (`webdav.pass`, user `media-core`) |

Unauthorised: `401 {"error": "pair"}` (no key, or a removed one: pair again); `403 {"error": "setup"}` (nobody has set the server up yet); `403 {"error": "admin"}` (a player key on an admin route).

## Player (any paired device)

On port 8790 (and 8780): `POST /api/weblog` (the web player's log), `GET /api/v1/home`, `movies`, `shows`, `search?q=`, `item/{id}`, `me`; `POST /api/v1/progress {id, pos, dur, ended}`, `watched`; `GET /api/v1/stream/{id}` (range requests), `sub/{id}/{n}`, `thumbs/{id}`, `img/{size}/{path}`, `speedtest?bytes=`. The website's player also uses `hls/…` and `web/…`.

## Admin

On port 8780.

- Downloads: `POST /api/probe {url}` says what a link is and returns `{probe, plan}` (`probe.streams` lists its audio and subtitle tracks; `plan.tracks {manual, audio, subs}` keeps only those stream indices; `eta_s`, `free_bytes`, `std_est_sec`, `std_aac` and `std_bps` estimate the download and the standardizing after it); `POST /api/jobs {probe, plan}` starts it; `POST /api/quick {url, kind?, title?}` does both; `POST /api/plan` re-plans a probe. `GET /api/jobs`, `POST /api/jobs/{id}/{action}` (pause, resume, cancel, retry and the like), `POST /api/clear` (clears finished ones), `GET /api/events` (live events), `GET /api/system` (disk, health, what's playing), `POST /api/settings` (download settings), `GET /api/cover`.
- Internal to the website (may change any time): `/api/manager/*`, `/api/setup/*`, `/api/library*`, `/api/cover`, `/api/settings`, `/api/clear`, `/api/weblog`, and the web player's `hls/…` and `web/…`.
- Library: `GET /api/library`, `POST /api/library/delete`; Manager's `GET /api/manager/titles`, `POST /api/manager/light`, `POST /api/manager/light/delete`, `GET /api/manager/tracks/{id}[?audio=1,2&subs=3]` (a title's audio and subtitle tracks and what standardizing would do, for every track or the choice given; with `size`, `free_bytes`, `need_bytes`, `est_sec` and `std_bps` for the estimate), `POST /api/manager/standardize {id, tracks?}` (standardizes a title already in the library, as a job).
- Devices: `GET /api/devices` (`{devices, waiting}`), `GET /api/pair/{code}`, `POST /api/pair/approve {code, name?, role?}`, `POST /api/pair/deny {code}`, `POST /api/devices/{id}/revoke`.
- Server: `GET /api/setup/config`, `POST /api/setup/config {library?, make_folders?, name?, tmdb_key?}` (restarts the engine; refused while something plays or downloads), `GET /api/busy` (`{busy, why}`: whether something plays or downloads, as `upgrade` checks it), `GET /api/tools`.

The routes are registered with Go's `http.ServeMux` patterns, so `grep -n HandleFunc engine/*.go` lists every one; `engine/auth_test.go` checks each needs a key.

## core-engine admin (`player/server`)

On core-engine's one HTTP port (8790), for admin keys only (`403 {"error": "admin"}` for a player key). `player/server/src/api.rs` `ROUTES` lists every route, and `tests/api.rs` checks each needs a key.

- Downloads: `POST /api/jobs {url, kind?, title?, year?, season?, episode?}`. With only `url` (or `kind: "auto"`) the job shows a title read from the link while it downloads, and once the files are in, the engine reads the biggest video's, its folders', the archive's and the link's names to decide film or show, title, year, season and episode. A season pack joins a show folder already in the library. `GET /api/jobs`, `POST /api/jobs/{id}/{pause|resume|cancel}`, `POST /api/clear`.
- Library: `GET /api/library` gives `{movies, shows}` as the apps see them, plus `match` (`ok`, `none` when TMDB had nothing that fits, `pending` before the first lookup, `off` without a TMDB key), `pinned` (matched by hand), and for shows `missing` (`[{season, episodes}]`, aired episodes not in the library, specials left out) and `missing_count`. `POST /api/library/delete {id}`, `POST /api/library/rescan`.
- Matching: `GET /api/tmdb/search?q=&kind=movie|show&year=` (or `?id=` for an item's own title and kind) gives `{kind, query, results: [{tmdb, title, year, poster, overview}]}`. `POST /api/library/match {id, tmdb}` sets a film or show to that title, fetches its details at once, and keeps the choice through later syncs. `POST /api/tmdb/sync` looks up what's new (also at start and twice a day; shows still airing are looked up again every three days). Automatic matching only takes a result whose name matches and whose year is within one; anything else is left as `none`.
- Now playing: `GET /api/playing` gives `{playing: [{device, device_kind, id, type, title, show?, season?, episode?, pos?, dur?, since}]}`, one per device and title.
- Problems: `GET /api/events` gives `{events: [{at, kind, message}]}`, newest first, at most 100 (kept in `<state>/events.json`): failed downloads, films that wouldn't open, TMDB not answering. `POST /api/events/clear`.
- Server: `GET /api/system` gives `name`, `version`, `update {latest, available, checking?, failed?}` (GitHub's newest release, looked up in the background every six hours), `uptime`, `machine {disk {total, free}, memory {total, available, engine}, cpu, load, cpus}` (what can't be read is left out), `movies`, `shows`, `library_bytes`, `playing`, `problems`, and the stream counters. `GET /api/tools`.
- Devices: `GET /api/devices` (`{devices, waiting}`), `GET /api/pair/{code}`, `POST /api/pair/approve`, `POST /api/pair/deny`, `POST /api/devices/{id}/revoke`.
