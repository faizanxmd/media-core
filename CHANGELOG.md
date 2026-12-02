# Changelog

What changed for people using Media Core, newest first. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/): the server, the apps and the API version (`"api"` in `/api/v1/hello`) move together in each release.

## [Unreleased]
### Added

- Core Engine (`player/server`): Phase 3B & security hardening — clean `aria2c` + `7z` ingest with atomic placement/rollback and admin routes (`/api/jobs`, `/api/library`, `/api/system`, `/api/tools`), CSRF + `SameSite=Strict` protection, symlink containment, safe season deletion, `fsync`ed atomic state writes, live `core://` revoke disconnect, and scrub frame coalescing for real hardware decoders.
- Core Engine (`player/server`): Phase 3A — auto `mediainfo` probing via `coreplayer` (no `ffprobe`), full device pairing/setup-claim/session-cookie/role management, and live TMDB metadata sync + on-demand image caching.
- Core Engine (`player/server`): standalone Rust player server (`:8790` HTTP `/api/v1` + UDP discovery + `:8791` `core://`) with library scanning, atomic `watch.json` progress, home-network gate, `devices.json` Bearer auth and `/api/v1/prove` HMAC, and automatic background pre-warming on item open.
- Core Engine (`player/server`) & Core Player (`core://`): native binary streaming protocol between engine and player with BBR-style credit flow control, zero-disk-read warm index reuse (`Demuxer::fork`), intent-driven pre-warming (`Prewarm` → `Player::open_prepared`), and live single-keyframe scrubbing (`Player::scrub` / `commit_scrub`).
- Server: every new download is standardized once it lands, with the picture never re-encoded. All sound tracks stay as they came, and a Stereo AAC copy is added for languages that have none, so phones and browsers always have a track that plays. Text subtitles, inside the file or beside it, become clean UTF-8 SRT (old encodings, colour tags and ASS codes fixed); Blu-ray picture subtitles are kept. Browsers start on the AAC copy when they can't take the main track as it is. In Manager you can choose which sound and subtitle tracks to keep before a download (all are kept unless you untick some), and "Standardize audio & subtitles" on a film or episode does the same for titles already in the library.
- TV app: Core Player, Media Core's own video player, now plays everything on the TV, streaming over `core://` from servers that offer it. It reads MKV and MP4 files on the TV's hardware decoders, with Dolby Vision, sound passed through to the TV, and text and Blu-ray subtitles. A title page gets the film ready while it's open, so Play starts at once, and holding Left or Right shows the film's own pictures on screen as you scrub. The ExoPlayer setting, the switch to ExoPlayer on a file Core Player can't play (it now says so instead) and the "Switch to Light" card are gone.

- TV app: skipping ±10 s lands at once. Core Player snaps a skip to a nearby keyframe of the film when there is one (between 6 and 14 s ahead, or 5 and 14 s back), and plays it from memory when it already has it. On a film with very long gaps between keyframes it lands exactly instead, never short of where you were. Over `core://` the server leaves out the pictures an exact seek only decodes and throws away, so exact seeks on 4K files load less. A seek no longer flashes "Slow connection": the screen stays quiet for 1.5 s, then shows only the spinner, and a note appears only after 4 s or when the connection really is in trouble. In an episode's last minute the next one is made ready in the background, so Next starts it at once.
- TV app: holding Volume Up/Down now ramps smoothly via the TV's native volume/CEC handler, and `MediaSession` exposes playback state and transport controls to Google Assistant, HDMI-CEC, and Google Home remotes (play, pause, seek, skip ±10 s, next/previous episode, stop).

- TV app: Dolby Vision profile 7 films (Blu-ray remuxes) now play in Dolby Vision on TVs that only take profile 8, converted to 8.1 as they play, the same way `dovi_tool -m 2` converts them. Over `core://` the server does the converting.
- TV app: sound the TV can neither decode nor pass to the receiver (TrueHD or DTS-HD MA on a TV without them, say) now plays: the server decodes it to PCM as it streams over `core://` (it needs `ffmpeg`), and seeking, switching tracks and reconnecting keep working. Tracks the TV plays as they are stay untouched.

- Manager: a checked link now shows its size, download time, how long standardizing takes after it and the disk space it needs before you download. Jobs carry a status (Queued, Downloading, Unpacking, Standardizing, Done, Failed…) with time left while converting or standardizing, and how long finished ones took. Standardizing shows what it will do, how long and whether it fits as you tick tracks; the server learns its own standardizing speed for these estimates. Library has a `Needs AAC` filter.

### Changed

- Website: redesigned around one top bar. Home, Films and Shows on the left; Search, Downloads and Settings on the right. The sidebar, bottom tabs and side panel are gone: downloads progress shows as a ring on the Downloads button, and each file now has its own page (`Manage file` on any title) with a separate page for standardizing its tracks. Settings holds Library, Devices, Server and Appearance as tabs. Paste a link anywhere to check it. Everything it did before still works, and the player is unchanged.

