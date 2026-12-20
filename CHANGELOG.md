# Changelog

## [Unreleased]
- Web manager: open shows by season, check season packs in TorBox and queue verified episodes together. Save cloud episodes in bulk or choose a single episode.
- Web manager: Settings now links to separate pages for activity, release preferences, storage, appearance, devices, connections, playback health, viewing history and the engine.
- Playback diagnostics & QoE: explicit attempt-to-connection correlation across prewarm handoff, reconnects and retries (with safe legacy fallback that avoids attributing a next prewarm to a closed play), distinguishing session prewarming, engine index warmth and disk cache warmth.
- TV & Core Player diagnostics: record TV UI spinner, warning and silent-freeze transitions with durations, stop blaming "Slow connection" from elapsed buffering without confirmed network trouble, capture playhead/buffer/frame/decoder conditions around seeks and stalls, and compute deduplicated QoE metrics (marking unavailable historical signals as unknown).
- Engine & Web manager: timestamped engine, cache and upstream events aligned on the Settings playback timeline with QoE summary and explicit gaps/uncertainty; safe confirmed admin control (`POST /api/v2/cache/evict`) to clear one inactive cloud movie's cache for cold tests while preserving watch progress; background thumbnail job diagnostics with safe failure reasons, yields, retry times and partial scrub previews from resumable checkpoints.
- Web manager: expand a playback attempt in Settings to see player events, seek timing and stall durations.
- Engine: playback health keeps detailed app and server diagnostics locally for up to seven days, including connections from older players. Recent sessions survive restarts and can be cleared with playback health.
- Web search uses DeepSeek for misspellings, plot clues and franchises. Verified matches are cached on the server for an hour. Direct title lookup runs only as a fallback.
- Web manager: rebuilt around one list of titles. Each title has its own page with its copies, the current release's picture, sound and aspect ratio, and the releases it could switch to. Search finds titles here and on TMDB, and takes links and magnets. Settings holds activity, defaults, storage, devices, connections, diagnostics and privacy.
- Release preferences: set what you prefer or require (framing, picture, HDR, audio language and format, size) for all titles or one title, even before adding it. A typed instruction such as "Prefer IMAX and require English audio" fills the fields, read by DeepSeek when it is set up and allowed, or on the server otherwise. Releases are ranked by picture and sound, then by smaller size, with one reason of at most 120 characters. Only the few best instant releases are read, and an IMAX claim gets one single-frame spot check.
- Switching to another release keeps the old copy. Removing a server copy asks first and says when it is the last one. Failed downloads can be retried, and TorBox downloads get a fresh link.
- Engine: `/api/torbox/curate` and `/api/torbox/pick` are gone; `POST /api/releases/find`, `/api/releases/prefs`, `/api/releases/interpret`, `GET /api/tmdb/details` and `POST /api/v2/files/remove-local` replace them for the manager.
- Library manager: use Link progress to confirm that two versions of a film or episode are the same cut. Each profile keeps its most recent position.
- Mac: retry progress after pausing, closing or finishing playback, even after reopening the app. Mac and Android keep the original playback time so delayed updates cannot undo a newer resume point.
- Engine: cached cloud playback no longer drops to small range requests when an origin is merely slow to answer (up to about 3 s) or pauses briefly mid-film. After a real silence it uses bounded ranges that grow, tries one request for the rest again once they work, and keeps ranges only if the origin goes silent a second time; a dropped range is retried as a range. Diagnostics and playback health record the origin's first-byte wait, timeouts, fallbacks and the engine's reconnects to it, apart from the app's own reconnects, and leave them empty when unknown.
- Engine: playback health keeps each attempt's engine version and build, network rate and trouble, buffer ahead, frames shown and dropped, and the decoder and sound path, leaving unknown figures empty. An attempt that stops reporting is kept as `unfinished`, never as a crash, and a late final report replaces it. `GET /api/v2/telemetry/attempts?days=30` lists the rows. Telemetry deletes now say when they fail, and playback health counts rows the database refused.
- Linux installer: keep the existing user service and configuration during upgrades. Run `sh install.sh --rollback` to restore the previous binary.
- Server: `python3 scripts/backup.py` saves a daily V2 library snapshot with profiles, settings and paired devices.
- Engine: If a TorBox stream goes silent during cached playback, retry from the first missing byte in smaller ranges so playback can start without reopening the film.
- Engine: a next-episode prefetch rule runs in shadow mode. Near the end of an episode it notes that it would fetch the next one, and playback health scores that against what viewers did (how often right, how many binges it caught, how far ahead). Counts only, no titles; nothing is fetched. System shows it, with the read-ahead trial, under "On trial, not acting".
- Viewing history (opt-in per profile) also keeps sound and subtitle choices (whether the viewer picked them or the player did), title pages opened, and searches made and whether they found anything; never what was typed, and nothing from the web manager. System › Viewing history › Show lists them, and Delete clears them with the rest.
- Web manager: System › Viewing history › Show lists a profile's titles by time watched (finished, left, rewinds, skips) and draws a heatmap of how often each part of a picked title was watched. Only profiles that turned history on have any.
- Core Player diagnostics tell a failing video decoder, audio decoder and audio output apart (`video_decoder`, `audio_decoder`, `audio_output`) instead of a general `device`.
- Engine diagnostics: plays over plain HTTP (`/api/v1/stream`) show as one record per film and device, with the number of range requests and the bytes they asked for. Downloads are left out.
- Engine diagnostics: each engine connection now belongs to at most one playback attempt (a retry no longer claims its predecessor's connections), and connections from players without a device id that could belong to several attempts are marked ambiguous instead of guessed.
- Core Player: an adaptive read-ahead rule runs in shadow mode only; each attempt records what it would have chosen, and playback health tables that against real stalls. Playback is unchanged.
- Web manager: playback health warns when a fifth or more of the last two days' plays on one platform failed to start (10 plays or more), when a new version looks worse, or when telemetry rows were dropped.
- `core-engine diag --scenario <attempt>` turns a reported playback attempt into a replay script; files dropped in `player/core/tests/data/scenarios` are replayed by the player's tests on the test clip.
- Web manager: playback health also shows seek time and the share of playing time spent stalled per app version, and flags a newer version that starts slower or fails more than the one before (only with at least 20 plays on each side).
- Engine: local telemetry in `<state>/v2/telemetry.db`, never sent anywhere. Playback health (outcome, start time, stalls by app version, platform and source; no titles or devices) is kept 90 days and can be turned off. Viewing history (watched stretches, pauses, seeks, rewinds, resumes, abandons, completions and a per-film heatmap) is off until turned on for a profile. Both can be deleted at once from System, and deleting a profile deletes its history.
- Web manager: System shows recent playback attempts (outcome, start time, stalls, seeks, playhead, what the engine sent, and the reason when one failed). `core-engine diag` prints the same on the server, a line each.
- TV, phone and Mac: each playback attempt's diagnostics go to the engine (at the first picture, every 30 s, and when it ends or fails), best effort and never in the way of playback.
- Engine: playback diagnostics. Apps report each attempt to `POST /api/v1/diag`; admins see live and recent attempts at `GET /api/v2/diag`, joined to what the engine saw of the same core:// connection (open time, parsed-film warmth, cache and upstream open time, media sent, seeks, how it ended). Kept in memory only.
- Core Player: each playback attempt keeps a small diagnostics record (first picture and sound, seeks, stalls, errors and how it ended, failed starts included) that the apps can send to the engine. Failures are named by what the error says; unknown ones stay unknown.
- Engine: `GET /api/v2/cache` shows each core:// session's `media_bytes`, the media payload sent so far (seeks included, protocol framing left out).
- Engine: V2 stores progress in `<state>/v2/library.db`. Progress saves report storage failures so clients can retry, and deleting a profile clears its v2 history while preserving legacy watch files.
- Engine: Home, search and playback now select editions consistently across local and TorBox files, including mixed seasons.
- Engine: Replacing a file refreshes its scrub strip. V2 keeps media details and markers separate from legacy files.
- Engine: Failed TorBox listings preserve the last known library. Background metadata probes wait for idle playback and share the cache.
- Engine: TorBox playback and scrub strips share a disk cache (`MEDIA_CORE_CACHE=0` disables it). Custom cache roots use a dedicated `media-core-v2` subdirectory. Title details show current cache coverage.
- Engine: TorBox films stream through Core Player's own network reader instead of curl, and each film is parsed once, so Play after opening its page, or a reconnect, skips re-reading its header and index over the internet.
- Core Player network reader: HTTPS (in the engine's build), finished connections reused for the next short read, a small read-ahead after a seek that grows as playing goes on (scrubbing no longer pulls 20 MB per stop), and expired links renewed without stopping.
- Engine (early): TorBox cloud files show up in the Library next to local ones, with posters, real media details and Local/TorBox filters, and play over core:// straight from TorBox. A Discover tab and "Check better editions" compare releases with DeepSeek.
- Core Player over HTTP: a seek always moves the download to the new spot, so playback after a Matroska seek no longer crawls at a few Mbps.
- Mac: subtitles are sized and placed correctly, sound stays in step on AirPods and HDMI (output latency is counted), anamorphic video shows at its true width, frame rates read 23.976 rather than 24.0, and leaving a page no longer cancels the next page's warm-up.
- TV and phone: no background Home refresh while a film plays, system media controls stop updating every 3 s, the sound list leads with the track that will play, look-alike subtitle tracks are told apart, signed-out or missing videos say so instead of retrying as Wi-Fi trouble, failed watch-progress reports are kept and sent later, phone downloads are removed off the main thread, and the phone uses HDR mode only for HDR titles.
- Web manager: fix an injection hole in item flags and job names, and stop the downloads and pairing panels from repainting under your clicks every 2 s.
- Engine: library scans never hold up playback or startup. Aspect-ratio checks run in the background for movies only and pause while anything plays (HTTP streams too), download progress is saved every 30 s instead of every second, scrub strips resume where they stopped, a TMDB outage is no longer remembered as "no match", and pasted links can't slip options into the link checker.
- Core Player over core://: faster 4K streaming on Wi-Fi (the flow window no longer gets stuck small), switching the sound twice in a row never drops pictures, more memory goes to the forward buffer on 1.5-2 GB TVs, and Matroska seeks land straight on the keyframe inside a cluster.
- Core Player: picture and sound stay in step after seeks and starts and over long films: no snap-back just after starting, no lasting offset on outputs that never report their timing, no slow drift on TrueHD or DTS, and far fewer calls to the audio hardware while playing.
- Core Player on Android TV: frames go out on the display's vsync grid, the TV switches to the film's frame rate (24p, 25p) when its match-frame-rate setting allows, HDR10 mastering data carried only inside the video stream reaches the decoder, and 4K never falls back to a software decoder that can't keep up.
- Core Player: smoother 4K playback on Android TV — release more output buffers back to the hardware decoder, stop underclocking the decoder with `operating-rate`, smooth out noisy audio-clock jumps and frame release pacing, pass true HDR10 colour metadata from HEVC bitstreams, and hint the film's frame rate to the display on Android 11+.
- Engine: media details now report true HDR10/HLG (even when Matroska omits its `Colour` header), 10-bit depth, Atmos / DTS-HD MA / DTS:X, full audio and subtitle language names, and active picture aspect ratio for letterboxed UHD Blu-ray remuxes.
- Apps & web: TV, phone, Mac and the web manager display the active picture aspect ratio, 10-bit depth, DTS:X lossless badges, and accurate English subtitle availability; phone playback skips idle HUD recompositions while hidden.
- Engine: background scrub-strip and episode marker jobs run single-threaded at idle CPU and disk I/O priority (`nice`/`ionice`) and stop immediately whenever playback starts; movies and episodes with chapter markers are no longer video-scanned.
- Skip Intro and Next Episode now work on TV episodes without chapter markers: the server listens for each season's shared title and end music in the background, or checks keyframes for rolling credits, and remembers what it found.
- Core Player: after a network drop, sound the server decodes for the TV (TrueHD, DTS and the like) picks up where it stopped, without lost or repeated sound or repeated pictures.
- Core Player: a reconnect that finds a different file on the server (tracks swapped or re-encoded) stops with an error instead of playing the wrong tracks.
- Core Player: switching the sound language over `core://` keeps the picture playing; only the new sound is fetched, and it joins in step. Files and older servers still switch with a seek.
- Core Player: surround sound the server decodes is mixed down to stereo when the TV or phone outputs only stereo (headphones, Bluetooth, TV speakers).
- Core Player: Play pressed while a film is still being made ready starts at once with what has loaded, instead of waiting for the rest.
- Scrub pictures are now real keyframes, and releasing a scrub lands on exactly the picture shown (TV, phone and Mac). Strips made before are made again once; older apps still get the old format.
- Phone: leaving the player, rotating, or having a drag on the seek bar cut short no longer saves the preview spot as your watch progress.
- Media Core opens through the lens in the wordmark on Android phone, TV, Mac and the web manager. Skip the opening with a tap or click, or disable motion in system settings.
- Phone Home keeps Continue watching above the collection. Use the header menu for Downloads and Settings or turn on bottom navigation in Appearance. Search stays in the header. Removed Favourites from the phone interface.
- Phone details now layer title artwork and controls over the backdrop. Restart, Download and Info sit beside playback. Long descriptions expand from three lines. Continue watching uses the original title artwork or a smaller title.
- Phone playback puts the timeline and Play together, with audio, subtitles and episodes at the edge. Double taps show the signed time jump.
- Android phone uses Figtree throughout the interface and Newsreader for featured titles, preserving original casing and punctuation.
- Keep Mac app panels and Android TV system bars dark when the device uses light mode.
- The Mac Dock icon has a recessed lens. The running Dock icon, Android launcher icon and TV banner now follow your accent choice.
- Media Core now uses the Horizon icon and Studio wordmark. Choose Neutral, Mulberry, Dusty Rose, Sand or Denim on TV, phone, Mac and the web manager to change controls and the reflection inside the logo.
- Android TV: stop downloading speed-test data at startup and on network changes. Connection diagnostics remain available in Settings.
- Linux installer: check engine readiness, show installed and running versions, and flag pending updates without interrupting playback.
- Mac: keep your place when skipping early, count Next during credits as finished, and keep the current episode available if loading the next one fails.
- Android: check offline videos before offering playback, resolve queues off the UI thread and offer Download again for unavailable phone copies.
- Android: restore long episode lists, the selected episode and playback position when the player is recreated.
- Android: only restore Continue Watching from a Home cache that belongs to the selected viewer and pairing.
- Android: keep offline progress separate for each pairing and viewer, and protect newer positions from late sync replies.
- Playback: ignore duplicate and out-of-order reports from updated TV, phone and Mac players while allowing rewinds and rewatches.
- Profiles: save edits before applying them and reject history updates for deleted profiles, even after recreating the same name.
- Downloads: retry a failed list refresh without submitting the same download again.
- Downloads: show imports as active until the library is ready and retry missed library refreshes.
- Downloads: save jobs before submission, recover interrupted requests by ID and preserve unreadable history and partially imported files.
- Downloads: failed cancellations keep the files, and late status updates can no longer revive a cancelled job.
- Downloads: keep conflicting imports and multi-part movie downloads for manual review instead of silently dropping files, while still importing movies that include trailers or extras.
- Downloads: a pasted link is checked first. The site shows the file name, size, whether it resumes, the time it takes, and the picture, sound, subtitles and length, so you can fix the name before pressing Download.
- Engine: `--tailnet-admin` lets Tailscale devices use the management site and API; video stays on the home network.
- Engine: evict deleted or replaced files from the warm media cache on delete, rescan, and `/api/system`. On Unix, this includes replacements with unchanged size and timestamp. Active streams can finish using their original files.

## [2.0.3] - 2026-12-06
- macOS: fix top-cropped hero backdrops, restore window traffic light buttons, remove rectangular focus boundary on player transport controls, add disk image cache with downsampling, and ship Apple Silicon (`arm64`) builds only.
- Phone: rebuild video player controls and gestures in a clean, toned-down YouTube mobile player layout.
- TV, Phone, and macOS: show a cached 0ms "Who's watching?" profile selection screen first on launch when multiple profiles exist.
- Android: split ABIs per app (TV `armeabi-v7a`, Phone `arm64-v8a`) and run `--both` in a single parallel Gradle build.
- Build & CI: switch Rust release builds to ThinLTO + stripped symbols, add `lld` + Rust/Swift CI caching + path filters, remove unused `player/cli` and dead views, consolidate integration tests, and mark slow soak suites `#[ignore]`.

## [2.0.2] - 2026-12-05
- Audit fixes across `core-engine`, macOS, and Android.

## [2.0.1] - 2026-12-05
- Full-bleed Liquid Glass macOS window (no sidebar/titlebar) and refreshed Phone player HUD.

## [2.0.0] - 2026-12-05
- Standalone Rust `core-engine` server, Core Player on Android TV / Phone / macOS, household profiles, and scrub thumbnails.
