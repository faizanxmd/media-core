# Changelog

What changed for people using Media Core, newest first. Follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- **`core-engine` (`player/server`):** standalone Rust server (`:8790` HTTP API + embedded Manager UI + UDP discovery, `:8791` `core://` binary packet streaming) with BBR-style flow control, warm index reuse, background pre-warming, live single-keyframe scrubbing, built-in `mediainfo` probing, TMDB sync, device pairing, `aria2c`/`7z` ingest, APK self-update routes, and `/api/v1/speedtest`.
- **Embedded GUI Manager (`player/server/src/web.html`):** sleek zero-dependency browser UI with first-run setup claim, paste-anywhere downloads, searchable poster library with detail/episode drawer and `POST /api/library/rescan`, device pairing & revocation, direct TV/Phone APK downloads, and live `core://` stream/cache/tool telemetry.
- **One-line installer & Rust release pipeline (`install.sh`, `release.yml`):** single POSIX `curl | sh` installer with SHA-256 verification and systemd user service setup, plus automated `v*` GitHub Releases shipping `core-engine` (Linux/macOS amd64/arm64) and signed TV & Phone APKs with build attestations.
- **Core Player (`player/core`, `player/android`, `android/player`):** custom Rust video player wired directly into both the Android TV and Android Phone apps over `core://` (and local `file://` offline copies) — hardware MKV/MP4 decoding, Dolby Vision, audio passthrough, text and Blu-ray PGS subtitles, title-page & next-episode pre-warming, live frame scrubbing, and zero GPL `media3-ffmpeg-decoder` dependency.
- **Dolby Vision Profile 7 → 8.1:** pure-Rust in-flight converter (on `core-engine` over `core://`, or locally for files) so Profile 7 UHD Blu-ray remuxes play in Dolby Vision on Profile 8 TVs.
- **In-flight server audio decode:** unsupported audio tracks (TrueHD, DTS-HD MA, etc.) decode to 16-bit PCM on `core-engine` via `ffmpeg` and play straight to `AudioTrack`, while supported tracks stay untouched passthrough.
- **New admin site (`core-engine`, `:8790`):** a management-only site in a dark graphite look with a left sidebar. The library opens as a compact index (poster, title, year, format, size, and a flag only for titles that need a match or miss episodes), with a poster wall one click away and sidebar filters for films, shows, needs a match, missing episodes and biggest files. Each title opens as a full page you can step through with the arrow keys: delete with one confirm that shows the size, fix a match by searching TMDB, and see a show's missing and on-disk episodes. Downloads take just a link (paste it anywhere), a thin status strip shows free disk, running downloads and pairing requests you can allow right there, and System shows disk, memory, CPU, who's watching and recent problems. It replaces the old download manager on `:8780`; the Apps tab is gone.
- **Downloads from a link alone (`core-engine`):** paste a link and the engine works out whether it's a film, an episode or a season pack, and its title, year, season and episode, from the release names. Season packs join a show already in the library.
- **Library upkeep (`core-engine`):** titles TMDB can't place with confidence are flagged instead of matched to the wrong film; `GET /api/tmdb/search` and `POST /api/library/match` fix one by hand; each show lists the aired episodes it's missing, and shows still airing are refreshed every few days.
- **Server health (`core-engine`):** `GET /api/playing` (which device is watching what), `GET /api/events` (recent failed downloads, films that wouldn't open, TMDB outages), and `/api/system` now reports disk, memory, CPU, uptime and whether a newer release is out.
- **TV navigation & remote:** smart keyframe-window ±10 s skips, server-side reference-frame pruning for exact seeks, quiet loading states, next-episode pre-warming, smooth native Volume Up/Down hold, and `MediaSession` controls for Google Assistant and HDMI-CEC.

### Changed

- **Zero-copy & throughput foundation (`player/core`, `player/server`):** in-place Dolby Vision Profile 7 → 8.1 compaction (base-layer NALs stay untouched), `Arc<Packet>` zero-copy packet queues with reusable video filter scratch buffers, vectored `writev` framing on HTTP and `core://`, 256 KiB server file/demuxer I/O with Linux `posix_fadvise` sequential/seek read-ahead, bounded HTTP (128) and `core://` (64) connection caps, and fat-LTO release builds.
