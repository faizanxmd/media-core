# Backlog

Everything to fix or build next — bugs, maintainability work, and ideas — kept in one place so we can pick up a batch each week.

When a new bug, roughness, or idea comes up in any thread, add it here instead of letting it get buried in chat. Remove or check off items once they ship.

## Bugs

- [ ] **A test fails now and then on a busy machine** (`a_deleted_film_stops_playing_and_takes_what_was_stored_along`): 19 of 100 runs, six at a time.
  - Sometimes the viewer hears "the server closed the connection" before "no such file": perhaps the server hangs up before its last word is read.
  - Sometimes the deleted film's files are still there after 10 s.

## Maintainability & diagnostics

Catch and explain non-playback bugs (crashes, UI glitches, choosing, TorBox, library, subtitles) in the same Journal.

- [ ] **Client crash & freeze capture**: Android `UncaughtExceptionHandler` + `ApplicationExitInfo` (ANRs, OOM kills, native crashes) and Mac crash stack uploaded to `journal.db` on next launch.
- [ ] **Non-playback breadcrumbs**: In-memory ring buffer of the last ~50 actions on each client (screens, clicks, API latency/errors, track/subtitle switches) + structured decision logs on the server for `choosing`, `torbox`, `library`, and `saving`.
- [ ] **One-click "Report bug now" snapshot**: Single button (Web Manager / phone / TV) that saves one self-contained incident bundle into `journal.db` (recent client breadcrumbs, player/UI state, server `problems`/decisions, and host network health).
- [ ] **Cross-layer correlation**: Add `request_id` on failed/slow API calls and tag journal entries with host network health so app, server, and LAN/router issues are separated immediately.
- [ ] **Expanded release health summary**: Extend `journal/health.rs` to track crash count, API 5xx rate, TorBox/TMDB failure rate, and unfinished plays by `app_version` / `engine_build`.

## Ideas & improvements

- [ ] *(Add new ideas here as they come up.)*