- Relicensed Media Core from GPL-3.0 to MIT (compiled Android APKs still bundle Jellyfin's GPL-3.0 `media3-ffmpeg-decoder`).

### Fixed

- TV app and Phone app: stop long-GOP 4K/Dolby Vision seeks from freezing video while audio keeps playing — raise the `MediaCodecVideoRenderer` keyframe-drop threshold from 500 ms to 2.5 s so a brief post-seek decoder hiccup doesn't skip an entire 10 s GOP, increase `DefaultLoadControl` cushions (`bufferForPlaybackMs` 500 ms → 1.5 s, `minBufferMs` 8 s → 15 s, `bufferForPlaybackAfterRebufferMs` 2 s → 3 s), add a video-frame freeze detector in the TV watchdog (recovering when audio advances without video frames for >3.5 s), and switch phone scrubs/skips from `SeekParameters.EXACT` to `CLOSEST_SYNC`.

- Engine: recognize 3-digit streaming season codes (e.g. `S101E01`), `S01EP01`, `Season X Episode Y`, `Ep-01`, and 3-digit `1x105` episode names when unpacking and scanning TV shows; fall back to `Plan.Episode` for single-episode downloads, warn in the job log when episode numbers can't be parsed, and never silently drop unnumbered videos inside TV show folders during library scans.

- TV app and Phone app: coalesce rapid 10-second skips into a single seek (350 ms debounce) so multi-tap skips don't flood hardware video decoders on high-bitrate 4K/Dolby Vision files; trim back-buffer to 12 s and size the video buffer to 25% of `largeHeap` (64–192 MB).
- Engine: fix zombie `ffmpeg` processes on stale HLS runs, PID-reuse signal races in `SIGSTOP`/`SIGCONT` handling, `Store` slice data races, duplicate `ffprobe` keyframe scans, unbounded init-header retries, and orphaned stream processes on shutdown; free idle HLS piece caches after 2 min, cut MP4 box double-allocations in `stream.go`, cache `os.ReadDir` in catalog scans, prune stale thumbnails when idle, and support symlinked media roots.
- Site / Safari: fix Safari `audioTracks` startup race and missing-track silence, double-click fullscreen while controls are visible, `pause`/`ended` watch-progress race, uncancelled recovery/HLS retry timers, `playNext` post-close race, PGS buffer leaks and z-order drawing, Manager polling leak, and missing Settings icon; lazy-load `hls.js` so Safari skips 542 KB of render-blocking JS, and pause the subtitle loop when idle.
- TV app and shared core: prevent `DefaultLoadControl` buffering deadlock on high-bitrate 4K files by prioritizing time over size thresholds; fix skip-coalescing edge cases, media Play/Pause key handling while buffering, D-pad `FocusRequester` crashes, `ThumbStore` thread/FD/0-thumb bugs, per-origin proof locking, cold-start duplicate home fetch, and Settings speedtest error handling; move shadow baking to Skia `BlurMaskFilter`, remove boxing from `boxBlur`, recycle temporary bitmaps with `onTrimMemory`, and window `HomeScreen` card rows.
- TV player: redesign into the Split Horizon layout (clear top of screen, TMDB title logo with instant text fallback on the left, `Ends at` alone on the right, hairline timeline with vertical playhead blade, split matte dark-metal action row with inline-expanding transport icons, a lower Audio & Subtitles drawer keeping live subtitles visible above, matte Skip Intro and Next Episode keys with bottom countdown bar, and a grounded 7-frame edge-to-edge scrub strip), add 2.5 s smart rewind on resume, fix scrub thumbnails sticking on one frame and Volume Up/Down hold repeats, add a silent-freeze watchdog with staged buffering/reconnecting messages and quiet auto-retry on network drops, prevent playhead rubber-banding on seek, skip idle UI ticks while controls are hidden, and prefer English + hardware-decoded audio over software TrueHD on TV speakers.

## [1.0.0]

The first public release.

### Added

- Engine: one-line install for Linux with systemd, and the commands `install`, `setup`, `upgrade` (checked against `SHA256SUMS`, with automatic rollback), `uninstall`, `doctor` (with `--json` for scripts and agents), `backup`, `backup list` and `restore`.
- Engine: downloads from links, filed into Movies, TV Shows and Music with TMDB posters and details; Dolby Vision profile 7 converted for Android TVs.
- Engine: versioned state. An upgrade that changes stored data backs it up first; an older version refuses newer data instead of damaging it.
- Engine: a nightly backup of progress, settings and devices, with an optional second copy on a USB stick or share.
- TV app and Phone app: find the server on the home network by themselves, play files as they are, share watch progress, skip intros; the phone keeps downloads for offline.
- Site: the TV app's look, a web player, first-run setup with a one-time code, and Manager for downloads and files.

### Security

- Every TV, phone and browser pairs with a code that an admin approves. Two roles: player and admin. Keys are stored only as hashes.
- The server answers only its home network and refuses unknown host names (DNS rebinding).
- The apps send their key only to a server that proves it knows it.
- Releases carry build attestations, and the apps are signed with one key in a protected environment.
