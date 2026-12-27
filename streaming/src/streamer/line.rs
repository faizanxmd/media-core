//! The home line: what we know of it, and how fast things have come lately.

use crate::manners::Manners;
use std::time::{Duration, Instant};

/// What is urgent holds up what can wait by this much at most, once it is done.
const OWED: Duration = Duration::from_secs(1);
/// The others at home using this much more or less is worth a line in the journal (Mbps).
pub(crate) const WORTH_TELLING: f64 = 10.0;

/// What we know of the home line.
pub(crate) struct Line {
    pub manners: Manners,
    /// The least polite downloading may slow to now (Mbps), for the films to keep up.
    pub keep_up: f64,
    /// When what can wait may next take from the line.
    pub polite_from: Instant,
    /// How long a reply usually takes, in seconds, and how fast one connection is, in Mbps.
    pub reply: f64,
    pub per_hand: f64,
    /// How long a new connection takes until its first reply, in seconds.
    pub hello: f64,
    pub meter: Meter,
    /// Film bytes since the house opened.
    pub brought: u64,
    /// What the router said last, what we had brought by then, and when.
    pub(super) router: Option<(u32, u64, Instant)>,
    /// What the others used when a journal last said so.
    pub(super) others_told: f64,
    /// The limit a journal last gave because replies got slower.
    pub limit_told: f64,
    /// How many downloads at once for what is urgent, as a journal last said.
    pub fill_told: usize,
}

impl Line {
    /// Counts `bytes` that came, and says how long something that can wait has to wait before it
    /// takes more. What is urgent doesn't wait, but it leaves less of the line for the rest.
    pub fn turn(&mut self, clock: f64, bytes: usize) -> Duration {
        let mbps = self.manners.limit(clock, self.keep_up);
        let took = Duration::from_secs_f64(bytes as f64 * 8.0 / 1e6 / mbps);
        let now = Instant::now();
        self.polite_from = (self.polite_from.max(now) + took).min(now + OWED);
        self.polite_from - now
    }
}

/// Bytes over about the last second.
pub(crate) struct Meter {
    since: Instant,
    bytes: u64,
    rate: f64,
}

impl Meter {
    pub(super) fn new() -> Meter {
        Meter {
            since: Instant::now(),
            bytes: 0,
            rate: 0.0,
        }
    }

    pub fn add(&mut self, bytes: usize) {
        let secs = self.since.elapsed().as_secs_f64();
        if secs > 0.5 {
            // After a pause this counts from when bytes came again.
            self.rate = if secs > 3.0 {
                0.0
            } else {
                self.bytes as f64 / secs
            };
            self.since = Instant::now();
            self.bytes = 0;
        }
        self.bytes += bytes as u64;
    }

    /// Bytes a second.
    pub fn rate(&self) -> f64 {
        let old = self.since.elapsed().as_secs_f64() > 3.0;
        if old {
            0.0
        } else {
            self.rate
        }
    }
}
