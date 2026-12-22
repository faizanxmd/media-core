# Afterglow

<img src="studio-panel.svg" width="408" alt="Media Core">

**The film ends. The feeling stays.** Afterglow takes its name from the light left in the sky after sunset. The name of the product remains **Media Core**.

## Dark mode only

Media Core stays dark on TV, phone, Mac and the web, even when the device uses light mode. This applies from launch through setup, menus, dialogs, playback and settings. There is no theme switch. Every accent uses the same dark surfaces.

Keep launcher icons, the Dock tile, TV banner and favicon dark. The accent changes the reflection within the lens. Use light lettering and glyphs for contrast on graphite. On a page we do not control, use the [wordmark on its graphite panel](studio-panel.svg). Keep posters and video in their original colours.

## Approved artwork

| Asset | Where it belongs |
| --- | --- |
| [Horizon](horizon.svg) | The full-colour symbol. A thin graphite rim encloses a Mulberry sunset, its reflection and two quiet rows of film perforations. Use the disc by itself for launchers and the browser tab. |
| [Scope Studio](studio.svg) | The horizontal wordmark. The custom capitals have a medium-weight O around Horizon. Use this for headers, pairing and the TV banner. All letters are outlines. |
| [Cutout](cutout.svg) | A fallback for a surface that accepts one ink only. Use the plain silhouette without perforations. It inherits the text colour when embedded inline. |

Keep the wordmark at its original 998 × 118 proportions. The O already contains the symbol. Give it space, keep it level, and avoid a second disc alongside the name. On artwork, darken the area behind the lettering if needed. If there is too little room to read the name, use Horizon alone with an accessible Media Core label.

For a quick size check, compare the wordmark at 96, 144 and 206 pixels wide. The fine perforations can disappear at small sizes. The O and the break between the words should remain legible.

## Opening through the O

Start on graphite. Use the actual Studio wordmark and the selected accent. The O is centred at (727, 59) in the 998 × 118 artwork. Keep the film horizontal as the camera moves in. The two rows of holes are part of the reflection.

| Elapsed time | Picture |
| --- | --- |
| 0–360 ms | Bring up the full name over 200 ms and hold it still. |
| 360–980 ms | Move the O to centre as it grows. The letters fall away between 400 and 780 ms. |
| 760–1340 ms | Advance the film by four 26-unit pitches in one smooth glide. It speeds up once and settles once, with no stops between holes. |
| 1160–1700 ms | Move through the glass. From 1240 ms the circular opening reveals the live destination. Clear the farthest corner before removing the overlay. |

Prepare the next screen underneath. It may be pairing, profile selection, Home or the manager. Never wait for the network to start the motion. Skip on interaction and honour reduced motion. Android runs this on a fresh launcher start, Mac when a main window opens, and web when the manager loads in the foreground. Returning from playback should preserve the existing window.

The Android and Mac artwork generator removes the ten stationary holes from the moving lens. The manager does the same with the embedded SVG. Draw the perforations at their original spacing, size and colour. Test all five accents, both screen orientations, a slow connection and a return from playback.

## Arc 03 · Contour

Contour has 53 general symbols and six quality badges. The six reference drawings are Home, Play, Pause, Audio, Favourite and Subtitles. Use the [compact artwork](icons/contour/20) at 20–24 logical pixels and the [large artwork](icons/contour/48) at 32 and above. Choose the drawing by the size on screen, then render at the device’s pixel density. Both inherit `currentColor`. Preserve the view box, hand-drawn contours and end caps. Do not apply a global stroke or add a background tile.

For new symbols, match the visual weight of these six. Home and Play have deliberate openings. Favourite has a closed silhouette. Use the caption frame as a reference for screen shapes and the bowed Pause bars for upright forms. Check recognition without labels and then check the accessible name. Compare related actions side by side at 20 and 32 px. Reserve the waveform for audio tracks and the speaker for volume.

### Dynamic quality badges

Use the approved [Contour badges](icons/contour/quality) in place of the fixed HD icon. Each SVG has the same 34 × 20 view box and custom vector lettering. Keep its aspect ratio, inherit the foreground colour and reserve the same width for all six values.

| Resolution class | Badge |
| --- | --- |
| 480p | [SD](icons/contour/quality/sd.svg) |
| 720p | [HD](icons/contour/quality/hd.svg) |
| 1080p | [FHD](icons/contour/quality/fhd.svg) |
| 1440p | [QHD](icons/contour/quality/qhd.svg) |
| 2160p | [4K](icons/contour/quality/4k.svg) |
| 4320p | [8K](icons/contour/quality/8k.svg) |

