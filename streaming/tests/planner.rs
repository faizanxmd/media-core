//! What the Planner promises, tried on a made-up house where everything asked for arrives.

use shared::bytes::Who;
use std::ops::Range;
use streaming::film_map::{FilmMap, KeyPicture};
use streaming::pieces::{Held, Piece, PIECE};
use streaming::planner::{in_hand_at, plan, Coming, Film, Home, Order, Plan, Reader, Why};

const SECONDS: f64 = 7200.0;

/// Always the same numbers for the same seed.
struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        (self.0 >> 40) as f64 / (1u64 << 24) as f64
    }
}

/// Two hours, uneven, a key picture every two seconds or so.
fn a_film(seed: u64, mbps: f64) -> FilmMap {
    let mut dice = Dice(seed);
    let (mut pictures, mut at, mut byte) = (Vec::new(), 0.0, 5000);
    while at < SECONDS {
        pictures.push(KeyPicture {
            at,
            head: byte,
            byte: byte + 40,
        });
        let long = 1.0 + 2.0 * dice.roll();
        at += long;
        byte += (long * mbps * (0.6 + 0.8 * dice.roll()) * 1e6 / 8.0) as u64;
    }
    FilmMap::new(pictures, byte, SECONDS, true)
}

struct Room {
    maps: Vec<FilmMap>,
    held: Vec<Held>,
    readers: Vec<Vec<Reader>>,
    landing: Vec<Vec<Range<Piece>>>,
    whole: bool,
    coming: Vec<Coming>,
    room: i64,
    /// Open connections to each film's server.
    open: usize,
    /// How much of what a server may be asked in a minute it has been asked.
    asked: f64,
    /// How fast one connection brings film (Mbps).
    per_hand: f64,
}

impl Room {
    fn new(maps: Vec<FilmMap>, room: i64) -> Room {
        Room {
            held: maps.iter().map(|m| Held::none(m.pieces())).collect(),
            readers: maps.iter().map(|_| Vec::new()).collect(),
            landing: maps.iter().map(|_| Vec::new()).collect(),
            maps,
            whole: true,
            coming: Vec::new(),
            room,
            open: 4,
            asked: 0.0,
            per_hand: 40.0,
        }
    }

    fn with<T>(&self, ask: impl Fn(&Home) -> T) -> T {
        let films: Vec<Film> = (0..self.maps.len())
            .map(|i| Film {
                map: &self.maps[i],
                held: &self.held[i],
                loose: &self.held[i],
                readers: &self.readers[i],
                landing: &self.landing[i],
                kept: self.readers[i].iter().any(|r| r.who == Who::Keeping),
                whole: self.whole,
                not_now: false,
                open: self.open,
                asked: self.asked,
            })
            .collect();
        let have: i64 = self.held.iter().map(|h| h.count() as i64).sum();
        ask(&Home {
            films: &films,
            coming: &self.coming,
            hands: 6,
            hands_per_film: 4,
            fill: 3,
            per_hand: self.per_hand,
            room: self.room - have,
            closed: 0,
            good_bite: 1,
            meanwhile: 8,
        })
    }

    /// Asks the Planner, checks what must always hold, and does what it says.
    fn ask(&mut self) -> Plan {
        let p = self.with(plan);
        assert_eq!(p, self.with(plan), "same question, same answer");
        for &(i, end) in &p.cut_short {
            self.coming[i].order.pieces.end = end;
        }
        let mut busy: Vec<Order> = self
            .coming
            .iter()
            .enumerate()
            .filter(|(i, _)| !p.call_off.contains(i))
            .map(|(_, c)| c.order.clone())
            .collect();
        for o in &p.fetch {
            assert!(!o.pieces.is_empty());
            for piece in o.pieces.clone() {
                assert!(!self.held[o.film].has(piece), "fetched a piece we hold");
                let twice = |b: &Order| b.film == o.film && b.pieces.contains(&piece);
                assert!(!busy.iter().any(twice), "fetched a piece twice");
            }
            busy.push(o.clone());
        }
        assert!(busy.len() <= 6, "more downloads than hands");
        for film in 0..self.maps.len() {
            let its = busy.iter().filter(|b| b.film == film).count();
            assert!(
                its <= 4,
                "more downloads of one film than its server allows"
            );
        }
        assert_eq!(p.now_for.len(), self.coming.len());
        for &(f, piece) in &p.drop {
            for r in &self.readers[f] {
                if let (Who::Watching, Some(at)) = (r.who, r.at) {
                    let window = self.maps[f].ahead(at, 120.0);
                    assert!(!window.contains(&piece), "dropped what comes next");
                }
            }
            self.held[f].remove(piece);
        }
        self.coming = busy
            .into_iter()
            .map(|order| Coming {
                order,
                quiet: false,
            })
            .collect();
        let have: i64 = self.held.iter().map(|h| h.count() as i64).sum();
        let coming: i64 = self
            .coming
            .iter()
            .map(|c| c.order.pieces.len() as i64)
            .sum();
        assert!(have + coming <= self.room, "too much on disk");
        let again = self.with(plan);
        assert!(
            again.call_off.is_empty() && again.cut_short.is_empty() && again.fetch.is_empty(),
            "it changed its mind at once: {again:?}"
        );
        p
    }

