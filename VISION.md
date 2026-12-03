# Media Core — Vision

One clean Rust server (`core-engine`), one custom player (`Core Player` over `core://`), and TV + Phone apps. No duplicate servers, no re-encoding pipelines, no bloat.

## What we have now (working & live)
- **`core-engine` (Rust, `player/server`):** single 8.6 MB binary — `:8790` HTTP API + embedded GUI Manager + UDP discovery, `:8791` `core://` binary packet streaming, auto `mediainfo`, TMDB sync, device pairing, `aria2c`/`7z` ingest, APK self-update.
- **Core Player (`player/core`, `player/android`):** wired into both **Android TV** (`android/app`) and **Android Phone** (`android/phone`) over `core://` + local offline files — instant prewarm, live keyframe scrubbing, smart ±10 s skips, in-flight **Dolby Vision Profile 7 → 8.1**, and in-flight **server-side Audio → 16-bit PCM** (via `ffmpeg`) for unsupported audio tracks.

## Next up (specific roadmap)
1. **One-line `curl | sh` installer & `release.yml` for `core-engine`:** single command installs the Rust binary, sets up systemd, and opens the browser Manager.
2. **Polish the GUI Manager:** refine first-run setup, downloads, library, devices, and settings once all core pieces are in place.
3. **Intro detection & scrub thumbnails:** add skip-intro detection and thumbnail strip generation directly in `core-engine`.
4. **Browser playback:** figure out clean browser streaming later.
5. **Away-from-home access:** rebuild remote access cleanly as its own module later.
6. **Public `v2.0.0` release:** remove dev-only `OPEN_HOME`, pair all devices permanently, publish clean release.

## Explicitly dropped (not needed anymore)
- Audio track standardization / Stereo AAC fallback transcoding (replaced by in-flight server audio → PCM over `core://`).
- Subtitle normalization rewrites.
- Light copies.
- ExoPlayer & GPL `media3-ffmpeg-decoder` (replaced by Core Player across both TV and Phone).
