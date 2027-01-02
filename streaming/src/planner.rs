//! The Planner: the only part that decides what to download and what to drop, for every film
//! open in the house. **It decides, and never does.** It has no network, no disk, no clock and
//! no memory: the same question always gets the same answer.

use crate::film_map::FilmMap;
use crate::pieces::{Held, Piece};
use shared::bytes::Who;
use std::ops::Range;

/// Until a viewer has this many seconds of film, they look at a still picture.
const STILL: f64 = 3.0;
/// What must be here now, in seconds of film.
const ON_SCREEN: f64 = 10.0;
/// With this much in hand, a few rough pictures may go first.
const SOON: f64 = 30.0;
/// The full reserve.
const RESERVE: f64 = 120.0;
/// Under this much in hand, playing sets how slow downloading may get.
const NEARLY_FULL: f64 = 110.0;
/// Keep this much behind the screen, for skipping back.
const KEEP_BEHIND: f64 = 60.0;
/// Of a film too big to keep whole, this much is fetched ahead: the internet may go for a while.
const FAR_AHEAD: f64 = 1800.0;
/// And this much stays behind the screen.
const FAR_BEHIND: f64 = 600.0;
/// A film's first and last pieces say what it is: opening it again reads them.
const HEAD: Piece = 16;
const TAIL: Piece = 8;
/// What a copy gets once nobody is waiting: about one connection's worth (4 MB).
const A_LITTLE: Piece = 16;
/// This many hands stay free for someone who is waiting.
const SPARE_HANDS: usize = 2;
/// And this many of those one film may have.
const SPARE_FOR_FILM: usize = 1;
/// One download asks for at most this many pieces (32 MB).
pub const BIGGEST_BITE: Piece = 128;
/// Dropping goes in batches of at least this many pieces, when there are.
const DROP_AT_ONCE: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct Reader {
    pub who: Who,
    /// Where it reads on from, in order (a byte).
    pub at: Option<u64>,
    /// The piece it asked for last, which may be somewhere else (an index).
    pub asked: Option<Piece>,
    /// Seconds of film its viewer surely has already: the player keeps some of its own.
    pub lead: f64,
    /// Its viewer says that the player is nearly out of film.
    pub short: bool,
}

/// Why a piece is wanted. The order is the order of importance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Why {
    /// Someone is waiting for it, looking at a still picture.
    Waiting,
    /// The next ten seconds.
    OnScreen,
    /// Where a finger rests on the scrub bar.
    Landing,
    /// The next bit of a copy, so that it keeps going whoever is watching.
    CopyALittle,
    /// The next half minute.
    Soon,
    /// The start of a film whose page is open.
    Ready,
    /// A scrub picture every two minutes.
    RoughPictures,
    /// The next two minutes.
    Reserve,
    /// The scrub pictures in between.
    Pictures,
    Copy,
    /// Nothing is urgent any more.
    Rest,
}

impl Why {
    pub const ALL: [Why; 11] = [
        Why::Waiting,
        Why::OnScreen,
        Why::Landing,
        Why::CopyALittle,
        Why::Soon,
        Why::Ready,
        Why::RoughPictures,
        Why::Reserve,
        Why::Pictures,
        Why::Copy,
        Why::Rest,
    ];

    /// Someone would notice if this came late. Everything else minds its manners.
    pub fn is_urgent(self) -> bool {
        self <= Why::Soon && self != Why::CopyALittle
    }

