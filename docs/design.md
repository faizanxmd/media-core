# Design

UI principles across Media Core's three clients. Exact colours, typography, spacing and motion tokens live in the code — read those files rather than duplicating numbers here:

- **TV (`android/app`):** [Design.kt](../android/app/src/main/java/app/mediacore/Design.kt)
- **Phone (`android/phone`):** [Theme.kt](../android/phone/src/main/java/app/mediacore/phone/Theme.kt)
- **Web (`engine/web`):** [app.css](../engine/web/app.css)

## Shared principles

- **Dark, flat, quiet:** One near-black canvas, one corner radius per platform, no neon glows, no clutter. Nothing on screen while a film plays.
- **Minimal metadata:** Clean audio and subtitle names (no raw filenames or codec dumps); state each fact once. Technical details live in Details.
- **Icons:** Filled Microsoft Fluent System Icons (`AppIcons.kt` / web SVGs), plus stroked UI vectors on TV (`Design.kt`).
- **Original or Light:** Clients measure connection speed against `/api/v1/speedtest` and switch to a Light copy when the link is too slow, or offer a one-tap/one-click switch after repeated stalls.
- **No chapters** in the TV or phone players.

## TV (`android/app`)

- **Fixed 1920 × 1080 board grid:** Screens use `.px` and `.fs` (`Design.kt`) scaled from `wide / 1920` (with system font scale divided out) so layout stays identical on 1080p and 4K TVs.
- **Legibility at 10 feet:** Source Sans 3 at weight `>= 500` scaled up slightly for 4K upscaling; backdrops sit behind dark fades, vignette and pre-baked off-UI-thread shadows (`Art.kt`) — no `Popup` windows or live blurs.
- **Focus & accent:** Selectable accent colour in Settings (default Blue) used sparingly for focused Play/Resume, progress bars and Settings headings. Cards and episode stills scale slightly (`1.05`) with a crisp light border on focus; other buttons do not scale.
- **Four screens (`Root.kt`):** `Home`, `Detail`, `Pending`, `Settings` — no top tabs, grids or Search. `Continue watching` puts title and time left under wide art; `Recently added` posters carry no text below.

## Phone (`android/phone`)

- **Thumb-first, portrait browse / landscape player:** Minimum `48 dp` touch targets, no hover/focus state (controls dim when pressed, no ripple), and a fixed bottom bar (`Home`, `Films`, `Shows`, `Search`).
- **Blue for Play only:** Because there is no D-pad focus, Accent blue marks Play and nothing else.
- **Offline downloads:** One Download button on title pages for what Play would start; finished downloads appear under `On This Phone` on Home.
- **Gestures:** Tap toggles controls, double-tap sides skips 10 s, horizontal drag scrubs with the thumbnail strip, and track/episode menus open as a right-hand list over the video.

## Web (`engine/web`)

The site is built for a mouse and keyboard on a desktop and for touch on a phone. It splits cleanly into watching and managing, and each has one obvious way in.

- **One bar, two halves:** A single top bar. On the left, the watching places: `Home`, `Films`, `Shows`. On the right, `Search` (`/` or Ctrl/Cmd-K), then, for people who manage, a Downloads button and a Settings gear. The Downloads button carries a ring that fills with overall progress and a count of what's working, so live activity is always in sight without a panel. No sidebar, no bottom tabs, no drawers. On a phone the places fold away (Home is the logo) and detail pages show a back arrow in place of the logo.
- **Watching:** Home leads with one large feature (what you were watching, else the newest title) and rows below: Continue watching, Recently added, Films, Shows. Films and Shows are full grids with a filter and a sort. A title page has one row of buttons (Play or Resume, Start over, Watched), then episodes, then Details: people on one side, the file and where it plays on the other. When something can't play somewhere, the reason is written under the marks, not hidden in a tooltip. Managers get one `Manage file` link there; nothing else about managing sits on watching pages.
- **Managing (`manager.js`):** Every managing task is a page with its own address, so Back always works:
  - `#/downloads`: paste a link (or paste anywhere in the site) to check it. The check shows four figures (size, download time, standardize time, space needed), then three plain rows to change where it saves, which tracks it keeps and whether it adds a Light copy. Jobs below, live, with the state as a coloured word at the start of each line.
  - `#/settings`: tabs for `Library` (storage, then the list of files with a `Needs AAC` filter), `Devices` (requests waiting, add by code, paired devices), `Server` (health, server settings, download speed and how many at once, the apps, the tools) and `Appearance` (the accent colour). People who can only watch see just Appearance.
  - `#/files/<id>`: one file. Where it plays, what's in it, and a short list of things to do with it (Standardize, add or delete a Light copy, delete). A show lists its episodes, each opening its own page.
  - `#/files/<id>/standardize`: the track list, with a bar pinned to the bottom that always shows what will happen, how long it takes and the Standardize button.
- **Own CSS tokens (`app.css`):** Dark, near-black surfaces, Inter, one accent the person picks. Fixed `rem` scale (10px, 11px on phones) so wider windows show more content rather than bigger text. No boxed label/value cards: big figures, plain rows and hairline dividers. One content column (`.wrap`) for every non-hero page.
- **Player (`player.js`, `player.css`):** Its styles are all scoped under `#player`. The site never reuses the player's class names or element ids unscoped.
