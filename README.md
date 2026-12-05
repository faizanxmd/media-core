<div align="center">

<img src="android/brand/mark.svg" width="88" alt="Media Core">

# Media Core

A personal media server and custom video player, built in Rust and Kotlin for your home network.

</div>

## What it does

- **Direct playback, zero video transcoding:** 4K HEVC, HDR10, and Dolby Vision play straight from your MKV/MP4 files.
- **Dolby Vision Profile 7 → 8.1 in flight:** UHD Blu-ray Profile 7 remuxes convert cleanly to Profile 8.1 on the fly for Profile 8 TVs.
- **In-flight server audio decode:** tracks a device can't passthrough or decode natively (TrueHD, DTS-HD MA, etc.) stream as 16-bit PCM via `ffmpeg`, while supported tracks stay untouched passthrough.
- **Fast `core://` streaming:** binary packet protocol with BBR-style flow control, instant title-page pre-warming, live single-keyframe scrubbing, and smart keyframe-window skips.
- **Simple home server:** single Rust binary (`core-engine`) with library scanning, TMDB metadata, `aria2c`/`7z` downloads, device pairing, and watch progress — no Docker, no database.

## Layout

- [`player/`](player): Rust workspace —
  - [`player/core`](player/core): platform-free player engine (MKV/MP4 demuxers, codecs, DV P7→8.1 converter, clock, subtitles, `core://` client).
  - [`player/server`](player/server): `core-engine`, the standalone streaming and library server (`:8790` HTTP + Manager UI, `:8791` `core://`).
  - [`player/android`](player/android): Android NDK MediaCodec, AudioTrack, and JNI binding (`libcoreplayer.so`).
  - [`player/cli`](player/cli): `mcplay`, host CLI for probing and simulated playback testing.
  - [`player/macos`](player/macos): macOS VideoToolbox, CoreAudio and C API for the Mac app.
- [`macos/`](macos): native SwiftUI app for macOS (`macos/build.sh` makes `Media Core.app`).
- [`android/`](android): Kotlin + Jetpack Compose apps —
  - [`android/app`](android/app): Android TV app (wired to Core Player).
  - [`android/phone`](android/phone): Android phone app (wired to Core Player + offline downloads).
  - [`android/player`](android/player): Kotlin bridge for `libcoreplayer.so`.
  - [`android/core`](android/core): shared API, models, offline copies, and thumbnails.

## Install

On Linux (with systemd) or macOS:

```sh
curl -fsSL https://github.com/faizanxmd/media-core/releases/latest/download/install.sh | sh
```

It downloads the single `core-engine` binary, verifies its SHA-256 checksum, starts the service, and prints the browser URL (plus one-time setup code) for the embedded GUI Manager.

## Quick start (from source)

```sh
cd player
cargo build --release -p core-engine
./target/release/core-engine --root /srv/data/media --http 0.0.0.0:8790 --listen 0.0.0.0:8791
```

## Docs

[Vision](VISION.md) · [Core Player](docs/core-player.md) · [Architecture](docs/architecture.md) · [API](docs/api.md) · [Changelog](CHANGELOG.md) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [For AI agents](AGENTS.md)

## License

Licensed under the [MIT License](LICENSE).
