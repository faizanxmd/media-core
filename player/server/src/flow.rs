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
//!
//! Wi-Fi breaks the last rule's premise: under load its round trip swings from a few
//! milliseconds idle to tens (aggregation, contention, ACKs coming back in bursts), with no
//! queue of ours behind it. Twice bandwidth × the idle round trip then traps the window at
//! the floor while the link sits half idle. So the window is also at least 1.25 × bandwidth
//! × a high percentile (the 75th) of the round trips of the last two seconds. On a wired
//! link that term would feed on itself (a bigger window queues more, which lengthens the
//! round trip, which asks for a bigger window), so it may only reach a window that has
//! proved itself: when the window has been what holds the stream back for a few round trips
//! in a row, it is raised by a quarter for one round trip, and kept only if the delivery
//! rate rose by a tenth. On a link already full the rate can't rise and the probe is
//! dropped (and tried less and less often); on loaded Wi-Fi it does, and the window climbs
//! to what the path's round trips really need.

use coreplayer::stream::proto::WINDOW_FLOOR;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Bounds on one connection's window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// Where a connection starts, and the least it keeps: enough for a gigabit LAN's round
    /// trip and for loaded Wi-Fi's tens of milliseconds at the bit rates films need, little
    /// enough to drain in a fraction of a second on weak Wi-Fi.
    pub min: u64,
    pub max: u64,
}

