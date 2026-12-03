# Changelog

What changed for people using Media Core, newest first. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/): the server, the apps and the API version (`"api"` in `/api/v1/hello`) move together in each release.

## [Unreleased]

### Added

- **Core Engine (`player/server`):** standalone Rust streaming server (`:8790` HTTP API + embedded Manager UI + UDP discovery, `:8791` `core://` binary packet protocol) with BBR-style flow control, warm index reuse, background pre-warming, live single-keyframe scrubbing, built-in `mediainfo` probing, TMDB sync, device pairing, `aria2c`/`7z` ingest, APK self-update routes, and `/api/v1/speedtest`.
- **Core Player (`player/core`, `android/player`):** custom Rust video player wired directly into the TV app over `core://` — plays MKV and MP4 on hardware decoders with Dolby Vision, audio passthrough, text and Blu-ray PGS subtitles, instant title-page pre-warming, and live frame scrubbing.
- **Dolby Vision Profile 7 → 8.1:** Profile 7 Blu-ray remuxes now play in Dolby Vision on Profile 8 TVs via in-flight conversion (on `core-engine` over `core://`, or locally for files).
- **In-flight server audio decoding:** audio tracks a device can neither decode nor pass through (TrueHD, DTS-HD MA, etc.) are decoded to 16-bit PCM on `core-engine` via `ffmpeg` and played directly to `AudioTrack`, while supported tracks stay untouched passthrough.
- **TV navigation & remote polish:** smart keyframe-window ±10 s skips (served from memory when buffered), server-side reference-frame pruning for exact seeks, quiet loading states (no bogus "Slow connection" flashes), next-episode pre-warming in the last 60 s, smooth native Volume Up/Down hold, and `MediaSession` controls for Google Assistant / HDMI-CEC.
- **Server track standardization:** new downloads keep all original audio tracks and add a Stereo AAC fallback where needed; text subtitles are normalized to clean UTF-8 SRT and PGS subtitles are preserved. Manager shows size, time, and disk estimates before downloading or standardizing, plus a `Needs AAC` library filter.

### Changed

- **Website redesign:** unified top-bar navigation (Home, Films, Shows, Search, Downloads, Settings), per-file management pages, paste-anywhere link checking, and tabbed Settings.
- **License:** relicensed Media Core from GPL-3.0 to MIT (compiled Android APKs still bundle Jellyfin's GPL-3.0 `media3-ffmpeg-decoder`).

### Fixed

- **TV & Phone playback:** improved 4K/Dolby Vision seek stability and buffering cushions, coalesced rapid ±10 s skips, fixed video-frame freeze recovery, and redesigned the TV player into the Split Horizon layout with a 7-frame scrub strip and 2.5 s resume rewind.
- **Engine & Web:** expanded TV episode filename recognition (`S101E01`, `S01EP01`, `Season X Episode Y`, `Ep-01`, `1x105`), fixed stale `ffmpeg`/HLS cleanup and catalog/storage races, and resolved Safari `audioTracks`, fullscreen, PGS, and `hls.js` lazy-loading issues.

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
