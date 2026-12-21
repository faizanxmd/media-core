//! How far the cache's sequential stream reads ahead of playback, sized from what was
//! measured on this file rather than one fixed amount.
//!
//! Three bounded signals feed it:
//!
//! - the film's byte rate: source bytes per second of *media time*, measured by each
//!   `core://` connection on its own (`FilmRateMeter`) from the packets it sends. Wall time
//!   says nothing here: a sender filling its buffer, a pause, another viewer or a seek all
//!   move bytes without the film moving. HTTP streams have no media time and never measure.
//! - how fast the stream brings bytes when it runs flat out (the network's throughput),
//! - recent under-runs: playback reading up to the stream and having to wait for it.
//!
//! The target is a number of seconds of film: few when the network is many times faster than
//! the film (a short buffer refills at once), more when it is barely faster, and more again
//! for a while after an under-run. It stays within the bounds the cache passes (the
//! configured read-ahead, and a cap that always wins), so a file with no measurements and no
//! under-runs behaves exactly as before.

use std::time::{Duration, Instant};

/// A film-rate sample needs at least this much media time between its ends.
const SAMPLE_MEDIA: i64 = 8_000_000;
/// More media time than this between two packets of one track is a jump (a gap, a skip),
/// not a sample.
const MEDIA_JUMP: i64 = 60_000_000;
/// Media time may step back this much within a track (reordered frames) without it being a
/// seek: the packet is skipped, the sample goes on.
const REORDER: i64 = 2_000_000;
/// No packet for this long (paused at the sender, idle, a stalled client): start afresh.
const IDLE: Duration = Duration::from_secs(30);
/// Film rates outside this are not playing (a jump within a track, a broken timestamp).
const MIN_FILM: u64 = 1 << 10;
const MAX_FILM: u64 = 64 << 20;
/// Under-runs remembered, and for how long.
const STALLS_KEPT: usize = 4;
const STALL_MEMORY: Duration = Duration::from_secs(300);
/// Two waits closer together than this are one under-run.
const STALL_GAP: Duration = Duration::from_secs(2);

/// Seconds of film to hold ahead, by how many times faster the network is than the film.
fn seconds_for(headroom: f64) -> f64 {
    if headroom >= 3.0 {
        20.0
    } else if headroom >= 1.5 {
        40.0
    } else {
        60.0
    }
}

/// One connection's measure of its film's byte rate: source bytes over media time between
/// two packets of one track, at least `SAMPLE_MEDIA` apart. Only this connection's packets
/// go in, so viewers are never mixed. One track keeps the container's interleaving (audio a
/// little ahead of video, say) out of the sample; the bytes between the two packets still
/// count every track, which is what the film costs to stream. Seeks, idle spells, steps back
/// and jumps restart it.
///
/// Feed it one steady track (the picture, or the sound when there is none), never sparse
/// text: the first packet anchors the sample and packets of other tracks are passed over, so
/// a subtitle arriving first would leave every later packet unmeasured until a reset.
#[derive(Debug, Clone, Default)]
pub struct FilmRateMeter {
    /// The sample's start: (track, source offset, media time in µs).
    anchor: Option<(u32, u64, i64)>,
    last_seen: Option<Instant>,
}

impl FilmRateMeter {
    pub fn new() -> FilmRateMeter {
        FilmRateMeter::default()
    }

    /// Forget the sample under way (a seek, a new start).
    pub fn reset(&mut self) {
        self.anchor = None;
        self.last_seen = None;
    }