    /// How many pieces to ask for at once. The connections share the line, so what somebody waits
    /// for goes in small bites: that way it arrives in order. With some film `in_hand` (seconds)
    /// they can be bigger, so that the line isn't waiting for replies (`good`: the least that is
    /// worth a reply's wait).
    fn bite(self, in_hand: f64, good: Piece) -> Piece {
        match self {
            Why::Waiting | Why::Landing => 4,
            Why::OnScreen | Why::Soon if in_hand < 1.0 => 4,
            Why::OnScreen | Why::Soon if in_hand < STILL => 8,
            Why::Rest => good.max(64),
            _ => good.max(16),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Order {
    /// Which of `Home::films`. (One under way may be for a film closed since.)
    pub film: usize,
    pub pieces: Range<Piece>,
    pub why: Why,
}

/// A film somebody has open.
pub struct Film<'a> {
    pub map: &'a FilmMap,
    pub held: &'a Held,
    /// The pieces that give room back when dropped.
    pub loose: &'a Held,
    pub readers: &'a [Reader],
    /// What letting go of the scrub bar would need, once the finger rests.
    pub landing: &'a [Range<Piece>],
    /// It is here to stay: nothing of it is dropped.
    pub kept: bool,
    /// All of it fits on the disk. Of any other only a stretch around the viewer is kept.
    pub whole: bool,
    /// TorBox asked us to come back a little later.
    pub not_now: bool,
    /// How many connections to its server are open with nothing to do.
    pub open: usize,
    /// How much of what its server may be asked in a minute it has been asked. It must stay well
    /// under 1.25: there the server would shut us out.
    pub asked: f64,
}

impl Film<'_> {
    /// Its server may be asked for something now.
    fn may_ask(&self, wish: &Wish) -> bool {
        // The last quarter is for whoever may be waiting soon, and who is waiting may go a little
        // over.
        let most = match wish.why.is_urgent() {
            true if wish.is_still() => 1.15,
            true => 1.0,
            false => 0.75,
        };
        !self.not_now && self.asked < most
    }
}

/// A download under way.
pub struct Coming {
    pub order: Order,
    /// Nothing has come for a while: another connection may try the same pieces.
    pub quiet: bool,
}

/// Everything the Planner is told.
pub struct Home<'a> {
    pub films: &'a [Film<'a>],
    pub coming: &'a [Coming],
    /// How many downloads may run at once.
    pub hands: usize,
    /// The most of them for one film: servers ask for no more connections than this to a link.
    pub hands_per_film: usize,
    /// How many of them already fill the line. For what is urgent no more than this: they
    /// would only take the line from the piece needed first.
    pub fill: usize,
    /// How fast one connection has brought film lately (Mbps). When that few of them would bring
    /// less than the films need, more work at once.
    pub per_hand: f64,
    /// How many more pieces fit without dropping anything.
    pub room: i64,
    /// How many pieces films nobody has open would give back.
    pub closed: i64,
    /// Asking for less than this at once wastes the line on waiting for replies.
    pub good_bite: Piece,
    /// How much an open connection brings before a new one brings anything.
    pub meanwhile: Piece,
}

impl Home<'_> {
    /// How much one connection is asked for. What is urgent comes in small bites so that others
    /// can help, but with no other open one, help would come too late for the first (which is
    /// one of the `open`). And the more a server has been asked, the more each request is for: it
    /// counts requests, not bytes.
    fn bite(&self, wish: &Wish, film: &Film, open: usize) -> Piece {
        let quarters = (film.asked * 4.0).clamp(0.0, 3.0) as u32;
        // Whoever has little film in hand is spared that for as long as possible: a skip lands where
        // these are still on their way.
        let little = wish.is_still() || (wish.why.is_urgent() && wish.in_hand < ON_SCREEN);
        let often = quarters.saturating_sub(little.into());
        let bite = (wish.why.bite(wish.in_hand, self.good_bite) << often).min(BIGGEST_BITE);
        if wish.why.is_urgent() && open == 1 {
            return bite.max(self.meanwhile);
        }
        bite
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    /// Which of `coming` to stop, by position.
    pub call_off: Vec<usize>,
    /// Which of `coming` end sooner than ordered, and before which piece.
    pub cut_short: Vec<(usize, Piece)>,
    /// What each of `coming` is wanted for by now: it can matter more than when it began.
    pub now_for: Vec<Option<Why>>,
    /// What to delete to make room, and of which film.
    pub drop: Vec<(usize, Piece)>,
    /// What to start downloading, most important first.
    pub fetch: Vec<Order>,
    /// Polite downloading must not get slower than this, or a film falls behind (Mbps).
    pub keep_up: f64,
    /// How many downloads may work at once for what is urgent.
    pub fill: usize,
}

