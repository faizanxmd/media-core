//! The edges: files whose sound and picture end apart, hardware that fails in every way TVs
//! have been seen to, and networks that go away mid-film. Each test says what must hold.

mod common;

use common::*;
use coreplayer::engine::{Options, Phase, SeekMode};
use coreplayer::Us;

// ---- Endings ----

#[test]
fn sound_that_ends_first_lets_the_picture_play_on() {
    let mut r = start(
        SHORT_SOUND,
        Options {
            start_at: Us::from_ms(6_500),
            ..Default::default()
        },
    );
    r.wait(18.0, "the end", |r| r.phase() == Some(Phase::Ended));
    let n = r.shown_between(Us::from_secs(9), Us::from_secs(19));
    assert!(n >= 236, "{n} of 240 pictures shown after the sound ended");
    assert!(r.last_shown() >= Some(Us::from_ms(19_950)));
    // At the film's own pace, not caught up in a rush after a freeze.
    let w = r.world.lock().unwrap();
    let at = |t: Us| w.shown.iter().find(|s| s.0 >= t).unwrap().1;
    let took = (at(Us::from_secs(19)) - at(Us::from_secs(9))) as f64 / 1e9;
    assert!(
        (took - 10.0).abs() < 0.15,
        "10 s of picture took {took:.3} s"
    );
    drop(w);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn a_seek_past_the_end_of_the_sound_plays_the_picture() {
    // Read-ahead shorter than the stretch without sound: the loader must find the picture.
    let mut r = start(
        SHORT_SOUND,
        Options {
            buffer_ahead: Us::from_secs(4),
            ..Default::default()
        },
    );
    r.wait(5.0, "2 s in", |r| {
        r.p().snapshot().position > Us::from_secs(2)
    });
    r.p().seek(Us::from_secs(15), SeekMode::Exact);
    r.wait(5.0, "playing at 15 s", |r| {
        r.shown_from(Us::from_ms(15_500)) > 0
    });
    r.wait(7.0, "the end", |r| r.phase() == Some(Phase::Ended));
    let n = r.shown_between(Us::from_secs(15), Us::from_ms(19_500));
    assert!(n >= 105, "{n} of 108 pictures");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn a_film_without_sound_plays_to_its_last_picture() {
    let mut r = start(
        PICTURE,
        Options {
            start_at: Us::from_secs(17),
            ..Default::default()
        },
    );
    r.wait(6.0, "the end", |r| r.phase() == Some(Phase::Ended));
    assert!(
        r.last_shown() >= Some(Us::from_ms(19_950)),
        "ended at {:?}",
        r.last_shown()
    );
    let n = r.shown_between(Us::from_ms(17_500), Us::from_secs(20));
    assert!(n >= 59, "{n} of 60 pictures");
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    r.close();
}

#[test]
fn the_last_picture_is_shown_before_the_end() {
    let mut r = start(
        MKV,
        Options {
            start_at: Us::from_secs(18),
            ..Default::default()
        },
    );
    r.wait(6.0, "the end", |r| r.phase() == Some(Phase::Ended));
    assert!(
        r.last_shown() >= Some(Us::from_ms(19_950)),
        "ended at {:?}",
        r.last_shown()
    );
    r.close();
}
