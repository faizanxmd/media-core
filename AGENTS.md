# For AI coding agents

If a `CLAUDE.local.md` sits next to this file, read it too for machine-specific rules.

## Check before you finish

```sh
cd player && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
scripts/check-private.sh && scripts/check-repo-rules.sh
```

## Rules

- **Don't build or sign the Android apps locally** (Gradle, `android/build.sh`) unless asked: GitHub Actions (`scripts/ci-build.sh`) compiles and signs them.
- **Don't restart or deploy against a live server** unless asked.
- **Nothing private in git.** Run `git config core.hooksPath .githooks` once. Use `10.0.0.x`, `/srv/...`, and made-up names in code, tests, and docs.
- **Commits:** one focused change each, with a `CHANGELOG.md` line under Unreleased when a user would notice it.