/// What now?
pub fn plan(home: &Home) -> Plan {
    let wishes = wishes(home);
    let whole = |i: usize| {
        let order = &home.coming[i].order;
        (order.film, order.pieces.clone())
    };
    let cut_short = cut_short(home, &wishes, &wanted_for(home, &wishes, whole));
    // What each download under way will bring.
    let bringing = |i: usize| {
        let order = &home.coming[i].order;
        let end = cut_short.iter().find(|(n, _)| *n == i);
        let end = end.map_or(order.pieces.end, |(_, end)| *end);
        (order.film, order.pieces.start..end)
    };
    let wanted_for = wanted_for(home, &wishes, bringing);
    let now_for: Vec<Option<Why>> = wanted_for.iter().map(|w| Some(w.as_ref()?.why)).collect();
    let (call_off, ending) = call_off(home, &wishes, &now_for, bringing);
    let staying: Vec<usize> = (0..home.coming.len())
        .filter(|i| !call_off.contains(i))
        .collect();
    let mut busy: Vec<(usize, Range<Piece>)> = staying
        .iter()
        .filter(|&&i| !home.coming[i].quiet)
        .map(|&i| bringing(i))
        .collect();
    let mut hands = staying.len();
    let mut open: Vec<usize> = home.films.iter().map(|f| f.open).collect();
    let mut for_film = vec![0; home.films.len()];
    for &i in &staying {
        for_film[home.coming[i].order.film] += 1;
    }
    // Those that only come to their end don't keep anything urgent from starting.
    let mut working = staying
        .iter()
        .filter(|i| !home.coming[**i].quiet && !ending.contains(i))
        .count();
    let mut room = home.room;
    room -= staying
        .iter()
        .map(|&i| bringing(i).1.len() as i64)
        .sum::<i64>();

    let keep_up = keep_up(home);
    let mut plan = Plan {
        keep_up,
        fill: fill(home, keep_up),
        drop: long_watched(home),
        ..Plan::default()
    };
    room += plan.drop.len() as i64;
    'wishes: for wish in &wishes {
        let urgent = wish.why.is_urgent();
        let spared = |all: usize, spare: usize| {
            if urgent {
                all
            } else {
                all.saturating_sub(spare).max(1)
            }
        };
        let most = spared(home.hands, SPARE_HANDS);
        let most_for_film = spared(home.hands_per_film, SPARE_FOR_FILM);
        let film = &home.films[wish.film];
        if !film.may_ask(wish) {
            continue;
        }
        let mut from = wish.pieces.start;
        while hands < most && for_film[wish.film] < most_for_film {
            let within = from..wish.pieces.end;
            let bite = home.bite(wish, film, open[wish.film]);
            let to = wish.end(film.map);
            let Some(run) = next_run(film.held, &busy, wish.film, within, to, bite) else {
                continue 'wishes;
            };
            if urgent && working >= plan.fill {
                // Its turn comes next, before anything that can wait.
                break 'wishes;
            }
            // Films nobody has open go before anything of an open one, but never for the mere
            // rest of a film.
            let give = if wish.why == Why::Rest {
                0
            } else {
                home.closed
            };
            let short = run.len() as i64 - (room + give);
            if short > 0 {
                let Some(spare) = spare(home, wish, run.end, short as usize, &plan.drop) else {
                    // No room for this means none for anything less important either.
                    break 'wishes;
                };
                room += spare.len() as i64;
                plan.drop.extend(spare);
            }
            room -= run.len() as i64;
            hands += 1;
            for_film[wish.film] += 1;
            open[wish.film] = open[wish.film].saturating_sub(1);
            working += 1;
            from = run.end;
            busy.push((wish.film, run.clone()));
            plan.fetch.push(Order {
                film: wish.film,
                pieces: run,
                why: wish.why,
            });
        }
        // No hand left for something on screen: nothing else starts, for it would stop at once.
        let within = from..wish.pieces.end;
        if wish.why <= Why::Landing
            && next_run(film.held, &busy, wish.film, within, wish.pieces.end, 1).is_some()
        {
            break;
        }
    }
    plan.call_off = call_off;
    plan.cut_short = cut_short;
    plan.now_for = now_for;
    plan
}

