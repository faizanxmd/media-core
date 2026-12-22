//! Playback policies that run in shadow mode: each says what it would have done, and what
//! happened next is recorded beside it. None of them acts. They are switched on only once
//! real data shows they help.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long after a prediction the next episode may start and still count as a hit; also
/// how long an episode is remembered.
pub const WINDOW: Duration = Duration::from_secs(6 * 3600);
/// Most episodes (and predictions) remembered at once: the oldest go first.
const MAX_SEEN: usize = 512;

/// What the next-episode prefetch rule saw.
#[derive(Clone, Debug, PartialEq)]
pub enum PrefetchEvent {
    /// It would have started fetching the next episode now.
    Predicted,
    /// The predicted episode started, `lead` after the prediction.
    Hit { lead: Duration },
    /// The predicted episode didn't start within `WINDOW`.
    Miss,
    /// A profile went on to the next episode within `WINDOW` (predicted or not): what a
    /// perfect rule would have caught.
    Continued,
}

struct Seen {
    /// The episode after this one, if it is one.
    next: Option<String>,
    predicted: bool,
    touched: Instant,
}

/// Next-episode prefetch, in shadow mode. The rule: near the end of an episode (the last
/// two minutes, or the last 8%, whichever is longer) with a next episode in the library,
/// fetch the start of that episode. Keyed by profile and title id; nothing here is kept on
/// disk, only the events it returns (which carry no titles).
#[derive(Default)]
pub struct Prefetch {
    seen: HashMap<(String, String), Seen>,
    /// (profile, predicted episode) → when.
    pending: HashMap<(String, String), Instant>,
    /// profile → (the episode after the one it last watched, when).
    last_next: HashMap<String, (String, Instant)>,
}

/// Whether the rule fires at `pos_ms` of `dur_ms`.
pub fn near_end(pos_ms: i64, dur_ms: i64) -> bool {
    dur_ms > 0 && pos_ms >= 0 && dur_ms - pos_ms <= (dur_ms * 8 / 100).max(120_000)
}

impl Prefetch {
    /// A progress report. `next_of` names the episode after `id` (asked once per episode).
    pub fn report(
        &mut self,
        now: Instant,
        profile: &str,
        id: &str,
        pos_ms: i64,
        dur_ms: i64,
        next_of: impl FnOnce() -> Option<String>,
    ) -> Vec<PrefetchEvent> {
        let mut out = self.sweep(now);
        let key = (profile.to_string(), id.to_string());
        if !self.seen.contains_key(&key) {
            // A start: did the rule see it coming, and was it a continuation at all?
            if let Some(at) = self.pending.remove(&key) {
                out.push(PrefetchEvent::Hit {
                    lead: now.saturating_duration_since(at),
                });
            }
            if self
                .last_next
                .get(profile)
                .is_some_and(|(n, at)| n == id && now.saturating_duration_since(*at) <= WINDOW)
            {
                out.push(PrefetchEvent::Continued);
            }
            if self.seen.len() >= MAX_SEEN {
                if let Some(old) = self
                    .seen
                    .iter()
                    .min_by_key(|(_, s)| s.touched)
                    .map(|(k, _)| k.clone())
                {
                    self.seen.remove(&old);
                }
            }
            self.seen.insert(
                key.clone(),
                Seen {
                    next: next_of(),
                    predicted: false,
                    touched: now,
                },
            );
        }
        let s = self.seen.get_mut(&key).expect("just inserted");
        s.touched = now;
        if let Some(next) = s.next.clone() {
            self.last_next
                .insert(profile.to_string(), (next.clone(), now));
            if !s.predicted && near_end(pos_ms, dur_ms) {
                s.predicted = true;
                if self.pending.len() < MAX_SEEN {
                    self.pending.insert((profile.to_string(), next), now);
                    out.push(PrefetchEvent::Predicted);
                }
            }
        }
        out
    }