    /// A packet of `track` from source offset `pos` at media time `pts_us` went out at `now`.
    /// Returns a measured film rate (bytes per second of film) when a sample completes.
    pub fn packet(&mut self, track: u32, pos: u64, pts_us: i64, now: Instant) -> Option<u64> {
        let idle = self
            .last_seen
            .is_some_and(|t| now.saturating_duration_since(t) > IDLE);
        self.last_seen = Some(now);
        if idle {
            self.anchor = None;
        }
        let Some((tr, p0, t0)) = self.anchor else {
            self.anchor = Some((track, pos, pts_us));
            return None;
        };
        if track != tr {
            return None;
        }
        // Extreme timestamps (broken, or `i64::MIN` for "none") must not overflow.
        let dt = pts_us.checked_sub(t0).unwrap_or(i64::MAX);
        if pos < p0 || !(-REORDER..=MEDIA_JUMP).contains(&dt) {
            // Back in the file, far back or far on in time: not the film playing on.
            self.anchor = Some((track, pos, pts_us));
            return None;
        }
        if dt < SAMPLE_MEDIA {
            return None;
        }
        self.anchor = Some((track, pos, pts_us));
        let rate = (pos - p0) as f64 * 1e6 / dt as f64;
        let rate = rate as u64;
        (MIN_FILM..=MAX_FILM).contains(&rate).then_some(rate)
    }
}

#[derive(Debug, Clone)]
pub(super) struct ReadAheadTuner {
    /// Smoothed bytes of film per second of media time; 0 until measured.
    consume: u64,
    /// Recent under-runs, oldest first.
    stalls: [Option<Instant>; STALLS_KEPT],
}

impl ReadAheadTuner {
    pub(super) fn new() -> ReadAheadTuner {
        ReadAheadTuner {
            consume: 0,
            stalls: [None; STALLS_KEPT],
        }
    }

    /// Bytes of film per second, as measured (0: not yet).
    pub(super) fn consume_rate(&self) -> u64 {
        self.consume
    }

    /// A connection measured the film at `rate` bytes per second of media time (see
    /// `FilmRateMeter`). Out-of-range rates are ignored. True when the estimate changed.
    pub(super) fn on_film_rate(&mut self, rate: u64) -> bool {
        if !(MIN_FILM..=MAX_FILM).contains(&rate) {
            return false;
        }
        let old = self.consume;
        self.consume = if old == 0 { rate } else { (old * 3 + rate) / 4 };
        self.consume != old
    }

    /// Playback had to wait for the stream mid-run. True when it counts as a new under-run.
    pub(super) fn on_stall(&mut self, now: Instant) -> bool {
        let last = self.stalls.iter().flatten().max().copied();
        if last.is_some_and(|l| now.saturating_duration_since(l) < STALL_GAP) {
            return false;
        }
        self.stalls.rotate_left(1);
        self.stalls[STALLS_KEPT - 1] = Some(now);
        true
    }

    pub(super) fn recent_stalls(&self, now: Instant) -> usize {
        self.stalls
            .iter()
            .flatten()
            .filter(|&&t| now.saturating_duration_since(t) < STALL_MEMORY)
            .count()
    }