impl Default for Window {
    fn default() -> Self {
        Window {
            min: 1 << 20,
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
/// Window ≥ this × bandwidth × the recent high-percentile round trip (`RTT_PCT`).
const JITTER_GAIN: f64 = 1.25;
/// Which percentile of the recent round trips is the path's loaded round trip.
const RTT_PCT: f64 = 0.75;
/// Round trips this recent count for the percentile…
const RTT_SPAN: Duration = Duration::from_secs(2);
/// …and at most this many of them.
const RTT_SAMPLES: usize = 256;
/// Window-limited round trips in a row before the first probe.
const PROBE_AFTER: u32 = 4;
/// After a probe that didn't pay, the wait doubles, up to this many round trips.
const PROBE_AFTER_MAX: u32 = 64;
/// A probe raises the window by this…
const PROBE_GAIN: f64 = 1.25;
/// …and is kept when the delivery rate rises by at least this.
const PROBE_RISE: f64 = 1.10;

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
    /// The round trips of the last `RTT_SPAN`, oldest first.
    rtts: VecDeque<(Instant, Duration)>,
    /// The largest window known to still raise the delivery rate: how far the round-trip
    /// percentile term may lift the window.
    proven: u64,
    round: Round,
    probe: Probe,
}

/// Round trips, counted the way BBR does: one ends when what was written as it began has
/// been acknowledged.
#[derive(Debug)]
struct Round {
    /// The byte count that ends this round.
    end: u64,
    started: Instant,
    acked_at_start: u64,
    /// Whether the window filled at some point in it (the sender had more to send).
    limited: bool,
}

/// The window-limited probe.
#[derive(Debug)]
struct Probe {
    /// Window-limited rounds in a row (outside a probe).
    limited_rounds: u32,
    /// The rates of those rounds, summed, to compare a probe against.
    rate_sum: f64,
    /// How many limited rounds in a row start a probe.
    after: u32,
    /// While probing: the raised window, the rate before it, and rounds left (the first
    /// round sends at the raised window, the second has it acknowledged and is measured).
    active: Option<(u64, f64, u32)>,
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
            rtts: VecDeque::new(),
            proven: bounds.min,
            round: Round {
                end: 0,
                started: now,
                acked_at_start: 0,
                limited: false,
            },
            probe: Probe {
                limited_rounds: 0,
                rate_sum: 0.0,
                after: PROBE_AFTER,
                active: None,
            },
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
        if self.in_flight() >= self.window {
            self.round.limited = true;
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
        let Some(m) = last else {
            self.end_round(now);
            return;
        };
        let rtt = now.saturating_duration_since(m.at);
        self.min_rtt = Some(self.min_rtt.map_or(rtt, |r| r.min(rtt)));
        self.add_rtt(rtt, now);
        let span = now.saturating_duration_since(m.acked_at);
        let idle_cap = self.min_rtt.map_or(Duration::from_millis(500), |r| {
            r.saturating_mul(8).max(Duration::from_millis(500))
        });
        if span > Duration::ZERO && span <= idle_cap {
            self.add_bw((received - m.acked) as f64 / span.as_secs_f64(), now);
        }
        self.end_round(now);
        self.resize();
    }

    /// The window from what has been measured: the larger of twice the bandwidth-delay
    /// product and the jitter term (as far as `proven` allows), raised while probing.
    fn resize(&mut self) {
        let (Some(rtt), Some(bw)) = (self.min_rtt, self.max_bw()) else {
            return;
        };
        let base = (GAIN * bw * rtt.as_secs_f64()) as u64;
        let jitter = self.rtt_pct().map_or(0, |p| {
            ((JITTER_GAIN * bw * p.as_secs_f64()) as u64).min(self.proven)
        });
        let mut want = base.max(jitter);
        if let Some((w, _, _)) = self.probe.active {
            want = want.max(w);
        }
        self.window = want.clamp(self.bounds.min, self.bounds.max);
    }

    /// Ends the round if what began it has been acknowledged, and runs the probe on it.
    fn end_round(&mut self, now: Instant) {
        if self.acked < self.round.end {
            return;
        }
        let took = now.saturating_duration_since(self.round.started);
        let rate = if took > Duration::ZERO {
            (self.acked - self.round.acked_at_start) as f64 / took.as_secs_f64()
        } else {
            0.0
        };
        let limited = self.round.limited;
        let first = self.round.end == 0;
        self.round = Round {
            end: self.sent.max(self.acked + 1),
            started: now,
            acked_at_start: self.acked,
            limited: self.in_flight() >= self.window,
        };
        // The first round (begun before anything was written) measures nothing.
        if first || took == Duration::ZERO || rate <= 0.0 {
            return;
        }
        let p = &mut self.probe;
        match p.active {
            Some((w, before, left)) => {
                if left > 1 {
                    p.active = Some((w, before, left - 1));
                    return;
                }
                p.active = None;
                p.limited_rounds = 0;
                p.rate_sum = 0.0;
                if rate >= before * PROBE_RISE {
                    // It paid: the jitter term may reach this far, and the next probe comes soon.
                    self.proven = self.proven.max(w).min(self.bounds.max);
                    p.after = PROBE_AFTER;
                } else {
                    // The link is full (or the sender stopped): try less and less often.
                    p.after = (p.after * 2).min(PROBE_AFTER_MAX);
                }
            }
            None if limited => {
                p.limited_rounds += 1;
                p.rate_sum += rate;
                if p.limited_rounds >= p.after && self.window < self.bounds.max {
                    let before = p.rate_sum / p.limited_rounds as f64;
                    let w = ((self.window as f64 * PROBE_GAIN) as u64).min(self.bounds.max);
                    p.active = Some((w, before, 2));
                    self.window = w;
                }
            }
            None => {
                // The sender ran dry, not the window: nothing to learn about the path.
                p.limited_rounds = 0;
                p.rate_sum = 0.0;
            }
        }
    }

    fn add_rtt(&mut self, rtt: Duration, now: Instant) {
        while self
            .rtts
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > RTT_SPAN)
        {
            self.rtts.pop_front();
        }
        if self.rtts.len() >= RTT_SAMPLES {
            self.rtts.pop_front();
        }
        self.rtts.push_back((now, rtt));
    }

    /// The `RTT_PCT` percentile of the recent round trips.
    fn rtt_pct(&self) -> Option<Duration> {
        if self.rtts.is_empty() {
            return None;
        }
        let mut v: Vec<Duration> = self.rtts.iter().map(|r| r.1).collect();
        let i = ((v.len() - 1) as f64 * RTT_PCT).round() as usize;
        Some(*v.select_nth_unstable(i).1)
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
        let rtt = rtt.as_secs_f64();
        simulate_path(bounds, rate, chunk, secs, |_, _| rtt)
    }

    /// `simulate` over a path whose round trip varies: `rtt(t, loaded)` is the round trip
    /// for an ACK sent at `t`, `loaded` saying whether the link carried anything in the last
    /// 10 ms. Data takes half the shortest round trip there; the rest is the ACK's way back
    /// (ACKs never overtake each other).
    fn simulate_path(
        bounds: Window,
        rate: f64,
        chunk: u64,
        secs: f64,
        mut rtt: impl FnMut(f64, bool) -> f64,
    ) -> (Flow, u64) {
        use coreplayer::stream::proto::ACK_EVERY;
        let t0 = Instant::now();
        let mut flow = Flow::new(bounds, t0);
        let one_way = rtt(0.0, false) / 2.0;
        // Bytes queued at the bottleneck: (end, time the last byte leaves it).
        let mut link_free = 0.0f64;
        let mut in_transit: VecDeque<(u64, f64)> = VecDeque::new();
        let mut acks: VecDeque<(u64, f64)> = VecDeque::new();
        let mut last_ack = 0.0f64;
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
                in_transit.push_back((flow.sent(), leave + one_way));
            }
            while in_transit.front().is_some_and(|p| p.1 <= t) {
                received = in_transit.pop_front().unwrap().0;
                if received - acked_sent >= ACK_EVERY {
                    acked_sent = received;
                    let loaded = link_free > t - 0.010;
                    let back = (rtt(t, loaded) - one_way).max(one_way);
                    last_ack = last_ack.max(t + back);
                    acks.push_back((received, last_ack));
                }
            }
            t += step;
        }
        (flow, received)
    }

    /// Loaded Wi-Fi: 3 ms round trip idle (and while the connection opens), 25–35 ms while it
    /// carries a film, whatever is queued.
    fn wifi() -> impl FnMut(f64, bool) -> f64 {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        move |t, loaded| {
            if t < 0.05 || !loaded {
                return 0.003;
            }
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            0.025 + 0.010 * (seed % 1000) as f64 / 1000.0
        }
    }

    /// The old 256 KiB floor, to test the sizing itself rather than the floor.
    fn low_floor() -> Window {
        Window {
            min: 256 * KB,
            max: 16 * MB,
        }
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
        let w = f.window();
        f.sent_bytes(w, now);
        assert!(!f.open());
        f.ack(w / 2, now);
        assert!(f.open());
        assert_eq!(f.in_flight(), w - w / 2);
        // An older total (reordered, or repeated) is ignored.
        f.ack(w / 4, now);
        assert_eq!(f.in_flight(), w - w / 2);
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
        let (f, got) = simulate(low_floor(), rate, Duration::from_millis(12), 32 * KB, 3.0);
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
        let (f, _) = simulate(low_floor(), rate, Duration::from_millis(12), 64 * KB, 40.0);
        let drain = f.window() as f64 / rate;
        assert!(drain < 0.1, "window {} after 40 s", f.window());
        let (rtt, _) = f.estimate();
        assert!(rtt.unwrap() < Duration::from_millis(40), "{rtt:?}");
        // Probes on a full link never pay, so the jitter term never gets room to grow.
        assert_eq!(f.proven, low_floor().min);
        // With the default floor the window just sits there.
        let (f, _) = simulate(
            Window::default(),
            rate,
            Duration::from_millis(12),
            64 * KB,
            40.0,
        );
        assert_eq!(f.window(), Window::default().min);
    }

    #[test]
    fn the_default_floor_is_a_mebibyte() {
        assert_eq!(Window::default().min, MB);
    }

    #[test]
    fn loaded_wifi_round_trips_do_not_trap_the_window_at_the_floor() {
        // 400 Mbit/s Wi-Fi: 3 ms idle, 25–35 ms loaded. At the floor, 1 MiB per ~30 ms is
        // only ~280 Mbit/s; the window has to climb past it to fill the link.
        let rate = 400e6 / 8.0;
        let secs = 6.0;
        let (f, got) = simulate_path(Window::default(), rate, 64 * KB, secs, wifi());
        // The idle round trip (~3 ms plus first-chunk serialization) is far below loaded Wi-Fi.
        assert!(
            f.estimate().0.unwrap() < Duration::from_millis(6),
            "{:?}",
            f.estimate().0
        );
        assert!(f.window() > MB, "window {} stuck at the floor", f.window());
        let mbit = got as f64 * 8.0 / secs / 1e6;
        assert!(mbit > 300.0, "only {mbit:.0} Mbit/s over a 400 Mbit/s link");
        // And it stays sane: a few times the loaded bandwidth-delay product at most.
        assert!(
            f.window() as f64 <= 3.0 * rate * 0.035,
            "window {}",
            f.window()
        );
    }

    #[test]
    fn loaded_wifi_sustains_80_mbit_even_from_the_old_floor() {
        // 100 Mbit/s Wi-Fi from a 256 KiB floor: 2 × bandwidth × 3 ms says 75 KB, and 256 KiB
        // per 30 ms is ~70 Mbit/s. The jitter term and the probes must lift it.
        let rate = 100e6 / 8.0;
        let secs = 6.0;
        let (f, got) = simulate_path(low_floor(), rate, 32 * KB, secs, wifi());
        assert!(f.window() > low_floor().min, "window {}", f.window());
        let mbit = got as f64 * 8.0 / secs / 1e6;
        assert!(mbit > 80.0, "only {mbit:.0} Mbit/s over a 100 Mbit/s link");
    }

    #[test]
    fn a_probe_that_pays_is_kept_and_one_that_does_not_is_dropped() {
        // Driven by hand: a 2 ms idle round trip that stretches to 20 ms under load, so
        // 2 × bw × min_rtt stays below the floor and only probes can lift the window.
        let t0 = Instant::now();
        let mut f = Flow::new(low_floor(), t0);
        let mut t = t0;
        // One small idle packet establishes min_rtt = 2 ms without filling the window.
        f.sent_bytes(16 * KB, t);
        t += Duration::from_millis(2);
        f.ack(f.sent(), t);
        assert_eq!(f.estimate().0, Some(Duration::from_millis(2)));

        let round = |f: &mut Flow, t: &mut Instant, rtt: Duration| {
            let w = f.window();
            f.sent_bytes(w, *t);
            *t += rtt;
            f.ack(f.sent(), *t);
        };
        for _ in 0..PROBE_AFTER {
            round(&mut f, &mut t, Duration::from_millis(20));
        }
        let probing = f.probe.active.expect("a probe after window-limited rounds");
        let raised = (low_floor().min as f64 * PROBE_GAIN) as u64;
        assert_eq!(probing.0, raised);
        assert_eq!(f.window(), raised);
        // Two rounds at the raised window, still 20 ms: delivery rate rose 25% -> kept.
        round(&mut f, &mut t, Duration::from_millis(20));
        round(&mut f, &mut t, Duration::from_millis(20));
        assert!(f.probe.active.is_none());
        assert_eq!(f.proven, raised);
        assert_eq!(f.window(), raised);
        assert_eq!(f.probe.after, PROBE_AFTER);

        // Next probe: now the link is full, so sending 1.25× takes 1.25× as long (25 ms)
        // and the delivery rate does not rise -> dropped and backed off.
        for _ in 0..PROBE_AFTER {
            round(&mut f, &mut t, Duration::from_millis(20));
        }
        let second = f.probe.active.expect("a second probe");
        assert_eq!(second.0, (raised as f64 * PROBE_GAIN) as u64);
        round(&mut f, &mut t, Duration::from_millis(25));
        round(&mut f, &mut t, Duration::from_millis(25));
        assert!(f.probe.active.is_none());
        assert_eq!(f.proven, raised);
        assert_eq!(f.window(), raised);
        assert_eq!(f.probe.after, PROBE_AFTER * 2);
    }

    #[test]
    fn the_window_never_leaves_its_bounds() {
        let b = Window {
            min: 200 * KB,
            max: 300 * KB,
        };
        let (f, _) = simulate(b, 100e6, Duration::from_millis(50), 16 * KB, 1.0);
        assert_eq!(f.window(), 300 * KB);
        // Long enough for an unproductive probe on a slow link to finish and drop back.
        let (f, _) = simulate(b, 1e6, Duration::from_millis(1), 16 * KB, 2.0);
        assert_eq!(f.window(), 200 * KB);
        assert_eq!(f.proven, 200 * KB);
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