struct Wish {
    film: usize,
    pieces: Range<Piece>,
    why: Why,
    /// Seconds of film its viewer has left: the one closest to running out goes first.
    in_hand: f64,
}

impl Wish {
    /// Its viewer looks at a still picture, or will in a moment.
    fn is_still(&self) -> bool {
        matches!(self.why, Why::Waiting | Why::Landing)
            || (self.why.is_urgent() && self.in_hand < STILL)
    }

    /// How far one request for it may go. What moves on with a viewer or a copy goes past its end:
    /// that comes next anyway, and following it piece by piece would take a request for each.
    fn end(&self, map: &FilmMap) -> Piece {
        let moves_on = matches!(
            self.why,
            Why::OnScreen | Why::CopyALittle | Why::Soon | Why::Reserve | Why::Copy
        );
        if moves_on {
            map.pieces()
        } else {
            self.pieces.end
        }
    }
}

/// Everything we would like to have, most important first. This list is the whole policy.
fn wishes(home: &Home) -> Vec<Wish> {
    let mut list = Vec::new();
    for (n, film) in home.films.iter().enumerate() {
        let map = film.map;
        let mut in_hand = f64::INFINITY;
        for r in film.readers {
            if let (Who::Watching, Some(at)) = (r.who, r.at) {
                in_hand = in_hand.min(r.lead + in_hand_at(film, at));
            }
        }
        let mut wish = |why, pieces: Range<Piece>| {
            list.push(Wish {
                film: n,
                pieces,
                why,
                in_hand,
            })
        };
        for r in film.readers {
            // While a film is being opened, its next read is anyone's guess.
            let guess = !map.has_index() && r.asked.is_some_and(|p| film.held.has(p));
            if let Some(p) = r.asked.filter(|_| !guess) {
                let why = match r.who {
                    Who::Watching if r.lead >= ON_SCREEN => Why::Soon,
                    Who::Watching if r.lead >= STILL => Why::OnScreen,
                    Who::Watching | Who::Dragging => Why::Waiting,
                    Who::Ready => Why::OnScreen,
                    Who::Looking => Why::RoughPictures,
                    Who::Copying => Why::CopyALittle,
                    Who::Keeping => Why::Copy,
                };
                let many = match r.who {
                    Who::Copying => A_LITTLE,
                    _ => map.picture(),
                };
                wish(why, p..(p + many).min(map.pieces()));
            }
            if r.who == Who::Keeping {
                wish(Why::Copy, 0..map.pieces());
            }
            let Some(at) = r.at else { continue };
            match r.who {
                Who::Watching => {
                    if r.lead < ON_SCREEN {
                        wish(Why::OnScreen, map.ahead(at, ON_SCREEN - r.lead));
                    }
                    if r.lead < SOON {
                        wish(Why::Soon, map.ahead(at, SOON - r.lead));
                    }
                    wish(Why::Reserve, map.ahead(at, RESERVE));
                    // Onwards from here, then whatever was skipped before it.
                    let here = map.ahead(at, 0.0).start;
                    if map.has_index() && !film.whole {
                        // In whole bites: following the viewer piece by piece would take a
                        // request for each.
                        let far = map.ahead(at, FAR_AHEAD).end.next_multiple_of(BIGGEST_BITE);
                        wish(Why::Rest, here..far.min(map.pieces()));
                    } else if map.has_index() {
                        wish(Why::Rest, here..map.pieces());
                        wish(Why::Rest, 0..here);
                    }
                }
                Who::Ready => wish(Why::Ready, map.ahead(at, SOON)),
                Who::Copying => {
                    let ahead = map.ahead(at, SOON);
                    let little = ahead.start..ahead.end.min(ahead.start + A_LITTLE);
                    wish(Why::CopyALittle, little);
                    wish(Why::Copy, ahead);
                }
                Who::Dragging | Who::Looking | Who::Keeping => {}
            }
        }
        for pieces in film.landing {
            wish(Why::Landing, pieces.clone());
        }
        // Pictures across the whole film first, then the ones in between.
        let shown = |who| matches!(who, Who::Watching | Who::Dragging | Who::Looking);
        if film.readers.iter().any(|r| shown(r.who)) {
            for (rough, pieces) in map.previews_in_turn() {
                let why = if rough {
                    Why::RoughPictures
                } else {
                    Why::Pictures
                };
                wish(why, pieces.clone());
            }
        }
    }
    if way_is_narrow(home) {
        list.retain(|w| w.why <= Why::Ready);
    }
    list.sort_by(|a, b| a.why.cmp(&b.why).then(a.in_hand.total_cmp(&b.in_hand)));
    list
}