    /// Bytes the stream should hold ahead of the reader: within `[base, cap]` (`cap` wins if
    /// smaller). `net` is the stream's measured throughput (0: not yet).
    pub(super) fn target(&self, base: u64, cap: u64, net: u64, now: Instant) -> u64 {
        let cap = cap.max(1);
        let base = base.min(cap);
        let boost = 1.5f64.powi(self.recent_stalls(now).min(2) as i32);
        let want = if self.consume == 0 {
            // No rate yet: only under-runs say anything.
            base as f64 * boost
        } else {
            let headroom = if net == 0 {
                2.0
            } else {
                net as f64 / self.consume as f64
            };
            self.consume as f64 * seconds_for(headroom) * boost
        };
        let want = if want.is_finite() { want as u64 } else { cap };
        want.max(base).min(cap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;

    fn played(t: &mut ReadAheadTuner, _t0: Instant, rate: u64, _secs: u64) {
        t.on_film_rate(rate);
    }

    /// An interleaved film at `rate` bytes per second of media time: video (track 1) and
    /// audio (track 2) every 40 ms, the audio muxed 300 ms ahead. All sent at `at`.
    fn film(
        m: &mut FilmRateMeter,
        rate: u64,
        from_us: i64,
        to_us: i64,
        base: u64,
        at: Instant,
    ) -> Vec<u64> {
        let mut out = Vec::new();
        let mut t = from_us;
        while t < to_us {
            let pos = base + (rate as i64 * (t - from_us) / 1_000_000) as u64;
            out.extend(m.packet(1, pos, t, at));
            out.extend(m.packet(2, pos + 1000, t + 300_000, at));
            t += 40_000;
        }
        out
    }

    #[test]
    fn the_film_rate_is_bytes_over_media_time_not_wall_time() {
        let mut m = FilmRateMeter::new();
        let now = Instant::now();
        // The sender's first burst: a minute of film sent in the same instant.
        let got = film(&mut m, 2 * MB, 0, 60_000_000, 0, now);
        assert!(!got.is_empty());
        for r in got {
            assert!(r.abs_diff(2 * MB) <= 2 * MB / 50, "{r}");
        }
    }

    #[test]
    fn pauses_seeks_and_jumps_are_not_samples() {
        let now = Instant::now();
        let mut m = FilmRateMeter::new();
        film(&mut m, MB, 0, 4_000_000, 0, now);
        // A pause of ten seconds of wall time: media time did not move, nor does the rate.
        let later = now + Duration::from_secs(10);
        let got = film(&mut m, MB, 4_000_000, 12_000_000, 4 * MB, later);
        assert!(got.iter().all(|r| r.abs_diff(MB) <= MB / 50), "{got:?}");
        // Idle past the limit: the sample restarts rather than span the gap.
        let idle = later + IDLE + Duration::from_secs(1);
        assert_eq!(m.packet(1, 13 * MB, 13_000_000, idle), None);
        assert_eq!(m.anchor, Some((1, 13 * MB, 13_000_000)));
        // Back in the file: a seek, restarts.
        assert_eq!(m.packet(1, MB, 30_000_000, idle), None);
        assert_eq!(m.anchor, Some((1, MB, 30_000_000)));
        // Far on in media time: a skip, restarts.
        assert_eq!(m.packet(1, 2 * MB, 200_000_000, idle), None);
        assert_eq!(m.anchor, Some((1, 2 * MB, 200_000_000)));
        // Far on in the file in a few seconds: not a film rate.
        assert_eq!(m.packet(1, 2 * MB + 4096 * MB, 210_000_000, idle), None);
        // A frame slightly earlier (reordered): skipped, the sample goes on.
        let a = m.anchor;
        assert_eq!(m.packet(1, 4100 * MB, 209_000_000, idle), None);
        assert_eq!(m.anchor, a);
        // A reset forgets everything.
        m.reset();
        assert_eq!(m.anchor, None);
    }

    #[test]
    fn extreme_timestamps_restart_the_sample_without_overflow() {
        let now = Instant::now();
        let mut m = FilmRateMeter::new();
        assert_eq!(m.packet(1, 0, i64::MIN, now), None);
        assert_eq!(m.packet(1, MB, i64::MAX, now), None);
        assert_eq!(m.anchor, Some((1, MB, i64::MAX)));
        assert_eq!(m.packet(1, 2 * MB, i64::MIN, now), None);
        assert_eq!(m.anchor, Some((1, 2 * MB, i64::MIN)));
        // And it measures again once the film plays on from a sane time.
        let got = film(&mut m, MB, 0, 20_000_000, 3 * MB, now);
        assert!(!got.is_empty());
        assert!(got.iter().all(|r| r.abs_diff(MB) <= MB / 50), "{got:?}");
    }

    #[test]
    fn each_viewer_measures_alone() {
        let now = Instant::now();
        let (mut a, mut b) = (FilmRateMeter::new(), FilmRateMeter::new());
        // Two viewers far apart in one film, packets alternating: each sees its own run.
        let mut got = Vec::new();
        let mut t = 0i64;
        while t < 20_000_000 {
            let pos = (3 * MB as i64 * t / 1_000_000) as u64;
            got.extend(a.packet(1, pos, t, now));
            got.extend(b.packet(1, 500 * MB + pos, 900_000_000 + t, now));
            t += 40_000;
        }
        assert!(got.len() >= 4);
        assert!(
            got.iter().all(|r| r.abs_diff(3 * MB) <= 3 * MB / 50),
            "{got:?}"
        );
    }

    #[test]
    fn unmeasured_keeps_the_configured_amount() {
        let t = ReadAheadTuner::new();
        let now = Instant::now();
        assert_eq!(t.target(24 * MB, 128 * MB, 50 * MB, now), 24 * MB);
        assert_eq!(t.target(24 * MB, 16 * MB, 0, now), 16 * MB);
    }

    #[test]
    fn film_rates_are_smoothed_and_bounded() {
        let mut t = ReadAheadTuner::new();
        assert!(t.on_film_rate(2 * MB));
        assert_eq!(t.consume_rate(), 2 * MB);
        assert!(t.on_film_rate(6 * MB));
        assert_eq!(t.consume_rate(), 3 * MB);
        // Nonsense rates are not taken.
        assert!(!t.on_film_rate(0));
        assert!(!t.on_film_rate(MAX_FILM + 1));
        assert_eq!(t.consume_rate(), 3 * MB);
    }

    #[test]
    fn the_cap_wins_over_the_configured_amount() {
        let mut t = ReadAheadTuner::new();
        let now = Instant::now();
        assert_eq!(t.target(64 * MB, 8 * MB, 0, now), 8 * MB);
        t.on_film_rate(MB);
        assert_eq!(t.target(64 * MB, 8 * MB, 40 * MB, now), 8 * MB);
        t.on_stall(now);
        assert_eq!(t.target(64 * MB, 8 * MB, 0, now), 8 * MB);
    }

    #[test]
    fn a_slow_network_holds_more_seconds_than_a_fast_one() {
        let mut t = ReadAheadTuner::new();
        let t0 = Instant::now();
        played(&mut t, t0, 2 * MB, 10);
        let now = t0 + Duration::from_secs(10);
        let fast = t.target(8 * MB, 256 * MB, 40 * MB, now);
        let tight = t.target(8 * MB, 256 * MB, 4 * MB, now);
        let short = t.target(8 * MB, 256 * MB, (5 * MB) / 2, now);
        assert_eq!(fast, 40 * MB);
        assert_eq!(tight, 80 * MB);
        assert_eq!(short, 120 * MB);
        // Never below the configured amount, never above the cap.
        assert_eq!(t.target(64 * MB, 256 * MB, 40 * MB, now), 64 * MB);
        assert_eq!(t.target(8 * MB, 50 * MB, 4 * MB, now), 50 * MB);
    }

    #[test]
    fn under_runs_raise_an_unmeasured_target_too() {
        let mut t = ReadAheadTuner::new();
        let now = Instant::now();
        assert!(t.on_stall(now));
        assert_eq!(t.target(8 * MB, 128 * MB, 0, now), 12 * MB);
        assert_eq!(t.target(8 * MB, 10 * MB, 0, now), 10 * MB);
    }

    #[test]
    fn under_runs_raise_the_target_for_a_while() {
        let mut t = ReadAheadTuner::new();
        let t0 = Instant::now();
        played(&mut t, t0, MB, 10);
        let now = t0 + Duration::from_secs(10);
        let before = t.target(4 * MB, 512 * MB, 40 * MB, now);
        assert!(t.on_stall(now));
        // The same wait seen twice is one under-run.
        assert!(!t.on_stall(now + Duration::from_millis(500)));
        let one = t.target(4 * MB, 512 * MB, 40 * MB, now);
        assert!(t.on_stall(now + Duration::from_secs(5)));
        assert!(t.on_stall(now + Duration::from_secs(10)));
        let later = now + Duration::from_secs(10);
        let many = t.target(4 * MB, 512 * MB, 40 * MB, later);
        assert_eq!(before, 20 * MB);
        assert_eq!(one, 30 * MB);
        // Counted up to two: bounded.
        assert_eq!(many, 45 * MB);
        // Forgotten after a while.
        let gone = later + STALL_MEMORY;
        assert_eq!(t.target(4 * MB, 512 * MB, 40 * MB, gone), before);
    }
}
