# For AI coding agents

Rules for changing this code. If a `CLAUDE.local.md` sits next to this file, read it too for machine-specific rules.

## Layout

- `player/core`: platform-free Rust player engine (demuxers, codecs, DV P7→8.1, timing, subtitles, `core://` client).
- `player/server`: `core-engine`, the standalone Rust streaming & library server (`:8790` HTTP + `:8791` `core://`).
- `player/android`: Android NDK MediaCodec, AudioTrack, and JNI binding (`libcoreplayer.so`).
- `player/cli`: `mcplay`, host test CLI.
- `player/macos`: macOS VideoToolbox, CoreAudio and C API (`libcoreplayer_macos.a`, header in `include/`).
- `macos`: the SwiftUI Mac app (`macos/build.sh` makes `Media Core.app`; Swift only builds on a Mac or in CI).
- `android/core`: shared Kotlin code (API, models, offline copies, thumbnails).
- `android/player`: Kotlin bridge to `libcoreplayer.so`.
- `android/app` (TV) and `android/phone`: Compose UI and screens.
- [VISION.md](VISION.md) holds the product roadmap; [docs/core-player.md](docs/core-player.md) and [docs/api.md](docs/api.md) document the player and API.

## Check before you finish

```sh
cd player && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

Run `scripts/check-private.sh` from the repo root.

## Rules

- **Tests never touch real state.** Use temp directories (`std::env::temp_dir()` / unique test dirs) and never touch live services or user media.
- **Watch progress has one source of truth**, `player/server/src/watch.rs`. An item is not started, part-way, or finished — never two at once.
- **Auth & home gate:** every `/api/v1` route (except open routes like `/hello`, `/pair/*`, `/setup/*`, APK downloads) requires a paired device key and home-LAN IP.
- **Nothing private in git.** Run `git config core.hooksPath .githooks` once; the hook runs `scripts/check-private.sh`. No real addresses, host names, home paths, emails, or keys in code, tests, or docs: use `10.0.0.x`, `/srv/...`, and made-up names.
- **Don't build or sign the Android apps locally** (Gradle, `android/build.sh`) unless asked: GitHub Actions (`scripts/ci-build.sh`) compiles and signs them.
- **Don't restart or deploy against a live server** unless asked.
- **Commits:** one focused change each, with a `CHANGELOG.md` line under Unreleased when a user would notice it.
