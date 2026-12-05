# Changelog

What changed for people using Media Core, newest first. Follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [2.0.2] - 2026-12-05

### Fixed

- **Server (`core-engine`):** flush all profiles on shutdown, prevent deleted-profile watch file resurrection and damaged `profiles.json` overwrite, fix `ffmpeg` thumbnail generation on short/tail clips (`eof_action=pass`, `yuvj420p`, proper JPEG marker splitting, atomic writes, delete/mtime invalidation), prevent `i64` duration overflow and `<20 s` `watch.json` pollution, and wire profile watch state into admin library/playing endpoints.
- **macOS (`macos/`, `player/macos`):** fix VideoToolbox B-frame reorder idle flush (`300 ms`), multi-SPS/PPS & in-band PPS updates, open-GOP monotonic PTS, `in_flight` accounting, CoreAudio start error propagation, `APIClient.profileID` lock safety, profile-switch cache invalidation, pairing auto-renewal, TV-show hero action, hidden HUD hit-testing, timeline drag vs window move, `playNext` thumbnails, `floatingTopBar` safe-area alignment, search `&`/`+` encoding, subtitle cue stacking & PGS bounds, and Swift 6.0 compatibility.
- **Android (`android/core`, `android/phone`, `android/app`):** fix offline scrubbing crash when `Api.base` is empty, `ThumbStore` `RandomAccessFile` leak, Phone PiP/background 4 Hz loop & subtitle offset, swipe-down `NestedScrollConnection` on scrollable sheets, `ScrubView` centering & clearance, click-through scrims on player track sheets & `DetailsPage`, `ACTION_SEND` share refresh, atomic APK self-update, profile header on unpaired servers, `home.json` cache invalidation, and TV `SettingsScreen` profile switcher.

## [2.0.1] - 2026-12-05

### Changed

- **Mac app (`macos/`):** removed the sidebar and opaque top titlebar so hero artwork bleeds edge-to-edge under the traffic lights with a floating transparent Liquid Glass search pill and compact top controls.
- **Phone player (`android/phone`):** refreshed the landscape HUD with translucent circular transport controls, rounded capsule scrub bar with white thumb dot, `Ends` pill, and crisp white `Next` pill.

## [2.0.0] - 2026-12-05

### Added

- **Household Profiles (`core-engine`, TV, Phone, Mac):** per-person watch progress (`Continue Watching`, `Up Next`, `Watched`) via `GET /api/v1/profiles`, `POST /api/profiles`, `POST /api/profiles/{id}/rename`, `POST /api/profiles/{id}/delete`, and `X-Media-Core-Profile` header, with profile switchers in TV Settings, Phone Manage, and the Mac sidebar.
- **Scrub Thumbnail Strips (`core-engine`, TV, Phone, Mac):** background keyframe-sampled `MCT1` thumbnail generator (`GET /api/v1/thumbs/{id}`) powering TV's calm Netflix-style multi-frame scrub strip, Phone's single-rectangle drag preview, and Mac's pointer-hover preview above the progress bar.
- **Media Core for Mac (`macos/`, `player/macos`):** native SwiftUI app for macOS 15+ with Tahoe Liquid Glass on macOS 26, VideoToolbox hardware decode (with B-frame PTS reordering and instant first-frame display), CoreAudio 16-bit PCM output, Apple TV player layout with pointer-hover thumbnail previews, clean subtitle labels, monochrome Graphite UI, and a universal `Media-Core-macOS.dmg`.
- **`core-engine` (`player/server`):** standalone Rust server (`:8790` HTTP API + embedded Graphite Admin site + UDP discovery, `:8791` `core://` binary packet streaming) with BBR-style flow control, warm index reuse, background pre-warming, built-in `mediainfo` probing, intro & credits chapter detection, TMDB sync & manual match fixing, device pairing, `aria2c`/`7z` link-only ingest, and APK self-update routes.
- **Core Player (`player/core`, `player/android`, `android/player`):** custom Rust video player across Android TV, Android Phone, and macOS over `core://` (and offline `file://`) — hardware MKV/MP4 decoding, in-flight Dolby Vision Profile 7 → 8.1, in-flight server audio → 16-bit PCM for TrueHD/DTS-HD MA, HDR window mode on phones, Picture-in-Picture, text & Blu-ray PGS subtitles, and zero GPL `media3-ffmpeg-decoder` dependency.
- **Phone app redesign (`android/phone`):** monochrome Graphite 3-tab companion (`Home`, `Downloads`, `Manage`) with a consistent floating collapsible/sliding bottom pill, swipe-down-to-dismiss bottom sheets, single-rectangle scrub preview, Fit/Fill screen zoom, per-episode offline downloads, Android Share Target (`ACTION_SEND`), and admin pairing/device/library management.
- **One-line installer & unified release pipeline (`install.sh`, `release.yml`):** single POSIX `curl | sh` installer with SHA-256 verification and systemd user service setup, plus automated `v*` GitHub Releases shipping `core-engine` (Linux/macOS amd64/arm64), signed TV & Phone APKs, and `Media-Core-macOS.dmg` with build attestations.

### Changed

- **Blue-core machined Graphite branding:** unified machined metallic Graphite disc with glowing blue core across the Web Admin site, Mac `.app`/`.dmg`, Android Phone, and Android TV (including TV banner).
- **Clean subtitle labels:** stripped release/site domains and noisy format tags from subtitle track menus across TV, Phone, and Mac.
- **Zero-copy & throughput foundation (`player/core`, `player/server`):** in-place Dolby Vision Profile 7 → 8.1 compaction, `Arc<Packet>` zero-copy packet queues, vectored `writev` framing, 256 KiB server file/demuxer I/O with Linux `posix_fadvise`, bounded connection caps, and fat-LTO release builds.
