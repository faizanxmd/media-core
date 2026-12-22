//! Watch progress: the three states and the moves between them (`engine/watch.go`), and
//! `watch.json` written whole or not at all.

use crate::util;

use server::json;
use server::library::catalog::Catalog;
use server::library::old_watch::{now, WState, Watch};
use util::*;

const MIN: i64 = 60_000;

fn state(w: &Watch, id: &str) -> Option<(i64, bool, i64)> {
    w.get(id).map(|s| (s.pos, s.watched, s.plays))
}

#[test]
fn an_item_is_not_started_part_way_or_finished_never_two() {
    let w = Watch::memory();
    // Opened and closed at once: still not started, and does not pollute watch.json.
    let s0 = w.progress("a", 5_000, 100 * MIN, false, 0.0);
    assert_eq!((s0.pos, s0.watched, s0.plays), (0, false, 0));
    assert_eq!(state(&w, "a"), None);
    // Part-way.
    let s = w.progress("a", 30 * MIN, 100 * MIN, false, 0.0);
    assert_eq!((s.pos, s.watched, s.dur), (30 * MIN, false, 100 * MIN));
    // Back to near the start, but started: still part-way, at that point.
    w.progress("a", 10_000, 0, false, 0.0);
    assert_eq!(state(&w, "a"), Some((10_000, false, 0)));
    // Past 90%: finished, position cleared, one play.
    w.progress("a", 91 * MIN, 0, false, 0.0);
    assert_eq!(state(&w, "a"), Some((0, true, 1)));
    // More reports past the end don't count another play.
    w.progress("a", 99 * MIN, 0, true, 0.0);
    assert_eq!(state(&w, "a"), Some((0, true, 1)));
    // A rewatch is part-way again; finishing it is a second play.
    w.progress("a", 40 * MIN, 0, false, 0.0);
    assert_eq!(state(&w, "a"), Some((40 * MIN, false, 1)));
    w.progress("a", 1, 0, true, 0.0);
    assert_eq!(state(&w, "a"), Some((0, true, 2)));
    // A bad report can't store a negative position.
    let sb = w.progress("b", -5, 0, false, 0.0);
    assert_eq!(sb.pos, 0);
    assert_eq!(state(&w, "b"), None);

    // By hand.
    w.set_watched(&["c", "d"], true);
    assert_eq!(state(&w, "c"), Some((0, true, 1)));
    w.set_watched(&["c"], false);
    assert_eq!(state(&w, "c"), Some((0, false, 1)));
    for id in ["a", "b", "c", "d"] {
        if let Some(s) = w.get(id) {
            assert!(!(s.watched && s.pos > 0), "{id}: {s:?}");
        }
    }
}

#[test]
fn an_older_offline_report_never_undoes_a_newer_one() {
    let w = Watch::memory();
    let t = now();
    w.progress("a", 50 * MIN, 100 * MIN, true, t);
    let s = w.progress("a", 20 * MIN, 100 * MIN, false, t - 3600.0);
    assert_eq!((s.pos, s.watched), (0, true));
    let s = w.progress("a", 20 * MIN, 100 * MIN, false, t + 1.0);
    assert_eq!((s.pos, s.watched, s.at), (20 * MIN, false, t + 1.0));
}

#[test]
fn watch_json_is_go_compatible_and_written_atomically() {
    let lib = Library::new();
    let path = lib.dir.join("state/watch.json");
    // As the Go engine leaves it: one finished, one rewatch saved before the rule, one null.
    touch(
        &lib.dir,
        "state/watch.json",
        br#"{"aaaaaaaaaaaa":{"pos":0,"dur":5400000,"watched":true,"plays":1,"at":1700000000.5},
            "bbbbbbbbbbbb":{"pos":60000,"watched":true,"plays":2,"at":1700000001},
            "cccccccccccc":null}"#,
    );
    let w = Watch::load(&path);
    assert_eq!(
        w.get("aaaaaaaaaaaa"),
        Some(WState {
            pos: 0,
            dur: 5_400_000,
            watched: true,
            plays: 1,
            at: 1700000000.5
        })
    );
    assert_eq!(
        state(&w, "bbbbbbbbbbbb"),
        Some((60_000, false, 2)),
        "repaired"
    );
    assert!(w.get("cccccccccccc").is_none());

    w.flush();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        saved,
        r#"{"aaaaaaaaaaaa":{"pos":0,"dur":5400000,"watched":true,"plays":1,"at":1700000000.5},"bbbbbbbbbbbb":{"pos":60000,"watched":false,"plays":2,"at":1700000001}}"#
    );
    assert!(!lib.dir.join("state/watch.json.tmp").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // A tick waits for the next save; a finish is saved at once.
    w.progress("dddddddddddd", 30 * MIN, 100 * MIN, false, 0.0);
    assert!(!std::fs::read_to_string(&path).unwrap().contains("dddd"));
    w.progress("dddddddddddd", 30 * MIN, 100 * MIN, true, 0.0);
    let back = Watch::load(&path);
    assert_eq!(state(&back, "dddddddddddd"), Some((0, true, 1)));
    let v = json::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(v.members().len(), 3);
}