/// A player is nearly out of film that is here already: the way to it carries too little. What
/// comes in over the same network takes some of that, so whatever can wait does.
fn way_is_narrow(home: &Home) -> bool {
    home.films.iter().any(|film| {
        let mut short = film.readers.iter().filter(|r| r.short);
        short.any(|r| r.at.is_some_and(|at| in_hand_at(film, at) >= SOON))
    })
}

/// Seconds of film in hand from `at` on, without a gap.
pub fn in_hand_at(film: &Film, at: u64) -> f64 {
    let from = film.map.ahead(at, 0.0).start;
    let gap = film.held.next_missing(from..film.map.pieces());
    film.map
        .seconds_between(at, gap.unwrap_or(film.map.pieces()))
}

/// The next stretch of a wish that is neither here nor on its way. It begins `within` the wish and
/// ends before `to`.
fn next_run(
    held: &Held,
    busy: &[(usize, Range<Piece>)],
    film: usize,
    within: Range<Piece>,
    to: Piece,
    bite: Piece,
) -> Option<Range<Piece>> {
    let coming = |p: Piece| busy.iter().find(|(f, r)| *f == film && r.contains(&p));
    let mut start = within.start;
    loop {
        start = held.next_missing(start..within.end)?;
        match coming(start) {
            Some((_, r)) => start = r.end,
            None => break,
        }
    }
    let end = (start..to.min(start + bite))
        .take_while(|&p| !held.has(p) && coming(p).is_none())
        .last()?
        + 1;
    Some(start..end)
}

/// The most important wish that each download under way serves.
fn wanted_for<'a>(
    home: &Home,
    wishes: &'a [Wish],
    bringing: impl Fn(usize) -> (usize, Range<Piece>),
) -> Vec<Option<&'a Wish>> {
    let wanted_for = |i: usize| {
        let (film, order) = bringing(i);
        let overlaps =
            |w: &&Wish| w.film == film && w.pieces.start < order.end && order.start < w.pieces.end;
        wishes.iter().find(overlaps)
    };
    (0..home.coming.len()).map(wanted_for).collect()
}

/// A long download that has become urgent: this ends it after a small bite, so that the other
/// connections help with what comes next instead of leaving it all to that one. And one that
/// is still far from what somebody is waiting for ends before it: another goes straight there.
fn cut_short(home: &Home, wishes: &[Wish], now_for: &[Option<&Wish>]) -> Vec<(usize, Piece)> {
    let waiting = || wishes.iter().take_while(|w| w.why == Why::Waiting);
    let coming = home.coming.iter().zip(now_for).enumerate();
    coming
        .filter_map(|(i, (c, wish))| {
            let wish = wish.filter(|w| w.why.is_urgent())?;
            let (film, end) = (c.order.film, c.order.pieces.end);
            let its = home.films.get(film)?;
            let bite = home.bite(wish, its, its.open + 1);
            let held = home.films[film].held;
            let next = held.next_missing(c.order.pieces.clone())?;
            let far = next + home.good_bite.max(1)..end;
            let straight = waiting()
                .filter(|w| w.film == film)
                .filter_map(|w| held.next_missing(w.pieces.clone()))
                .filter(|p| far.contains(p))
                .min();
            straight
                .or((end - next > 2 * bite).then_some(next + bite))
                .map(|end| (i, end))
        })
        .collect()
}

