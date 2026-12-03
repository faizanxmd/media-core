# Media Core — Vision

One clean Rust server (`core-engine`), one custom player (`Core Player` over `core://`), and TV + Phone apps. No duplicate servers, no re-encoding pipelines, no bloat.

## What we have now (working & live)
- **`core-engine` (Rust, `player/server`):** `:8790` HTTP API + minimal Manager UI + UDP discovery, `:8791` `core://` binary packet streaming, auto `mediainfo`, TMDB sync, device pairing, `aria2c`/`7z` ingest, APK self-update.
- **Core Player (`player/core`, `player/android`):** hardware MKV/MP4 playback on TV over `core://`, instant prewarm, live keyframe scrubbing, smart ±10 s skips, in-flight **Dolby Vision Profile 7 → 8.1**, and in-flight **server-side Audio → 16-bit PCM** (via `ffmpeg`) for unsupported audio tracks.

## Next up (specific roadmap)
1. **Clean GUI Manager in `core-engine`:** upgrade the embedded browser UI into a neat, complete Manager (first-run setup, library, downloads, devices, settings) served directly by `core-engine`.
2. **One-line install for `core-engine` & retire Go `engine/`:** switch `install.sh` + `release.yml` to ship the single `core-engine` Rust binary (one `curl | sh` command → installs the app and opens the browser Manager), then delete `engine/` completely.
3. **Phone app (`android/phone`):** wire Core Player + `core://` into the phone app (same playback engine as TV) and publish phone builds alongside TV.
4. **Intro detection & scrub thumbnails:** add skip-intro detection and thumbnail strip generation directly in `core-engine`.
5. **Browser playback:** figure out clean browser streaming later.
6. **Away-from-home access:** rebuild remote access cleanly as its own module later.
7. **Public `v1.0.0` cutover:** remove dev-only `OPEN_HOME`, pair all devices permanently, publish clean release.

## Explicitly dropped (not needed anymore)
- Audio track standardization / Stereo AAC fallback transcoding (replaced by in-flight server audio → PCM over `core://`).
- Subtitle normalization rewrites.
- Light copies.