    /// The oldest download arrives.
    fn one_arrives(&mut self) {
        if !self.coming.is_empty() {
            let o = self.coming.remove(0).order;
            o.pieces.for_each(|p| self.held[o.film].add(p));
        }
    }

    fn watch(&mut self, film: usize, at: f64) {
        let byte = self.maps[film].ahead(0, at).end as u64 * PIECE;
        self.readers[film] = vec![Reader {
            who: Who::Watching,
            at: Some(byte),
            asked: Some((byte / PIECE) as Piece),
            lead: 0.0,
            short: false,
        }];
    }

    fn in_hand(&self, film: usize) -> f64 {
        let at = self.readers[film][0].at.unwrap();
        self.with(|h| in_hand_at(&h.films[film], at))
    }

    fn pictures(&self, step: usize) -> bool {
        let all = self.maps[0].previews();
        all.iter()
            .step_by(step)
            .all(|p| self.held[0].has_all(p.clone()))
    }
}

#[test]
fn first_the_screen_then_rough_pictures_then_the_reserve_then_everything() {
    let mut r = Room::new(vec![a_film(1, 45.0)], i64::MAX / 2);
    r.watch(0, 3000.0);
    let (mut rough_at, mut full_at, mut all_at) = (None, None, None);
    for _ in 0..20_000 {
        r.ask();
        r.one_arrives();
        let hand = r.in_hand(0);
        if rough_at.is_none() && r.pictures(12) {
            rough_at = Some(hand);
        }
        if full_at.is_none() && hand >= 119.0 {
            full_at = Some(r.pictures(12));
        }
        if all_at.is_none() && r.pictures(1) {
            all_at = Some(hand);
        }
        if r.coming.is_empty() {
            break;
        }
    }
    assert!((30.0..60.0).contains(&rough_at.unwrap()), "{rough_at:?}");
    assert_eq!(
        full_at,
        Some(true),
        "the reserve went before rough pictures"
    );
    assert!(all_at.unwrap() >= 119.0, "{all_at:?}");
    assert_eq!(
        r.held[0].count(),
        r.maps[0].pieces(),
        "the whole film arrived"
    );
}

#[test]
fn a_jump_stops_everything_that_is_not_nearly_here() {
    let mut r = Room::new(vec![a_film(2, 45.0)], i64::MAX / 2);
    r.watch(0, 100.0);
    for _ in 0..400 {
        r.ask();
        r.one_arrives();
    }
    r.ask();
    let before: Vec<Order> = r.coming.iter().map(|c| c.order.clone()).collect();
    assert!(before.iter().all(|o| !o.why.is_urgent()));
    r.watch(0, 5000.0);
    let p = r.ask();
    let nearly = before.iter().filter(|o| o.pieces.len() <= 8).count();
    assert_eq!(p.call_off.len(), before.len() - nearly);
    assert_eq!(p.fetch[0].why, Why::Waiting);
    assert_eq!(
        p.fetch[0].pieces.start as u64 * PIECE,
        r.readers[0][0].at.unwrap()
    );
    assert!(
        p.fetch.iter().all(|o| o.why <= Why::OnScreen),
        "{:?}",
        p.fetch
    );
    // Back to the part we hold: nothing is needed there, so nothing urgent is fetched.
    r.watch(0, 100.0);
    assert!(r.ask().fetch.iter().all(|o| !o.why.is_urgent()));
}

