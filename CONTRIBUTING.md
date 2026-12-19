# Contributing

```sh
git clone https://github.com/faizanxmd/media-core.git && cd media-core
git config core.hooksPath .githooks
```

Run the regular checks from the repository root before opening a PR.

```sh
(cd player && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test)
node --test player/server/tests/downloads.test.cjs
sh scripts/test-install.sh
scripts/check-private.sh && scripts/check-repo-rules.sh
```

While iterating, `scripts/check-fast.sh [base]` runs formatting, clippy and the tests for what changed, and `scripts/agent-evals.sh` checks that `core-engine diag` reads canned playback failures correctly. They don't replace the checks above.

Keep each PR focused. Add a line under `Unreleased` in [CHANGELOG.md](CHANGELOG.md) for user-facing changes. Contributions are licensed under the [MIT License](LICENSE).

## Extended tests

The [Extended regression tests](.github/workflows/extended.yml) workflow runs on Sundays at 03:23 UTC. You can also select it in GitHub Actions and choose **Run workflow**. It covers playback, network interruptions, seeking, prewarming, and a real aria2 download into a temporary library.

For a local run, install FFmpeg and aria2 (`ffmpeg` and `aria2c` on your PATH). The download test starts and stops its own loopback process. Wait for the regular tests to finish before starting the extended suite. Running both together can affect playback deadlines.

```sh
(cd player && cargo test --locked --no-fail-fast -- --ignored --test-threads=3 --show-output)
```

The workflow summary includes suite durations and simulated time to first picture. If a timing assertion fails, keep the first log and rerun the failing test in isolation. For example, this runs the cold and prewarmed comparison alone.

```sh
(cd player && cargo test -p core-engine --test integration prewarm::prewarmed_play_beats_a_cold_open -- --exact --ignored --show-output)
```