    /// Predictions that ran out of time become misses; old episodes are forgotten.
    pub fn sweep(&mut self, now: Instant) -> Vec<PrefetchEvent> {
        let old = |at: &Instant| now.saturating_duration_since(*at) > WINDOW;
        let before = self.pending.len();
        self.pending.retain(|_, at| !old(at));
        self.seen.retain(|_, s| !old(&s.touched));
        self.last_next.retain(|_, (_, at)| !old(at));
        vec![PrefetchEvent::Miss; before - self.pending.len()]
    }

    /// Forgets one profile (or everyone).
    pub fn forget(&mut self, profile: Option<&str>) {
        match profile {
            Some(p) => {
                self.seen.retain(|(pp, _), _| pp != p);
                self.pending.retain(|(pp, _), _| pp != p);
                self.last_next.remove(p);
            }
            None => *self = Prefetch::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(id: &str) -> Option<String> {
        id.strip_prefix("ep")
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|n| *n < 3)
            .map(|n| format!("ep{}", n + 1))
    }

    #[test]
    fn the_rule_fires_in_the_last_two_minutes_or_eight_percent() {
        assert!(!near_end(0, 0));
        assert!(!near_end(1_000_000, 1_500_000));
        assert!(near_end(1_390_000, 1_500_000)); // 110 s left of 25 min
        assert!(near_end(5_520_000, 6_000_000)); // 8% of 100 min
        assert!(!near_end(5_400_000, 6_000_000));
    }

    #[test]
    fn a_binge_is_hits_and_a_stop_is_a_miss() {
        let mut p = Prefetch::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut all = Vec::new();
        // ep1 watched to the end, ep2 started a minute later.
        all.extend(p.report(at(0), "a", "ep1", 0, 1_500_000, || next("ep1")));
        all.extend(p.report(at(1400), "a", "ep1", 1_400_000, 1_500_000, || next("ep1")));
        all.extend(p.report(at(1450), "a", "ep1", 1_450_000, 1_500_000, || next("ep1")));
        all.extend(p.report(at(1560), "a", "ep2", 0, 1_500_000, || next("ep2")));
        assert_eq!(
            all,
            [
                PrefetchEvent::Predicted,
                PrefetchEvent::Hit {
                    lead: Duration::from_secs(160)
                },
                PrefetchEvent::Continued
            ]
        );
        // ep2 finished; the viewer stops. Seven hours on, a miss.
        p.report(at(3000), "a", "ep2", 1_450_000, 1_500_000, || next("ep2"));
        assert_eq!(p.sweep(at(3000 + 7 * 3600)), [PrefetchEvent::Miss]);
        // The last episode has no next: nothing to predict.
        assert!(p
            .report(at(40_000), "a", "ep3", 1_450_000, 1_500_000, || next("ep3"))
            .is_empty());
    }

    #[test]
    fn jumping_in_late_or_skipping_ahead_is_a_continuation_the_rule_missed() {
        let mut p = Prefetch::default();
        let t0 = Instant::now();
        // Stopped halfway through ep1, then went on to ep2 anyway: no prediction, but a
        // continuation (what a better rule could have caught).
        p.report(t0, "a", "ep1", 700_000, 1_500_000, || next("ep1"));
        let ev = p.report(
            t0 + Duration::from_secs(60),
            "a",
            "ep2",
            0,
            1_500_000,
            || next("ep2"),
        );
        assert_eq!(ev, [PrefetchEvent::Continued]);
        // Another profile's viewing is its own.
        let ev = p.report(
            t0 + Duration::from_secs(61),
            "b",
            "ep3",
            0,
            1_500_000,
            || next("ep3"),
        );
        assert!(ev.is_empty());
    }

    #[test]
    fn forgetting_a_profile_drops_its_predictions_without_misses() {
        let mut p = Prefetch::default();
        let t0 = Instant::now();
        p.report(t0, "a", "ep1", 1_450_000, 1_500_000, || next("ep1"));
        p.forget(Some("a"));
        assert!(p.sweep(t0 + WINDOW * 2).is_empty());
    }
}
