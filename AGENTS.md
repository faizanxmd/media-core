# For AI coding agents

If a `CLAUDE.local.md` sits next to this file, read it too for machine-specific rules.

## Research requests

When the owner asks for Media Core research, read [How we research Media Core](research/README.md) first. “Do some research” is enough. If no topic is given, choose one from current evidence and return a decision brief. Research is on demand and read-only unless the owner asks for more. Keep ordinary bug fixes focused.

## Match checks to the change

- **Docs or configuration:** Check links or validate the configuration. Skip Rust checks.
- **Isolated fix:** One focused test is enough if it covers the changed behavior. Verify it actually ran.
- **Shared code or multiple affected paths:** Run the relevant module or package tests. Include an integration test when the change crosses components.
- **Rust edits:** Also run `cargo fmt -p PACKAGE --check` and `cargo clippy -p PACKAGE --all-targets -- -D warnings` for each affected package.
- **Before a release or when the impact is unclear:** Run the full suite with `cargo fmt --check && cargo clippy --all-targets -- -D warnings && scripts/test.py` (every test, side by side, its files in memory; `-p PACKAGE` for one package).

Before committing, run `scripts/check-private.sh && scripts/check-repo-rules.sh` from the repo root.

## Where things are

- `server/`: runs at home. One folder a job: `doors` (API, web page, sign-in), `library`, `torbox` (the account), `choosing` (which release to take), `playing`, `saving`, `pictures`, `journal` (what happened, for finding out why).
- `server/web/`: the Web Manager (Svelte), at `/`. The one before it, in `doors/web`, stays at `/old` for what the new one can't do yet. After a change run `npm run check && npm test && npm run build` there and commit `dist` too: the server is built from it, without Node.
- `streaming/`: brings films over the network: Planner (decides), Fetcher, Film Store, Journal, Manners.
- `player/`: runs inside the apps: `playback`, and what connects it to `android` and `mac`.
- `shared/`: what server and player both need: reading film files, and the Protocol they talk in.
- `apps/`: the screens: `android/tv`, `android/phone`, `mac`.
- `rehearsal/`: pretend evenings through the real server and player, timed.

The server and the player never use each other; they meet in `shared` and `streaming`. Two folders never do the same job. `scripts/check-repo-rules.sh` checks the first.

## Rules

- **Don't build or sign the Android apps locally** (Gradle, `apps/android/build.sh`) unless asked: GitHub Actions (`scripts/ci-build.sh`) compiles and signs them.
- **Don't restart or deploy against a live server** unless asked.
- **Nothing private in git.** Run `git config core.hooksPath .githooks` once. Use `10.0.0.x`, `/srv/...`, and made-up names in code, tests, and docs.
- **Commits:** one focused change each, with a `CHANGELOG.md` line under Unreleased when a user would notice it.
- **Planned work & ideas:** keep bugs, maintainability items, and ideas in `BACKLOG.md` (grouped for weekly batches) so nothing is lost across threads.