#[test]
fn a_viewer_goes_before_a_copy_and_the_one_running_dry_goes_first() {
    let mut r = Room::new(vec![a_film(3, 45.0), a_film(4, 45.0)], i64::MAX / 2);
    r.readers[1] = vec![Reader {
        who: Who::Copying,
        at: Some(0),
        asked: Some(0),
        lead: 0.0,
        short: false,
    }];
    assert!(r.ask().fetch.iter().all(|o| o.why >= Why::CopyALittle));
    r.watch(0, 1000.0);
    let p = r.ask();
    assert!(!p.call_off.is_empty());
    assert!(p.fetch.iter().all(|o| o.film == 0));
    for _ in 0..300 {
        r.one_arrives();
        r.ask();
    }
    r.watch(1, 2000.0);
    assert!(r.ask().fetch.iter().all(|o| o.film == 1));
}

#[test]
fn a_viewer_with_film_in_hand_lets_a_copy_go_on() {
    let mut r = Room::new(vec![a_film(3, 45.0), a_film(4, 45.0)], i64::MAX / 2);
    r.readers[1] = vec![Reader {
        who: Who::Copying,
        at: Some(0),
        asked: Some(0),
        lead: 0.0,
        short: false,
    }];
    r.watch(0, 1000.0);
    r.readers[0][0].lead = 12.0;
    let fetch = r.ask().fetch;
    let copying = fetch.iter().filter(|o| o.film == 1).count();
    assert_eq!((copying, fetch.len()), (1, 3), "{fetch:?}");
    assert!(fetch.iter().all(|o| o.film == 1 || o.why == Why::Soon));
}

#[test]
fn what_can_wait_does_while_a_player_runs_out_of_film_that_is_here() {
    let mut r = Room::new(vec![a_film(3, 45.0), a_film(4, 45.0)], i64::MAX / 2);
    r.readers[1] = vec![Reader {
        who: Who::Copying,
        at: Some(0),
        asked: Some(0),
        lead: 0.0,
        short: false,
    }];
    r.watch(0, 1000.0);
    r.readers[0][0].short = true;
    // Little is here: that comes first, and the way to the player isn't what is short.
    assert!(r.ask().fetch.iter().all(|o| o.why.is_urgent()));
    while !r.coming.is_empty() {
        r.one_arrives();
        r.ask();
    }
    // Half a minute is here, and the copy has its little bit: the rest waits.
    assert!((30.0..60.0).contains(&r.in_hand(0)), "{}", r.in_hand(0));
    assert!(r.held[1].count() > 0);
    r.readers[0][0].short = false;
    let fetch = r.ask().fetch;
    assert!(fetch.iter().any(|o| o.why > Why::Ready), "{fetch:?}");
}

#[test]
fn a_kept_film_arrives_whole_after_the_viewer_and_is_never_dropped() {
    // Room for the kept film and a little of the other.
    let maps = vec![a_film(1, 10.0), a_film(2, 45.0)];
    let whole = maps[0].pieces();
    let mut r = Room::new(maps, whole as i64 + 8000);
    r.readers[0] = vec![Reader {
        who: Who::Keeping,
        at: None,
        asked: None,
        lead: 0.0,
        short: false,
    }];
    r.watch(1, 1000.0);
    assert!(r.ask().fetch.iter().all(|o| o.film == 1));
    for n in 0..20_000 {
        if r.coming.is_empty() {
            break;
        }
        r.one_arrives();
        if n % 100 == 0 {
            r.watch(1, 1000.0 + n as f64);
        }
        let p = r.ask();
        assert!(p.drop.iter().all(|&(f, _)| f == 1), "dropped a kept piece");
    }
    assert_eq!(r.held[0].count(), whole);
}

#[test]
fn a_quiet_connection_gets_a_second_try() {
    let mut r = Room::new(vec![a_film(5, 45.0)], i64::MAX / 2);
    r.watch(0, 1000.0);
    let first = r.ask().fetch[0].clone();
    r.coming.truncate(1);
    r.coming[0].quiet = true;
    let again = r.with(plan);
    assert!(again.call_off.is_empty());
    assert_eq!(again.fetch[0].pieces, first.pieces);
}

