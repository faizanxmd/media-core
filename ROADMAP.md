# Roadmap

What is being built next, in order, and how far it has got. Short on purpose: details live
in the commits and the code.

Rules for all of it: nothing leaves the server (no outside analytics), nothing blocks
playback, behavioural data is opt-in per profile, unknown failures stay "unknown" (never
blamed on Wi-Fi), and bytes the engine sent are never read as "watched".

## 1. Playback diagnostics

- [x] Per-session media bytes in `/api/v2/cache` (core:// only, scrub pictures counted)
- [x] Core Player attempt record (`coreplayer::engine::diag`): first frame and sound, seeks,
      stalls, errors with a cause, outcome (failed and abandoned starts too); JNI and macOS C API
- [x] Engine connection records and `/api/v1/diag` + `/api/v2/diag`, matched by device, path, time
- [x] Android TV and phone, Mac send reports (web is admin-only: no playback to cover)
- [x] Web manager System list and `core-engine diag`
- [x] HTTP (`/api/v1/stream`) sessions in the engine records (range requests folded per device and film)
- [x] One owner per engine record; device-less records with several candidates marked ambiguous
- [x] Decoder and audio-output failures as their own causes (`video_decoder`, `audio_decoder`, `audio_output`)

## 2. Local telemetry

- [x] Background, bounded writer to `<state>/v2/telemetry.db`; settings, retention, delete
- [x] Playback health by app version, platform and source (default on, opt-out)
- [x] Viewing intervals from progress reports, opt-in per profile: pause, seek, rewind,
      abandonment, resume, completion; per-title heatmaps (`/api/v2/telemetry/viewing`)
- [x] Viewing view in the web manager (titles by time watched, heatmap); JS syntax-checked, not driven in a browser
- [x] Track choices and browsing (opt-in; search text never kept; web manager excluded). Edition choices: not yet (no edition picker in the apps).

## 3. Reproduce and measure

- [x] Failure report → simulator scenario (commands and timing; network conditions are comments only)
- [x] Release metrics: startup, seek, engine open, rebuffer ratio, failures; version regressions
- [x] Fast targeted check script (`scripts/check-fast.sh`) and agent evals (`scripts/agent-evals.sh`)
- [ ] Timing-flaky under full-suite load, pass alone: `io::cached::tests::reopening_a_closing_file_takes_up_its_coordinator` (seen twice), `io::cached::tests::eviction_keeps_the_window_around_the_viewer` (seen once, 5/5 alone)

## 4. Data-informed playback

Shadow mode first wherever real data is missing; nothing switched on from a guess.

- [x] Adaptive read-ahead in shadow mode (`shadow_read_ahead` in reports and health); **unvalidated**, not acting
- [x] Next-episode prefetch in shadow mode (`shadow_prefetch` in health: precision, recall, lead); **unvalidated**, not acting
- [ ] Backward buffer
- [ ] Source ranking, per-device compatibility, smarter eviction (needs real cache traces; the eviction code is too tied to live playback to shadow safely from synthetic data)
- [x] Proactive health alerts (failed-start share, worse versions, dropped telemetry)
- [ ] Continue Watching, recommendations, storage planning