/// What nobody wants any more stops, once it is in the way. And when something on screen is
/// missing and nobody is fetching it, everything that can wait stops too.
///
/// But stopping costs the connection, and servers don't like many new ones. What will be here
/// before a new connection says anything may as well finish: then its connection can help.
/// Returns what stops, and what comes to its end that way.
fn call_off(
    home: &Home,
    wishes: &[Wish],
    now_for: &[Option<Why>],
    bringing: impl Fn(usize) -> (usize, Range<Piece>),
) -> (Vec<usize>, Vec<usize>) {
    let busy: Vec<_> = (0..home.coming.len())
        .filter(|&i| !home.coming[i].quiet)
        .map(&bringing)
        .collect();
    // What matters most of all that is missing and that nobody is fetching.
    let uncovered = wishes
        .iter()
        .filter(|w| home.films[w.film].may_ask(w))
        .find(|w| {
            let held = home.films[w.film].held;
            next_run(held, &busy, w.film, w.pieces.clone(), w.pieces.end, 1).is_some()
        })
        .map(|w| w.why);
    let in_the_way = uncovered.is_some();
    let uncovered = uncovered.is_some_and(|why| why <= Why::Landing);
    let (mut stop, mut ending) = (Vec::new(), Vec::new());
    for (i, why) in now_for.iter().enumerate() {
        let (film, pieces) = bringing(i);
        let film = home.films.get(film);
        let next = film.and_then(|f| f.held.next_missing(pieces.clone()));
        let (Some(film), Some(next)) = (film, next) else {
            stop.push(i);
            continue;
        };
        let wanted = match why {
            Some(why) => !uncovered || *why <= Why::Landing,
            None => !in_the_way && !film.readers.is_empty(),
        };
        let soon = pieces.end - next <= home.meanwhile && !home.coming[i].quiet;
        if !wanted && soon {
            ending.push(i);
        } else if !wanted {
            stop.push(i);
        }
    }
    (stop, ending)
}

/// Finds pieces worth less than this wish, or `None` if there aren't enough. Watched parts go
/// first, then the far end of the film, then pictures. What is about to be watched never goes.
/// `beyond`: where the bite that needs the room ends. Nothing nearer goes for it.
fn spare(
    home: &Home,
    wish: &Wish,
    beyond: Piece,
    needed: usize,
    already: &[(usize, Piece)],
) -> Option<Vec<(usize, Piece)>> {
    let mut watched = Vec::new();
    let mut far = Vec::new();
    let mut pictures = Vec::new();
    let mut near = Vec::new();
    for (n, film) in home.films.iter().enumerate().filter(|(_, f)| !f.kept) {
        let map = film.map;
        let mut gone = Held::none(map.pieces());
        for (_, piece) in already.iter().filter(|(film, _)| *film == n) {
            gone.add(*piece);
        }
        // What stays, or goes already.
        let mut keep = gone.clone();
        for pieces in film.landing {
            keep.add_all(pieces.clone());
        }
        keep.add_all(0..HEAD);
        keep.add_all(map.pieces().saturating_sub(TAIL)..map.pieces());
        let mut first = map.pieces();
        for r in film.readers {
            if let Some(p) = r.asked {
                keep.add_all(p..p + map.picture());
            }
            let Some(at) = r.at else { continue };
            let behind = match r.who {
                Who::Copying => map.ahead(at, 0.0).start,
                _ => map.behind(at, KEEP_BEHIND + r.lead).start,
            };
            first = first.min(behind);
            keep.add_all(behind..map.ahead(at, RESERVE).end);
        }
        if wish.why == Why::Rest && wish.film != n {
            continue;
        }
        let enough = needed.max(DROP_AT_ONCE);
        let not_plain = [&keep, map.preview_pieces()];
        let before = film.loose.held_but(0..first, &not_plain);
        watched.extend(before.take(enough).map(|p| (n, p)));
        if wish.why == Why::Rest {
            // The start of the film doesn't push out more of the start of the film.
            if wish.pieces.start < first {
                return None;
            }
            continue;
        }
        let after = film.loose.held_but(first..map.pieces(), &not_plain).rev();
        far.extend(after.take(enough).map(|p| (n, p)));
        if wish.why <= Why::Reserve {
            let worth_less = |p: &Piece| {
                map.is_preview(*p) && (wish.why < Why::RoughPictures || !map.is_rough(*p))
            };
            let but = [&keep];
            let shown = film.loose.held_but(0..map.pieces(), &but).rev();
            let shown = shown.filter(worth_less);
            pictures.extend(shown.take(enough).map(|p| (n, p)));
        }
        if wish.why.is_urgent() && n == wish.film {
            // With hardly any room, even a little back and further on have to go, and the
            // film's own start: whoever waits must never wait for room.
            let here = wish.pieces.start;
            let but = [&gone];
            let before = film.loose.held_but(0..here, &but);
            let after = film.loose.held_but(beyond..map.pieces(), &but).rev();
            near.extend(before.chain(after).take(needed).map(|p| (n, p)));
        }
    }
    let mut least_first: Vec<(usize, Piece)> =
        watched.into_iter().chain(far).chain(pictures).collect();
    if least_first.len() < needed {
        near.retain(|p| !least_first.contains(p));
        least_first.extend(near);
    }
    let least_first = least_first.into_iter();
    let mut found: Vec<(usize, Piece)> = least_first.take(needed.max(DROP_AT_ONCE)).collect();
    if found.len() < needed {
        return None;
    }
    if wish.why >= Why::RoughPictures {
        // Only as much as this needs: the batch is for playing, which goes on needing more.
        found.truncate(needed);
    }
    Some(found)
}