#[test]
fn a_damaged_watch_json_is_never_overwritten() {
    let lib = Library::new();
    touch(&lib.dir, "state/watch.json", b"{not json");
    let path = lib.dir.join("state/watch.json");
    let w = Watch::load(&path);
    w.set_watched(&["aaaaaaaaaaaa"], true);
    w.flush();
    assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
}

#[test]
fn continue_watching_and_up_next() {
    let lib = Library::new();
    let r = &lib.root;
    touch(r, "Movies/One (2020)/One (2020).mkv", b"x");
    touch(r, "Movies/Two (2021)/Two (2021).mkv", b"x");
    for e in 1..=3 {
        touch(
            r,
            &format!("TV Shows/Show/Season 01/Show - S01E0{e}.mkv"),
            b"x",
        );
    }
    let c = Catalog::scan(r, None);
    let id = |rel: &str| {
        c.get(&server::library::catalog::path_id(rel))
            .unwrap()
            .id
            .clone()
    };
    let one = id("Movies/One (2020)/One (2020).mkv");
    let two = id("Movies/Two (2021)/Two (2021).mkv");
    let e: Vec<String> = (1..=3)
        .map(|n| id(&format!("TV Shows/Show/Season 01/Show - S01E0{n}.mkv")))
        .collect();
    let w = Watch::memory();
    let t = now();
    w.progress(&one, 30 * MIN, 100 * MIN, false, t - 30.0);
    w.progress(&two, 99 * MIN, 100 * MIN, false, t - 20.0); // finished: not continued
    w.progress(&e[0], 40 * MIN, 0, true, t - 10.0); // finished: the next one is up
    let row: Vec<String> = w
        .continue_row(&c)
        .into_iter()
        .map(|i| c.item(i).id.clone())
        .collect();
    assert_eq!(row, [e[1].clone(), one.clone()], "newest first");

    // Part-way through the second: it's the one to carry on with.
    w.progress(&e[1], 25 * MIN, 50 * MIN, false, t);
    let show = c.shows[0];
    let (pick, _) = w.carry_on(&c, &c.episodes_of(show)).unwrap();
    assert_eq!(c.item(pick).id, e[1]);
    // All seen: nothing to carry on with.
    w.set_watched(&[&e[0], &e[1], &e[2]], true);
    assert!(w.carry_on(&c, &c.episodes_of(show)).is_none());
    // Abandoned four months ago: off the row.
    let old = Watch::memory();
    old.progress(&e[0], 10 * MIN, 50 * MIN, false, t - 121.0 * 86400.0);
    assert!(old.continue_row(&c).is_empty());
}

#[test]
fn replay_after_reload_cannot_undo_a_finish_or_a_manual_change() {
    let lib = Library::new();
    let path = lib.dir.join("state/watch.json");
    let w = Watch::load(&path);
    w.report("film", 0, 100000, true, 0., Some(("tv", 3)));
    let w = Watch::load(&path);
    assert!(
        w.report("film", 50000, 100000, false, 0., Some(("tv", 2)))
            .watched
    );
    w.set_watched(&["film"], false);
    let w = Watch::load(&path);
    assert!(
        !w.report("film", 0, 100000, true, 0., Some(("tv", 3)))
            .watched
    );
    assert_eq!(
        w.report("film", 35000, 100000, false, 0., Some(("tv", 4)))
            .pos,
        35000
    );
}
