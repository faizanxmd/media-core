//! How much one connection may have in flight (`core-stream` flow control, see
//! `coreplayer::stream::proto`).
//!
//! Enough must be in flight to keep the network busy, and no more: everything in flight when
//! the player seeks has to drain before the answer gets through. The right amount is the
//! path's bandwidth-delay product, and the connection measures both halves as it goes, the
//! way BBR does for TCP: every written packet is remembered with when it went and how much
//! had been acknowledged by then, so its ACK gives one round-trip time (the smallest is the
//! path's own, without queueing) and one delivery rate (the largest seen lately is the
//! bottleneck's). The window is twice their product, kept between the configured bounds.
//! When the window is what holds the stream back, the rate measured is the window per round
//! trip, so the window doubles each round trip until the network is the limit.
//!
//! The smallest round trip is kept for the whole connection. A window of twice the
//! bandwidth-delay product keeps one product queued at the bottleneck, so while the network
//! is busy every round trip measured is about twice the path's: forgetting the old minimum
//! would take that as the path's own, double the window, double the queue, and so on (BBR
//! drains the pipe every ten seconds to measure again; a film's connection starts empty, and
//! a reconnect measures again).

use coreplayer::stream::proto::WINDOW_FLOOR;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Bounds on one connection's window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// Where a connection starts, and the least it keeps: enough for a gigabit LAN's round
    /// trip, little enough to drain in tens of milliseconds on weak Wi-Fi.
    pub min: u64,
    pub max: u64,
}

impl Default for Window {
    fn default() -> Self {
        Window {
            min: 256 << 10,
            max: 16 << 20,
        }
    }
}

impl Window {
    /// The bounds made sane: never under the protocol's floor, `max` at least `min`.
    pub fn sane(self) -> Window {
        let min = self.min.max(WINDOW_FLOOR);
        Window {
            min,
            max: self.max.max(min),
        }
    }
}

/// Window = this × bandwidth × round trip: one for the path, one for slack (ACKs come in
/// steps, Wi-Fi delivers in bursts).
const GAIN: f64 = 2.0;
/// The bottleneck rate is the largest delivery rate of this long…
const BW_SPAN: Duration = Duration::from_secs(2);
/// …kept in this many slots of it, so the filter stays small however often ACKs come.
const BW_SLOTS: usize = 8;
/// Packets remembered for measuring, at most; past that, later ones aren't measured.
const MARKS: usize = 8192;

/// A written frame: where it ends in the byte count, when it went, and what had been
/// acknowledged by then (and when).
#[derive(Clone, Copy, Debug)]
struct Mark {
    end: u64,
    at: Instant,
    acked: u64,
    acked_at: Instant,
}

/// One connection's flow control.
#[derive(Debug)]
pub struct Flow {
    bounds: Window,
    window: u64,
    sent: u64,
    acked: u64,
    acked_at: Instant,
    marks: VecDeque<Mark>,
    min_rtt: Option<Duration>,
    /// Largest delivery rate (bytes/s) per slot of `BW_SPAN / BW_SLOTS`, with the slot's start.
    bw: VecDeque<(Instant, f64)>,
}

impl Flow {
    pub fn new(bounds: Window, now: Instant) -> Flow {
        let bounds = bounds.sane();
        Flow {
            bounds,
            window: bounds.min,
            sent: 0,
            acked: 0,
            acked_at: now,
            marks: VecDeque::new(),
            min_rtt: None,
            bw: VecDeque::new(),
        }
    }

    /// May another packet go now?
    pub fn open(&self) -> bool {
        self.in_flight() < self.window
    }

    /// Written but not yet acknowledged.
    pub fn in_flight(&self) -> u64 {
        self.sent - self.acked
    }

    pub fn window(&self) -> u64 {
        self.window
    }

    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// The path's round trip and bottleneck rate as measured so far.
    pub fn estimate(&self) -> (Option<Duration>, Option<f64>) {
        (self.min_rtt, self.max_bw())
    }

    /// `n` more bytes written.
    pub fn sent_bytes(&mut self, n: u64, now: Instant) {
        self.sent += n;
        if self.marks.len() < MARKS {
            self.marks.push_back(Mark {
                end: self.sent,
                at: now,
                acked: self.acked,
                acked_at: self.acked_at,
            });
        }
    }

