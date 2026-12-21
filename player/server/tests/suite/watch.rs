//! Watch progress state machine and persistence integration test.

use crate::util::*;
use core_engine::watch::{now, Watch};

const MIN: i64 = 60_000;

#[test]
fn watch_state_transitions_atomic_save_and_sequence_replay() {
    let lib = Library::new();
    let path = lib.dir.join("state/watch.json");
    let w = Watch::load(&path);
    let t = now();

    // Opening briefly doesn't pollute watch state.
    assert_eq!(w.progress("a", 5_000, 100 * MIN, false, t).pos, 0);
    assert!(w.get("a").is_none());

    // Part-way -> finished past 90% -> older offline report cannot undo it.
    w.progress("a", 30 * MIN, 100 * MIN, false, t);
    assert_eq!(w.get("a").unwrap().pos, 30 * MIN);
    w.progress("a", 92 * MIN, 100 * MIN, false, t + 10.0);
    let fin = w.get("a").unwrap();
    assert!(fin.watched && fin.pos == 0 && fin.plays == 1);
    let stale = w.progress("a", 20 * MIN, 100 * MIN, false, t - 3600.0);
    assert!(stale.watched);

    // Sequence replay survives reload.
    w.report("b", 0, 100_000, true, 0., Some(("tv", 3)));
    let w2 = Watch::load(&path);
    assert!(
        w2.report("b", 50_000, 100_000, false, 0., Some(("tv", 2)))
            .watched
    );

    // Damaged watch.json is never overwritten.
    touch(&lib.dir, "state/watch.json", b"{not json");
    let w3 = Watch::load(&path);
    w3.set_watched(&["c"], true);
    w3.flush();
    assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
}
