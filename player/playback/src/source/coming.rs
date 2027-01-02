//! How fast a film comes, how heavy it is further on, and so how much of it must be in hand
//! before playing starts. A scene can need more than the network brings: then what is missing
//! has to be here already when it begins, or the picture stops in the middle of it.

use shared::time::Us;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The speed is taken over stretches this long.
const STRETCH: Duration = Duration::from_millis(500);
/// A stretch this long had nothing coming at all: that says nothing about the speed.
const SILENCE: Duration = Duration::from_secs(2);
/// The player is full when it takes nothing for this long. Handing over a packet is far quicker.
const FULL: Duration = Duration::from_millis(10);
/// After that, what the network had piled up meanwhile comes at once.
const PILED_UP: Duration = Duration::from_secs(1);
/// Coming from a new place begins slowly: that isn't what the network can do.
const WARMS_UP: Duration = Duration::from_millis(500);
/// Nothing is said before it was watched for this many seconds.
const SURE: f64 = 2.0;
/// What counts is the last this many stretches of coming at full speed.
const REMEMBER: usize = 12;
/// Of those the slowest third and the fastest sixth don't count. A second or two of hardly
/// anything is a hiccup, and what piled up in it then comes at once: neither is the network's
/// speed. What stays slow soon fills the rest, and counts.
const HICCUPS: usize = 3;
const BURSTS: usize = 6;

/// How far ahead heavy scenes count.
const LOOK_AHEAD: f64 = 120.0;
/// A film is too heavy when this many seconds of it, together, are.
const A_WHILE: f64 = 60.0;
/// The network won't always be as fast as it was.
const SAFE: f64 = 0.95;
/// In hand on top of what is needed.
const SPARE: f64 = 1.0;
/// Nobody waits longer than about this for it. A film that is too heavy for the network
/// altogether stops now and then whatever we do.
const LONGEST_WAIT: f64 = 10.0;
/// Which part of the file is sent shows after this many bytes of it.
const ENOUGH_TO_TELL: u64 = 16 << 20;

/// How fast bytes come while nothing on this side holds them up.
struct Speed {
    /// Full speed since then; None while nothing is supposed to come.
    since: Option<Instant>,
    bytes: u64,
    /// Bytes a second in each of the last stretches, and how many seconds were watched in all.
    seen: VecDeque<f64>,
    watched: f64,
}

impl Speed {
    fn came(&mut self, bytes: usize, now: Instant) {
        let Some(since) = self.since.filter(|since| now > *since) else {
            return;
        };
        self.bytes += bytes as u64;
        let took = now - since;
        if took < STRETCH {
            return;
        }
        if took < SILENCE {
            let secs = took.as_secs_f64();
            if self.seen.len() == REMEMBER {
                self.seen.pop_front();
            }
            self.seen.push_back(self.bytes as f64 / secs);
            self.watched += secs;
        }
        self.from(Some(now));
    }

    fn from(&mut self, since: Option<Instant>) {
        self.since = since;
        self.bytes = 0;
    }

    fn known(&self) -> Option<f64> {
        if self.watched < SURE {
            return None;
        }
        let mut seen: Vec<f64> = self.seen.iter().copied().collect();
        seen.sort_by(f64::total_cmp);
        let counts = &seen[seen.len() / HICCUPS..seen.len() - seen.len() / BURSTS];
        Some(counts.iter().sum::<f64>() / counts.len() as f64)
    }
}

/// Which second of the film (first) has how many bytes of the file before it (second): at every
/// keyframe, and at the end. Between two the film is taken to be even.
struct Weight(Vec<(f64, f64)>);

impl Weight {
    fn new(keyframes: &[Us], bytes: &[u32], length: Option<Us>) -> Option<Weight> {
        let last = keyframes.last()?.secs_f64();
        if keyframes.len() != bytes.len() {
            return None;
        }
        let mut before = 0.0;
        let mut places = Vec::with_capacity(bytes.len() + 1);
        for (at, bytes) in keyframes.iter().zip(bytes) {
            places.push((at.secs_f64(), before));
            before += f64::from(*bytes);
        }
        let end = length.map_or(last, Us::secs_f64).max(last + 0.001);
        places.push((end, before));
        Some(Weight(places))
    }