On details, use the source quality. During playback, show the current stream quality, including when **Auto** is selected. Auto describes the selection mode. Keep it separate from the badge. Wait for confirmed stream information before showing a badge. Give the control an accessible name including the resolution. HDR formats are separate indicators.

### Sharpness on phone and TV

- Render from the vector at the final pixel size. Honour each file’s own view box. Align the icon bounds to whole device pixels, preserve the aspect ratio and keep antialiasing on curves. Avoid rescaling cached bitmaps, including on TV focus changes.
- Compare Fast forward and Rewind as a mirrored pair. Look for a clear gap between chevrons, a distinct tip on the Speed needle and two separated indicators on Server. Check the small and large assets in neutral and accent colours.
- Inspect on a phone and on a TV at viewing distance, including over bright footage with the player controls visible. Check the resting and focused sizes. The asset collection defines available symbols. Placement, optional features and solid states are separate decisions.

## Surfaces and controls

Direction D pairs matte controls with a single smoked-glass panel over moving pictures or artwork. Keep permanent surfaces opaque. Buttons remain distinct from one another, while related settings share a background and use fine dividers aligned with the text. The image can show through the panel without competing with labels.

| Element | Approved reference |
| --- | --- |
| Action buttons | Opaque graphite `#25262C`, 9 px corners, subtle top edge. Use the light accent and dark ink for the primary touch action. |
| Temporary panel | One dark surface with a fine light edge and 13 px corners. The study uses a graphite gradient at 78–89% opacity over a 22 px background blur. Use opaque graphite when blur is unavailable, too costly or reduces legibility. |
| TV focus | Resting actions stay graphite. The focused control gets a solid warm white fill `#F4F2F0` with dark text and icons `#121317`. Keep focus distinct from selection. |
| Pressed state | A slight inset and brief compression. Keep the hit area stable and the icon sharp. |

These sizes describe the reference study. Adapt spacing and input targets to each platform. Check the controls over bright and dark scenes, with focus moving between the action row and settings. Avoid glowing edges, stacked translucent layers and individual glass tiles for every setting.

## Motion and interaction

Give commands the immediate response of Precise and use Fluid movement for menus. These timings are the design reference for phone, TV, Mac and web. Preserve the platform's input behaviour.

| Interaction | Timing | Behaviour |
| --- | --- | --- |
| Play, pause, seek and selection | Immediate | Dispatch on activation. Acknowledge input on the next frame. Reflect confirmed playback state as soon as it arrives. |
| Button press and release | 60 ms in, 80 ms out | Compress the surface to 98% with a slight inset. Keep the hit target fixed. |
| Focus movement | 110 ms | Move the highlight directly to the new target. Move logical focus immediately. Enter activates the current target even during travel. |
| Temporary panel | 225 ms in, 155 ms out | Fade and lift the surface by 14 logical pixels on entry. Reverse on dismissal. Keep the underlying picture fixed. |

Use `cubic-bezier(0.2, 0.82, 0.23, 1)` for focus and panel movement. On a new input, redirect from the current position. Never queue intermediate focus stops. Keep the selection check distinct from the moving highlight. On dismissal return focus to the opener.

Respect reduced motion. Remove travel, scaling and timed transitions. Keep immediate colour, inset and selection feedback. Test rapid direction changes, repeated play and pause, dismissal during entry and keyboard or remote focus return.

## Spacing and layout density

Balanced is the default. Offer Compact and Roomy as optional density preferences. Changing density adjusts spacing and the amount of artwork in view. Keep text readable, preserve touch targets and leave room for the focused TV poster to grow. Density is independent of which sections and tabs are visible.

| Density | Phone side margins | Poster gap | Section gap | Columns at 360 dp | Posters across at 1080p on TV |
| --- | ---: | ---: | ---: | ---: | ---: |
| Compact | 12 dp | 8 dp | 16 dp | 4 | 9 |
| Balanced | 20 dp | 12 dp | 24 dp | 3 | 8 |
| Roomy | 24 dp | 16 dp | 32 dp | 2 | 6 |

The phone values are reference measurements. Adapt the grid to the available width and system text size. On TV, Balanced preserves the existing 1920 × 1080 layout with 80 px side margins, 20 px poster gaps, 56 px between sections and 200 × 300 px posters. Check focus clearance in every mode.

## Phone Home and navigation

