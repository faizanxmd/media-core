# For AI coding agents

If a `CLAUDE.local.md` sits next to this file, read it too for machine-specific rules.

## Match checks to the change

- **Docs or configuration:** Check links or validate the configuration. Skip Rust checks.
- **Isolated fix:** One focused test is enough if it covers the changed behavior. Verify it actually ran.
- **Shared code or multiple affected paths:** Run the relevant module or package tests. Include an integration test when the change crosses components.
- **Rust edits:** Also run `cargo fmt -p PACKAGE --check` and `cargo clippy -p PACKAGE --all-targets -- -D warnings` from `player/` for each affected package.
- **Before a release or when the impact is unclear:** Run the full suite from `player/` with `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.

Before committing, run `scripts/check-private.sh && scripts/check-repo-rules.sh` from the repo root.

## Rules

- **Don't build or sign the Android apps locally** (Gradle, `android/build.sh`) unless asked: GitHub Actions (`scripts/ci-build.sh`) compiles and signs them.
- **Don't restart or deploy against a live server** unless asked.
- **Nothing private in git.** Run `git config core.hooksPath .githooks` once. Use `10.0.0.x`, `/srv/...`, and made-up names in code, tests, and docs.
- **Commits:** one focused change each, with a `CHANGELOG.md` line under Unreleased when a user would notice it.
