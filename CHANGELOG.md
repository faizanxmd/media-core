# Changelog

## [Unreleased]
- macOS: fix top-cropped hero backdrops, restore window traffic light buttons, remove rectangular focus boundary on player transport controls, and ship Apple Silicon (`arm64`) builds only.
- Phone: rebuild video player controls and gestures in a clean, toned-down YouTube mobile player layout.
- TV, Phone, and macOS: show a "Who's watching?" profile selection screen first on launch when multiple profiles exist.
- Android: split ABIs per app (TV `armeabi-v7a`, Phone `arm64-v8a`) and run `--both` in a single parallel Gradle build.
- Build & CI: switch Rust release builds to ThinLTO, add Rust/Swift CI caching, remove unused `player/cli` and dead views, consolidate integration tests, and mark slow soak suites `#[ignore]`.

## [2.0.2] - 2026-12-05
- Audit fixes across `core-engine`, macOS, and Android.

## [2.0.1] - 2026-12-05
- Full-bleed Liquid Glass macOS window (no sidebar/titlebar) and refreshed Phone player HUD.

## [2.0.0] - 2026-12-05
- Standalone Rust `core-engine` server, Core Player on Android TV / Phone / macOS, household profiles, and scrub thumbnails.