Home contains the whole collection. Keep Search beside the wordmark. The three-line menu opens Downloads and Settings by default. Settings → Appearance → Bottom navigation replaces the menu with Home, Downloads and Settings along the bottom. Hide the bar during search, on title pages and in nested settings.

Continue watching sits above Recently added. Each row has a still, original title artwork in a 40 dp slot, progress, time remaining and a direct resume button. Use the series logo and episode number for shows. Fall back to Newsreader if the logo is unavailable.

- Hide an empty shelf and give the space back to the library. One title takes one row.
- Show two rows for two or more titles. For longer lists, add See all with the total count, a fading scroll indicator and gentle alignment to the nearest row after scrolling.
- Scroll the shelf vertically without moving the library. Preserve each scroll position while browsing the other. Keep Recently added in date order even when a title is also in progress.

Start with a mixed grid, labels on and Balanced spacing. Keep sorting and filtering beside Recently added. Offer grouping by year in the same collection. Changing the view must preserve Continue watching and never add destinations to navigation. Check gesture handling on a physical phone, especially when a swipe crosses from the shelf into the grid.

Use one list of search results. On details, fade the backdrop behind the original logo, metadata and controls. Place Download and Info beside Play. Offer Restart when there is a position or watch history. More holds the watched toggle, plus Fix match and Delete from disk for admins. Show three lines of synopsis with Read more when needed. Keep the faint backdrop on Media information. Series retain the season selector and episode rows.

### Phone player C

Keep the picture clear when controls hide. Place the title and confirmed resolution above the timeline, elapsed time and time left. Play sits at the right thumb by default. Move it to the left with the left-handed player setting. Audio, subtitles and episodes open below the upper controls over a darkened edge of the picture. Keep the active option visible.

Double-tap either side to move ten seconds. Show the signed change on that side with a soft edge shade. Add consecutive taps in the same direction and clamp the jump to the available time. Avoid boxes and rotating arrows.

### Phone acceptance checks

- With five or more in-progress titles, swipe from the shelf across the grid boundary, then reverse the gesture from within the grid. Only the list under the initial touch should move. Check row alignment and See all. The shelf uses one row below 590 dp of available height or when enlarged text makes two rows impractical. In short landscape windows, leave See all accessible and reserve the remaining space for the collection.
- Check *Harry Potter and the Deathly Hallows: Part 2* at 320 and 360 dp wide, with normal and enlarged text, both with and without a logo. Check Resume, Restart, Download and Info, synopsis expansion and the fallback title.
- Switch navigation styles and reopen the app. Verify that only the selected navigation is visible, that switching tabs preserves scroll positions and that the Back gesture returns to Home.
- Open a search result, return, and check the query and position. Verify a download, a failed download and playback offline.

## Phone typography

Direction B reserves Newsreader for featured films and series, including the titles in Continue watching. Figtree carries the interface and the smaller poster labels. Keep supplied title artwork, posters, the Studio wordmark and subtitle styling intact.

| Role | Family | Phone setting |
| --- | --- | --- |
| Details fallback | Newsreader | 27 sp, 30 sp line height, up to three lines before expansion |
| Continue watching fallback | Newsreader | 17 sp, 19 sp line height, up to two lines |
| Current title in the compact player bar | Newsreader | 20 sp, 23 sp line height, weight 480, optical size 20, tracking −0.028 em |
| Section headings, card labels, descriptions, metadata and controls | Figtree | Use the existing [phone type scale](../apps/android/phone/src/main/java/app/mediacore/phone/Theme.kt). Use tabular figures for changing numbers. |

Preserve title casing and punctuation. Allow up to three lines on details. The compact player title has one line. Check long titles, subtitles after a colon, non-Latin fallback and larger system text on a narrow phone. The fonts and their licences ship with the app. TV keeps Source Sans 3. Mac and web typography remain unchanged.

## Colour and personalisation

Public artwork, the browser favicon and packaged icons use Mulberry. The launcher starts in Mulberry until a local accent is saved. The Mac Dock, Android launcher and TV banner then follow that choice. Inside an app, the selected accent changes the light reflected in the glass, including the O. The shape, graphite surround and lettering stay fixed. The sky, water and highlights have individual colour stops in the [palette](palette.json). A single tint over the disc would also colour the metal.

