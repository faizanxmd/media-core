# Contributing

```sh
git clone https://github.com/faizanxmd/media-core.git && cd media-core
git config core.hooksPath .githooks
```

Before opening a PR:

```sh
cd player && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
scripts/check-private.sh && scripts/check-repo-rules.sh
```

One focused change per PR; add a line under `Unreleased` in [CHANGELOG.md](CHANGELOG.md) when user-facing. Contributions are licensed under the [MIT License](LICENSE).