#[test]
fn a_long_download_that_becomes_urgent_gets_help() {
    let mut r = Room::new(vec![a_film(5, 45.0)], i64::MAX / 2);
    r.watch(0, 1000.0);
    let at = (r.readers[0][0].at.unwrap() / PIECE) as Piece;
    r.coming = vec![Coming {
        order: Order {
            film: 0,
            pieces: at..at + 60,
            why: Why::Rest,
        },
        quiet: false,
    }];
    let p = r.ask();
    assert_eq!(p.cut_short, [(0, at + 4)]);
    assert_eq!(p.fetch[0].pieces.start, at + 4);
    // Nearly done: no use.
    r.coming = vec![Coming {
        order: Order {
            film: 0,
            pieces: at..at + 8,
            why: Why::Rest,
        },
        quiet: false,
    }];
    assert_eq!(r.ask().cut_short, []);
}

#[test]
fn whoever_waits_goes_around_a_download_that_is_still_far_from_it() {
    let mut r = Room::new(vec![a_film(5, 45.0)], i64::MAX / 2);
    r.watch(0, 1000.0);
    let at = (r.readers[0][0].at.unwrap() / PIECE) as Piece;
    r.coming = vec![Coming {
        order: Order {
            film: 0,
            pieces: at - 3..at + 2,
            why: Why::OnScreen,
        },
        quiet: false,
    }];
    let p = r.ask();
    assert_eq!(p.cut_short, [(0, at)]);
    assert_eq!(p.fetch[0].pieces.start, at);
}

#[test]
fn whoever_waits_never_waits_for_room() {
    // Sixteen pieces of room, all taken by the film's own start and end.
    let mut r = Room::new(vec![FilmMap::without_index(24 * PIECE)], 16);
    (2..12).chain(18..24).for_each(|p| r.held[0].add(p));
    r.watch(0, 0.0);
    r.readers[0][0] = Reader {
        at: None,
        asked: Some(13),
        ..r.readers[0][0]
    };
    for _ in 0..8 {
        r.ask();
        r.one_arrives();
    }
    assert!(r.held[0].has(13));
}

#[test]
fn dragging_fetches_one_picture_and_not_what_comes_after() {
    let mut r = Room::new(vec![a_film(6, 45.0)], i64::MAX / 2);
    r.watch(0, 1000.0);
    r.readers[0][0].who = Who::Dragging;
    let p = r.ask();
    let urgent: Vec<_> = p.fetch.iter().filter(|o| o.why.is_urgent()).collect();
    let pieces: usize = urgent.iter().map(|o| o.pieces.len()).sum();
    assert_eq!(pieces, r.maps[0].picture() as usize);
}

#[test]
fn a_glance_at_the_index_does_not_stop_the_start_of_the_film() {
    let mut r = Room::new(vec![FilmMap::without_index(4 << 30)], i64::MAX / 2);
    let end = r.maps[0].pieces() - 1;
    r.held[0].add(end);
    let opening = |asked| Reader {
        who: Who::Watching,
        at: None,
        asked: Some(asked),
        lead: 0.0,
        short: false,
    };
    r.readers[0] = vec![opening(0)];
    assert!(!r.ask().fetch.is_empty());
    // The index is here already.
    r.readers[0] = vec![opening(end)];
    assert!(r.ask().call_off.is_empty());
    // Nobody has the film open any more: only what is nearly here may finish.
    r.readers[0].clear();
    let p = r.ask();
    assert!(p.fetch.is_empty());
    assert!(r.coming.iter().all(|c| c.order.pieces.len() <= 8));
}