    fn bytes_before(&self, second: f64) -> f64 {
        let next = self.0.partition_point(|p| p.0 <= second);
        let (a, b) = self.around(next);
        a.1 + (b.1 - a.1) * part(a.0, b.0, second)
    }

    fn second_at(&self, bytes: f64) -> f64 {
        let next = self.0.partition_point(|p| p.1 <= bytes);
        let (a, b) = self.around(next);
        a.0 + (b.0 - a.0) * part(a.1, b.1, bytes)
    }

    fn around(&self, next: usize) -> ((f64, f64), (f64, f64)) {
        let next = next.clamp(1, self.0.len() - 1);
        (self.0[next - 1], self.0[next])
    }
}

/// How far `x` is from `a` to `b`, from 0 to 1.
fn part(a: f64, b: f64, x: f64) -> f64 {
    if b <= a {
        return 0.0;
    }
    ((x - a) / (b - a)).clamp(0.0, 1.0)
}

/// Not every track of the file is sent, and sound may be sent decoded.
#[derive(Default)]
struct Share {
    /// Where in the file the packets counted so far lie, and their bytes.
    last: Option<u64>,
    passed: u64,
    sent: u64,
}

impl Share {
    fn sent(&mut self, pos: u64, bytes: usize) {
        if let Some(last) = self.last {
            self.passed += pos.saturating_sub(last);
            self.sent += bytes as u64;
        }
        self.last = Some(pos);
    }

    /// Of every byte of the file, this much comes.
    fn known(&self) -> f64 {
        if self.passed < ENOUGH_TO_TELL {
            return 1.0;
        }
        (self.sent as f64 / self.passed as f64).clamp(0.2, 2.0)
    }
}

/// What is known of a film on its way here.
pub struct Coming {
    speed: Speed,
    weight: Option<Weight>,
    share: Share,
}

impl Default for Coming {
    fn default() -> Self {
        Coming {
            speed: Speed {
                since: None,
                bytes: 0,
                seen: VecDeque::new(),
                watched: 0.0,
            },
            weight: None,
            share: Share::default(),
        }
    }
}

impl Coming {
    pub fn weighs(&mut self, keyframes: &[Us], bytes: &[u32], length: Option<Us>) {
        self.weight = Weight::new(keyframes, bytes, length);
    }

    /// The film begins to come, from another place than before.
    pub fn starts(&mut self, now: Instant) {
        self.speed.from(Some(now + WARMS_UP));
        self.share.last = None;
    }

    /// Nothing more is supposed to come for now.
    pub fn stops(&mut self) {
        self.speed.from(None);
    }

    /// The player had no room for more from `since` until now.
    pub fn waited(&mut self, since: Instant, now: Instant) {
        if now - since >= FULL {
            self.speed.from(Some(now + PILED_UP));
        }
    }

    /// Other tracks are sent from now on.
    pub fn other_tracks(&mut self) {
        self.share = Share::default();
    }

    /// `bytes` came over the network.
    pub fn came(&mut self, bytes: usize, now: Instant) {
        self.speed.came(bytes, now);
    }

    /// A packet of `bytes` that lies at `pos` in the file, in the film's own order.
    pub fn packet(&mut self, pos: u64, bytes: usize) {
        self.share.sent(pos, bytes);
    }

    /// Bytes a second, when nothing here holds them up.
    pub fn speed(&self) -> Option<f64> {
        self.speed.known()
    }