/// What films too big to keep whole have too much of, by minutes of film and not by bytes: the
/// parts watched longest ago. A jump far ahead alone drops nothing, for the viewer may come back.
fn long_watched(home: &Home) -> Vec<(usize, Piece)> {
    let mut out = Vec::new();
    for (n, film) in home.films.iter().enumerate() {
        let map = film.map;
        let watched = film.readers.iter().any(|r| r.who == Who::Watching);
        if film.whole || film.kept || !map.has_index() || !watched {
            continue;
        }
        let share = (FAR_AHEAD + FAR_BEHIND) / map.seconds().max(1.0);
        let most = (map.pieces() as f64 * share) as usize;
        let over = (film.loose.count() as usize).saturating_sub(most);
        if over < DROP_AT_ONCE {
            continue;
        }
        let behind = |r: &Reader| Some(map.behind(r.at?, FAR_BEHIND + r.lead).start);
        let first = film.readers.iter().filter_map(behind).min().unwrap_or(0);
        let needed = |p: &Piece| {
            let asked = |r: &Reader| r.asked.is_some_and(|a| (a..a + map.picture()).contains(p));
            film.landing.iter().any(|l| l.contains(p)) || film.readers.iter().any(asked)
        };
        let old = film.loose.held_in(HEAD.min(first)..first);
        let old = old.filter(|p| !map.is_preview(*p) && !needed(p));
        out.extend(old.take(over).map(|p| (n, p)));
    }
    out
}

/// How many downloads may work at once for what is urgent: enough that, at the speed one
/// connection brings, together they keep up with what the films need.
fn fill(home: &Home, keep_up: f64) -> usize {
    if home.per_hand <= 0.0 {
        return home.fill;
    }
    let enough = (keep_up / home.per_hand).ceil() as usize;
    home.fill.max(enough.min(home.hands))
}

/// How fast every film being watched needs to arrive, together, until its reserve is full.
fn keep_up(home: &Home) -> f64 {
    let mut mbps = 0.0;
    for film in home.films {
        for r in film.readers {
            if let (Who::Watching, Some(at)) = (r.who, r.at) {
                if r.lead + in_hand_at(film, at) < NEARLY_FULL {
                    mbps += film.map.mbps(at, 60.0) * 1.25;
                }
            }
        }
    }
    mbps
}