| Accent | On dark backgrounds | Deep shade | Reflection |
| --- | --- | --- | --- |
| Neutral | `#EEEDE9` | `#343536` | Silver |
| Mulberry | `#CE94BC` | `#743963` | Twilight |
| Dusty Rose | `#E79CAF` | `#783A49` | Pink evening |
| Sand | `#D4B896` | `#684B32` | Golden hour |
| Denim | `#91A8D6` | `#374E7A` | Blue hour |

Neutral is the default inside the apps. Preferences stay on the device or in the browser, independent of server and viewer profile. Changing the accent leaves movie artwork, video, subtitles, error colours and warning colours alone. Use accent colour sparingly for actions, selection and progress. Preserve focus shapes, labels and checks so colour alone never carries the meaning.

| Platform | Choose an accent | Behaviour |
| --- | --- | --- |
| Android TV | Settings → Look → Accent colour | Left and right change the setting. The wordmark updates in Settings. Focused Play uses the deep shade with light text, or a light fill with dark text for Neutral. |
| Android phone | Settings → Appearance → Accent | Available to viewers and admins. The wordmark and primary actions use the accent. Navigation stays neutral. |
| macOS | Settings → Appearance → Accent colour | The picker previews the wordmark. The selection applies to the connection and profile screens, primary actions, playback and library progress. |
| Web manager | Settings → Media defaults → Accent | Applies to controls and the wordmarks in the header, setup and sign-in. The browser saves the choice for this origin. If storage is unavailable the selection lasts for the page session. |

Existing TV choices map to the closest new shade when read. White becomes Neutral, Blue becomes Denim, Ember becomes Sand and Red becomes Dusty Rose. An absent or unknown choice uses Neutral. The old value remains in storage until a new choice is made.

## Building the assets

The master files are [Horizon](horizon.svg), the [Mac shell](dock.svg.in), the [Studio lettering template](studio.svg.in) and the [palette](palette.json). Edit the masters, then regenerate. Keep the lens colours in the Mulberry entry aligned with the source SVG. The generator and manager each replace just those colours. The native accent definitions live in [Android Brand](../apps/android/common/src/main/java/app/mediacore/common/Brand.kt) and [Mac Theme](../apps/mac/Sources/MediaCore/UI/Theme.swift).

From the repository root, use Python 3.10 or later with Cairo, CairoSVG and Pillow. These tools are needed for artwork changes only.

```sh
python3 -m venv /tmp/media-core-brand
/tmp/media-core-brand/bin/python -m pip install CairoSVG==2.7.1 Pillow==13.0.0
/tmp/media-core-brand/bin/python brand/generate.py
/tmp/media-core-brand/bin/python brand/generate.py --check
```

The check compares SVG content and decoded PNG pixels. Different system Cairo versions may rasterise an edge differently. Review any differences before replacing the checked-in files.

- Android TV and phone share the core library resources. The adaptive foreground uses a 62 dp canvas within 108 dp, with a separate graphite background. The five launcher aliases link to the same MainActivity. Keep their names aligned with the Android Accent enum. Only Mulberry starts enabled. Deep links and sharing stay on the activity. Changes wait half a second for TV navigation to settle. Android 13 and later switch aliases together. Earlier versions enable the new alias first. Launcher caching can delay updates, some home screens may remove a pinned shortcut, and some TV launchers use the packaged banner.
- Mac uses the same PNGs through SwiftPM during development and the application resources when packaged. The Mac build turns the 1024 px icon into an icon set with the system tools. AppKit changes the running Dock tile. Finder and the pinned icon after quitting use the packaged Mulberry artwork. Run `swift apps/mac/scripts/preview-dock.swift` on a Mac to cycle through all five colours in the Dock without building or installing the app.
- The Rust server embeds the palette, Horizon and Studio in the manager response. No external asset host or additional request is needed. Rebuild the server after changing those files.

## Release checks

1. Run the generator check and `node --test server/tests/downloads.test.cjs`. Run the repository checks in [AGENTS.md](../AGENTS.md).
2. On the packaged apps, switch through all five choices. Check that the O follows the accent without changing the wordmark width. Restart and verify that the choice persists in the running Dock and the Android launcher. Check that only one launcher entry remains and that links and sharing still work.
3. Check the TV banner, masked Android icons, Mac Dock icon and browser tab at their actual display sizes. Confirm that the TV focus indicator and phone selection check remain visible.
4. Switch the OS between light and dark while the app is open and cold-launch in each mode. Check that surfaces, controls and icons stay dark. Try bright and dark artwork, a missing poster and a playing video. Check legibility and confirm that hiding playback controls removes the interface completely.