    /// How much film must be in hand at `from` so that what comes meanwhile is enough for the
    /// rest: the most that the film ever gets ahead of the network. None: not known.
    pub fn reserve(&self, from: Us) -> Option<Us> {
        let weight = self.weight.as_ref()?;
        let from = from.secs_f64();
        // In bytes of the file.
        let speed = self.speed()? * SAFE / self.share.known();
        let here = weight.bytes_before(from);
        let missing = |&(second, bytes): &(f64, f64)| bytes - here - speed * (second - from);
        let ahead = weight.0.iter().filter(|p| p.0 > from);
        let most = ahead
            .take_while(|p| p.0 <= from + LOOK_AHEAD)
            .map(missing)
            .fold(0.0, f64::max);
        if most == 0.0 {
            return Some(Us::ZERO);
        }
        let until = weight.second_at(here + most.min(speed * LONGEST_WAIT));
        Some(Us::from_secs_f64(until - from + SPARE))
    }

    /// Not just a scene but the next minute needs more than the network brings: however much is
    /// in hand, the film stops now and then. False when that isn't known.
    pub fn too_heavy(&self, from: Us) -> bool {
        let (Some(weight), Some(speed)) = (&self.weight, self.speed()) else {
            return false;
        };
        let from = from.secs_f64();
        let needs = weight.bytes_before(from + A_WHILE) - weight.bytes_before(from);
        needs * self.share.known() > speed * A_WHILE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MBPS: f64 = 1e6 / 8.0;

    /// A film with a keyframe a second; `mbps` says what each second needs.
    fn film(speed: f64, mbps: impl Fn(u32) -> f64) -> Coming {
        let keyframes: Vec<Us> = (0..600).map(Us::from_secs).collect();
        let bytes: Vec<u32> = (0..600).map(|s| (mbps(s) * MBPS) as u32).collect();
        let mut coming = Coming::default();
        coming.weighs(&keyframes, &bytes, Some(Us::from_secs(600)));
        (coming.speed.seen, coming.speed.watched) = ([speed * MBPS].into(), 10.0);
        coming
    }

    /// Seconds the picture stands still when playing starts at `from` with `in_hand` seconds.
    fn stands_still(speed: f64, mbps: impl Fn(u32) -> f64, from: u32, in_hand: f64) -> f64 {
        let whole = in_hand as u32;
        let mut have: f64 = (from..from + whole).map(&mbps).sum();
        have += mbps(from + whole) * in_hand.fract();
        let mut still = 0.0;
        for second in from..from + 120 {
            have += speed;
            let short = mbps(second) - have;
            if short > 0.0 {
                still += short / speed;
                have = mbps(second);
            }
            have -= mbps(second);
        }
        still
    }

    #[test]
    fn a_light_film_starts_at_once() {
        assert_eq!(
            film(90.0, |_| 50.0).reserve(Us::from_secs(10)),
            Some(Us::ZERO)
        );
    }

    #[test]
    fn a_heavy_scene_is_waited_for_once_and_then_plays_through() {
        // Calm, then 40 seconds of more than the network brings.
        let mbps = |s: u32| if (30..70).contains(&s) { 100.0 } else { 60.0 };
        let need = film(90.0, mbps).reserve(Us::from_secs(30)).unwrap();
        assert!(need > Us::from_secs(5), "{need:?}");
        assert_eq!(stands_still(90.0, mbps, 30, need.secs_f64()), 0.0);
        // With the reserve of before it stopped.
        assert!(stands_still(90.0, mbps, 30, 2.5) > 1.0);
        // From further away the calm part brings most of it.
        let sooner = film(90.0, mbps).reserve(Us::ZERO).unwrap();
        assert!(sooner < need, "{sooner:?} {need:?}");
    }

    #[test]
    fn a_film_too_heavy_altogether_does_not_wait_for_ever() {
        let need = film(20.0, |_| 80.0).reserve(Us::ZERO).unwrap();
        // Twenty seconds at 20 Mbps are five seconds of this film.
        assert!(need <= Us::from_secs(6), "{need:?}");
    }

    #[test]
    fn nothing_is_said_without_a_speed_or_an_index() {
        let mut no_speed = film(90.0, |_| 50.0);
        no_speed.speed.watched = 1.0;
        assert_eq!(no_speed.reserve(Us::ZERO), None);
        let mut no_index = film(90.0, |_| 50.0);
        no_index.weighs(&[Us::ZERO, Us::from_secs(1)], &[], None);
        assert_eq!(no_index.reserve(Us::ZERO), None);
    }

    #[test]
    fn tracks_that_are_not_sent_do_not_count() {
        let mut coming = film(90.0, |_| 95.0);
        assert!(coming.reserve(Us::ZERO).unwrap() > Us::ZERO);
        // A quarter of the file is sound in other languages.
        for n in 0..40 {
            coming.packet(n << 20, 3 << 18);
        }
        assert_eq!(coming.reserve(Us::ZERO), Some(Us::ZERO));
    }

    #[test]
    fn a_film_is_too_heavy_when_more_than_a_scene_of_it_is() {
        assert!(film(60.0, |_| 75.0).too_heavy(Us::from_secs(30)));
        assert!(!film(90.0, |_| 75.0).too_heavy(Us::from_secs(30)));
        // Twenty seconds are got over by waiting once.
        let scene = |s| if (30..50).contains(&s) { 120.0 } else { 60.0 };
        assert!(!film(90.0, scene).too_heavy(Us::from_secs(30)));
        // The last moments, and a speed nobody knows yet.
        assert!(!film(60.0, |_| 75.0).too_heavy(Us::from_secs(590)));
        let mut no_speed = film(60.0, |_| 75.0);
        no_speed.speed.watched = 1.0;
        assert!(!no_speed.too_heavy(Us::ZERO));
    }

    /// What is known after each half second in `mbps`.
    fn seen(mbps: &[f64]) -> Vec<f64> {
        let begin = Instant::now();
        let mut coming = Coming::default();
        coming.starts(begin);
        let mut known = Vec::new();
        for (n, mbps) in mbps.iter().enumerate() {
            let at = begin + WARMS_UP + STRETCH * (n as u32 + 1);
            coming.came((mbps * MBPS / 2.0) as usize, at);
            known.push(coming.speed().unwrap_or(0.0) / MBPS);
        }
        known
    }

    #[test]
    fn a_hiccup_is_not_the_speed_but_a_slow_network_is() {
        // Two slow seconds at the start, as one evening on a TV: forgotten three seconds later.
        let known = seen(&[[19.0; 4].as_slice(), &[90.0; 8]].concat());
        assert!(known[9] > 75.0, "{known:?}");
        assert!(known[11] > 89.0, "{known:?}");
        // In the middle, and with what piled up coming at once after it: never noticed.
        let known = seen(&[[90.0; 12].as_slice(), &[5.0; 3], &[300.0], &[90.0; 8]].concat());
        assert!(
            known[3..].iter().all(|k| (89.0..91.0).contains(k)),
            "{known:?}"
        );
        // Slow for good: known within five seconds.
        let known = seen(&[[90.0; 12].as_slice(), &[40.0; 10]].concat());
        assert!(known[21] < 41.0, "{known:?}");
    }

    #[test]
    fn a_full_player_says_nothing_about_the_speed() {
        let begin = Instant::now();
        let at = |ms: u64| begin + Duration::from_millis(ms);
        let mut coming = Coming::default();
        coming.starts(begin);
        for n in 1..=40 {
            coming.came(1_000_000, at(n * 100));
            coming.waited(at(n * 100), at(n * 100 + 1));
        }
        let known = coming.speed().unwrap();
        assert!((known - 1e7).abs() < 1e5, "{known}");
        // Full: only as much comes as is played, and then what had piled up.
        for n in 41..=60 {
            coming.waited(at(n * 100 - 40), at(n * 100));
            coming.came(100_000, at(n * 100));
        }
        coming.came(9_000_000, at(6_100));
        assert_eq!(coming.speed(), Some(known));
        // Nor does a silence, or bytes that come after the film stopped.
        coming.starts(at(8_000));
        coming.came(1000, at(20_000));
        coming.stops();
        coming.came(1000, at(21_000));
        assert_eq!(coming.speed(), Some(known));
    }
}