/// Between "stop waiting" and "read on from here", nobody seems to want the place.
#[test]
fn letting_go_of_the_scrub_bar_keeps_what_is_on_its_way() {
    let mut r = Room::new(vec![a_film(1, 40.0)], i64::MAX / 2);
    let place = r.maps[0].ahead(0, 3000.0).end;
    let dragging = |asked| Reader {
        who: Who::Dragging,
        at: None,
        asked,
        lead: 0.0,
        short: false,
    };
    r.readers[0] = vec![dragging(Some(place))];
    let first = r.ask().fetch[0].clone();
    assert_eq!((first.pieces.start, first.why), (place, Why::Waiting));
    r.readers[0] = vec![dragging(None)];
    r.ask();
    assert!(r.coming.iter().any(|c| c.order == first));
    // Somewhere else is urgent: that starts at once, whatever is still finishing.
    r.readers[0] = vec![dragging(Some(place + 1000))];
    let p = r.ask();
    assert_eq!(p.fetch[0].pieces.start, place + 1000);
}

#[test]
fn a_new_connection_does_not_get_what_the_open_one_brings_sooner() {
    let mut r = Room::new(vec![a_film(1, 80.0)], i64::MAX / 2);
    r.open = 1;
    r.watch(0, 600.0);
    r.readers[0][0].asked = None;
    let p = r.ask();
    assert_eq!(p.fetch[0].pieces.len(), 8);
    assert_eq!(p.fetch[1].pieces.len(), 4);
    // And it isn't cut short in favour of one either.
    r.open = 0;
    assert!(r.ask().cut_short.is_empty());
}

#[test]
fn a_server_asked_a_lot_is_asked_less_often_and_for_more() {
    let mut r = Room::new(vec![a_film(1, 45.0)], i64::MAX / 2);
    r.watch(0, 1000.0);
    r.readers[0][0].asked = None;
    let first = |r: &Room| r.with(plan).fetch.first().map(|o| o.pieces.len());
    let bites = [0.0, 0.3, 0.6, 0.9].map(|asked| {
        r.asked = asked;
        first(&r).unwrap()
    });
    assert!(bites.is_sorted() && bites[3] >= 4 * bites[0], "{bites:?}");
    // Someone looks at a still picture, so there is still a little.
    r.asked = 1.1;
    assert!(first(&r).is_some());
    r.asked = 1.15;
    assert_eq!(first(&r), None);
    r.readers[0][0].lead = 12.0;
    r.asked = 1.0;
    assert_eq!(first(&r), None);
    // With plenty in hand nothing is urgent, and the last quarter isn't touched.
    r.readers[0][0].lead = 60.0;
    r.readers[0][0].asked = None;
    r.asked = 0.7;
    assert!(first(&r).is_some());
    r.asked = 0.8;
    assert_eq!(first(&r), None);
}

/// Half a minute in hand, and the reserve has to wait: the half minute moves on with the film,
/// piece by piece.
#[test]
fn a_film_that_plays_on_is_not_followed_piece_by_piece() {
    let mut r = Room::new(vec![a_film(1, 45.0)], i64::MAX / 2);
    r.asked = 0.8;
    let mut requests = Vec::new();
    for second in 0..300 {
        r.watch(0, 1000.0 + second as f64 / 5.0);
        let fetch = r.ask().fetch;
        requests.extend(fetch.iter().map(|o| (o.why, o.pieces.len())));
        while !r.coming.is_empty() {
            r.one_arrives();
        }
    }
    let small = requests
        .iter()
        .filter(|(why, n)| *why == Why::Soon && *n < 8);
    assert!(small.count() < 5, "{requests:?}");
}

#[test]
fn what_nobody_wants_does_not_wait_for_a_quiet_connection() {
    let mut r = Room::new(vec![a_film(1, 45.0)], i64::MAX / 2);
    r.watch(0, 1000.0);
    r.ask();
    r.coming.iter_mut().for_each(|c| c.quiet = true);
    let before = r.coming.len();
    r.watch(0, 5000.0);
    assert_eq!(r.with(plan).call_off.len(), before);
}

#[test]
fn a_film_without_an_index_is_read_in_order() {
    let mut r = Room::new(vec![FilmMap::without_index(4 << 30)], i64::MAX / 2);
    r.watch(0, 0.0);
    let mut next = 0;
    for _ in 0..2000 {
        for o in r.ask().fetch {
            assert_eq!(o.pieces.start, next);
            next = o.pieces.end;
        }
        r.one_arrives();
    }
}