    /// The client has received `received` bytes in all, as of `now`.
    pub fn ack(&mut self, received: u64, now: Instant) {
        // A client can't have more than was written; an old total changes nothing.
        let received = received.min(self.sent);
        if received <= self.acked {
            return;
        }
        let mut last = None;
        while self.marks.front().is_some_and(|m| m.end <= received) {
            last = self.marks.pop_front();
        }
        self.acked = received;
        self.acked_at = now;
        let Some(m) = last else { return };
        let rtt = now.saturating_duration_since(m.at);
        self.min_rtt = Some(self.min_rtt.map_or(rtt, |r| r.min(rtt)));
        let span = now.saturating_duration_since(m.acked_at);
        let idle_cap = self.min_rtt.map_or(Duration::from_millis(500), |r| {
            r.saturating_mul(8).max(Duration::from_millis(500))
        });
        if span > Duration::ZERO && span <= idle_cap {
            self.add_bw((received - m.acked) as f64 / span.as_secs_f64(), now);
        }
        if let (Some(rtt), Some(bw)) = (self.min_rtt, self.max_bw()) {
            let want = (GAIN * bw * rtt.as_secs_f64()) as u64;
            self.window = want.clamp(self.bounds.min, self.bounds.max);
        }
    }

    fn add_bw(&mut self, rate: f64, now: Instant) {
        let slot = BW_SPAN / BW_SLOTS as u32;
        while self
            .bw
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > BW_SPAN)
        {
            self.bw.pop_front();
        }
        match self.bw.back_mut() {
            Some((at, best)) if now.saturating_duration_since(*at) < slot => {
                *best = best.max(rate);
            }
            _ => {
                self.bw.push_back((now, rate));
                if self.bw.len() > BW_SLOTS + 1 {
                    self.bw.pop_front();
                }
            }
        }
    }

    fn max_bw(&self) -> Option<f64> {
        self.bw.iter().map(|b| b.1).reduce(f64::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KB: u64 = 1 << 10;
    const MB: u64 = 1 << 20;

    /// A path of `rate` bytes/s and `rtt` round trip, as a list of when each byte arrives:
    /// the sender writes whenever the window allows, in `chunk`s; the client ACKs every
    /// `ACK_EVERY`. Returns the flow after `secs` of simulated time, and what was delivered.
    fn simulate(bounds: Window, rate: f64, rtt: Duration, chunk: u64, secs: f64) -> (Flow, u64) {
        use coreplayer::stream::proto::ACK_EVERY;
        let t0 = Instant::now();
        let mut flow = Flow::new(bounds, t0);
        // Bytes queued at the bottleneck: (end, time the last byte leaves it).
        let mut link_free = 0.0f64;
        let mut in_transit: VecDeque<(u64, f64)> = VecDeque::new();
        let mut acks: VecDeque<(u64, f64)> = VecDeque::new();
        let mut received = 0u64;
        let mut acked_sent = 0u64;
        let step = 0.0002;
        let mut t = 0.0f64;
        let at = |t: f64| t0 + Duration::from_secs_f64(t);
        while t < secs {
            while acks.front().is_some_and(|a| a.1 <= t) {
                let (n, _) = acks.pop_front().unwrap();
                flow.ack(n, at(t));
            }
            while flow.open() {
                let leave = link_free.max(t) + chunk as f64 / rate;
                link_free = leave;
                flow.sent_bytes(chunk, at(t));
                in_transit.push_back((flow.sent(), leave + rtt.as_secs_f64() / 2.0));
            }
            while in_transit.front().is_some_and(|p| p.1 <= t) {
                received = in_transit.pop_front().unwrap().0;
                if received - acked_sent >= ACK_EVERY {
                    acked_sent = received;
                    acks.push_back((received, t + rtt.as_secs_f64() / 2.0));
                }
            }
            t += step;
        }
        (flow, received)
    }

    #[test]
    fn starts_at_the_minimum_and_never_under_the_floor() {
        let now = Instant::now();
        let f = Flow::new(Window::default(), now);
        assert_eq!(f.window(), Window::default().min);
        assert!(f.open());
        let tiny = Window { min: 1, max: 2 }.sane();
        assert_eq!(tiny.min, WINDOW_FLOOR);
        assert_eq!(tiny.max, WINDOW_FLOOR);
        assert_eq!(Flow::new(tiny, now).window(), WINDOW_FLOOR);
    }

    #[test]
    fn closes_at_the_window_and_one_packet_may_go_over() {
        let now = Instant::now();
        let mut f = Flow::new(Window::default(), now);
        let w = f.window();
        f.sent_bytes(w - 1, now);
        assert!(f.open(), "one byte of room is room for a packet");
        f.sent_bytes(600 * KB, now); // a 4K keyframe bigger than the window
        assert!(!f.open());
        assert_eq!(f.in_flight(), w - 1 + 600 * KB);
    }

    #[test]
    fn acks_reopen_it_and_stale_or_bogus_ones_change_nothing() {
        let now = Instant::now();
        let mut f = Flow::new(Window::default(), now);
        f.sent_bytes(400 * KB, now);
        assert!(!f.open());
        f.ack(200 * KB, now);
        assert!(f.open());
        assert_eq!(f.in_flight(), 200 * KB);
        // An older total (reordered, or repeated) is ignored.
        f.ack(100 * KB, now);
        assert_eq!(f.in_flight(), 200 * KB);
        // A client claiming more than was written gets no credit for it.
        f.ack(10 * MB, now);
        assert_eq!(f.in_flight(), 0);
        f.sent_bytes(KB, now);
        assert_eq!(f.in_flight(), KB);
    }

    #[test]
    fn measures_round_trip_and_rate() {
        let t0 = Instant::now();
        let mut f = Flow::new(Window::default(), t0);
        // 100 KB written at once, acknowledged 10 ms later: 10 MB/s over a 10 ms trip.
        f.sent_bytes(100_000, t0);
        f.ack(100_000, t0 + Duration::from_millis(10));
        let (rtt, bw) = f.estimate();
        assert_eq!(rtt, Some(Duration::from_millis(10)));
        assert!((bw.unwrap() - 10_000_000.0).abs() < 1.0, "{bw:?}");
        // The window stays at the minimum: 2 × 10 MB/s × 10 ms is under it.
        assert_eq!(f.window(), Window::default().min);
    }

    #[test]
    fn a_fast_far_path_grows_the_window_to_its_bandwidth_delay_product() {
        // 400 Mbit/s over 40 ms: a BDP of 2 MB.
        let bdp = 50e6 * 0.040;
        let (f, got) = simulate(
            Window::default(),
            50e6,
            Duration::from_millis(40),
            64 * KB,
            3.0,
        );
        let w = f.window() as f64;
        assert!(
            w >= 1.5 * bdp && w <= 3.0 * bdp,
            "window {w} for a BDP of {bdp}"
        );
        // And the link stayed busy: most of 3 s × 50 MB/s arrived.
        assert!(got as f64 > 0.8 * 3.0 * 50e6, "{got}");
    }

    #[test]
    fn a_slow_near_path_keeps_little_in_flight() {
        // 50 Mbit/s over 12 ms: what's in flight at a seek drains in tens of milliseconds.
        let rate = 50e6 / 8.0;
        let (f, got) = simulate(
            Window::default(),
            rate,
            Duration::from_millis(12),
            32 * KB,
            3.0,
        );
        let drain = f.window() as f64 / rate;
        assert!(
            drain < 0.1,
            "a seek would wait {drain:.3} s behind the window"
        );
        assert!(got as f64 > 0.9 * 3.0 * rate, "link underused: {got}");
    }

    #[test]
    fn a_busy_link_does_not_talk_the_window_up() {
        // Minutes of a saturated 50 Mbit/s, 12 ms path: the standing queue the window keeps
        // must not be mistaken for a longer path, or the window grows without end.
        let rate = 50e6 / 8.0;
        let (f, _) = simulate(
            Window::default(),
            rate,
            Duration::from_millis(12),
            64 * KB,
            40.0,
        );
        let drain = f.window() as f64 / rate;
        assert!(drain < 0.1, "window {} after 40 s", f.window());
        let (rtt, _) = f.estimate();
        assert!(rtt.unwrap() < Duration::from_millis(40), "{rtt:?}");
    }

    #[test]
    fn the_window_never_leaves_its_bounds() {
        let b = Window {
            min: 200 * KB,
            max: 300 * KB,
        };
        let (f, _) = simulate(b, 100e6, Duration::from_millis(50), 16 * KB, 1.0);
        assert_eq!(f.window(), 300 * KB);
        let (f, _) = simulate(b, 1e6, Duration::from_millis(1), 16 * KB, 1.0);
        assert_eq!(f.window(), 200 * KB);
    }

    #[test]
    fn marks_stay_bounded() {
        let now = Instant::now();
        let mut f = Flow::new(Window::default(), now);
        for _ in 0..(MARKS + 100) {
            f.sent_bytes(1, now);
        }
        assert_eq!(f.marks.len(), MARKS);
        f.ack(f.sent(), now + Duration::from_millis(5));
        assert!(f.marks.is_empty());
        assert_eq!(f.in_flight(), 0);
    }
}
