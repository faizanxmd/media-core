# Contributing

Bug reports, fixes, and ideas are welcome. For a larger change, open an issue first so we can agree on the shape before you build it.

## Set up

```sh
git clone https://github.com/faizanxmd/media-core.git && cd media-core
git config core.hooksPath .githooks
```

The pre-commit hook runs `scripts/check-private.sh`, which blocks commits containing home paths, private LAN/Tailscale IPs, emails, or private keys. Put extra strings in `~/.config/media-core/private-denylist`, one per line.

## Before you send a change

Read [AGENTS.md](AGENTS.md) for the codebase rules. Before opening a PR:

- Rust (`player/`): `cd player && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
- Shell scripts & repo rules: `shellcheck -s sh install.sh && scripts/check-private.sh && scripts/check-repo-rules.sh`
- Android (`android/`) & macOS (`macos/`): CI compiles them on every push.
- Add a line to [CHANGELOG.md](CHANGELOG.md) under `Unreleased` for anything a user would notice.

## Pull requests

One focused change per pull request, with a short description of what changed and how you checked it. By contributing you agree that your work is licensed under the [MIT License](LICENSE).

## Releases

A maintainer tags `vX.Y.Z` on `main`. The Release workflow verifies the workspace, builds `core-engine` for Linux and macOS, builds and signs the Android apps and macOS `.dmg`, and publishes them with `SHA256SUMS`, build attestations, and notes from `CHANGELOG.md`. Before tagging, move `Unreleased` lines under `## [X.Y.Z] - YYYY-MM-DD`.