#[test]
fn a_small_disk_still_plays_the_whole_film() {
    // Room for about five minutes of it.
    let mut r = Room::new(vec![a_film(7, 45.0)], 6500);
    for minute in 0..119 {
        r.watch(0, minute as f64 * 60.0);
        for _ in 0..400 {
            r.ask();
            r.one_arrives();
        }
        assert!(r.in_hand(0) > 55.0, "minute {minute}: {}", r.in_hand(0));
    }
    // Paused with the disk full: it comes to rest.
    for _ in 0..500 {
        r.ask();
        r.one_arrives();
    }
    let p = r.ask();
    assert_eq!((p.fetch.len(), p.drop.len()), (0, 0));
}

#[test]
fn of_a_film_too_big_to_keep_a_stretch_around_the_viewer_stays() {
    let mut r = Room::new(vec![a_film(11, 65.0)], 1 << 30);
    r.whole = false;
    let settle = |r: &mut Room| loop {
        r.ask();
        if r.coming.is_empty() {
            break;
        }
        r.one_arrives();
    };
    let forty_minutes = r.maps[0].pieces() as f64 * 2400.0 / SECONDS;
    for minute in 0..110 {
        r.watch(0, minute as f64 * 60.0);
        settle(&mut r);
        let left = SECONDS - minute as f64 * 60.0;
        assert!(r.in_hand(0) > left.min(1800.0) - 20.0, "minute {minute}");
        // The scrub pictures of the whole film come on top.
        let previews: usize = r.maps[0].previews().iter().map(|p| p.len()).sum();
        let held = r.held[0].count() as f64 - previews as f64;
        assert!(held < forty_minutes * 1.3, "minute {minute}: {held}");
        let at = r.readers[0][0].at.unwrap();
        let back = r.maps[0].behind(at, 500.0);
        assert!(minute < 9 || r.held[0].has_all(back), "minute {minute}");
    }
    // A jump alone takes nothing away: the way back is still there.
    let before = r.held[0].count();
    r.watch(0, 600.0);
    r.watch(0, 6900.0);
    assert!(r.ask().drop.len() < 200 && r.held[0].count() + 200 > before);
}

/// Whatever people do, the promises in `Room::ask` hold.
#[test]
fn wild_evenings() {
    std::thread::scope(|s| {
        for seed in 1..=16 {
            s.spawn(move || {
                let mut dice = Dice(seed);
                let maps = vec![a_film(seed, 45.0), a_film(seed + 99, 60.0)];
                let mut r = Room::new(maps, 5000 + (dice.roll() * 20_000.0) as i64);
                r.whole = seed % 2 == 0;
                for _ in 0..3000 {
                    let f = (dice.roll() * 2.0) as usize;
                    match (dice.roll() * 40.0) as u32 {
                        0 => r.watch(f, dice.roll() * 7000.0),
                        1 => r.readers[f].clear(),
                        2 => {
                            let at = r.maps[f].ahead(0, dice.roll() * 7000.0).end;
                            r.landing[f] = std::iter::once(at..at + 16).collect();
                        }
                        3 => r.landing[f].clear(),
                        4 if !r.readers[f].is_empty() => r.readers[f][0].who = Who::Dragging,
                        5 if !r.readers[f].is_empty() => r.readers[f][0].who = Who::Copying,
                        _ => r.one_arrives(),
                    }
                    r.ask();
                }
            });
        }
    });
}

#[test]
fn slow_connections_all_work_at_once_for_a_film_that_needs_them() {
    let urgent_at_once = |per_hand: f64| {
        let mut r = Room::new(vec![a_film(7, 63.0)], i64::MAX / 2);
        r.per_hand = per_hand;
        r.watch(0, 1000.0);
        let p = r.ask();
        let urgent = p.fetch.iter().filter(|o| o.why.is_urgent()).count();
        (p.fill, urgent)
    };
    // Three at 40 Mbps bring more than the film needs: no change.
    assert_eq!(urgent_at_once(40.0), (3, 3));
    // At 20 Mbps three fall behind a 63 Mbps film, so the fourth helps at once.
    let (fill, urgent) = urgent_at_once(20.0);
    assert!(fill > 3, "{fill}");
    assert_eq!(urgent, 4);
    // Never past what the server allows for one film.
    assert_eq!(urgent_at_once(8.0).1, 4);
}
