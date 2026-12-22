//! Manners: how much of the home line may be used for what can wait.
//!
//! When the router tells how much comes in for everyone, what isn't ours is the others': they
//! keep that, and some room to grow. When it doesn't, we can't see who else is online. But when a
//! line gets full, replies start taking longer, and that we can see. So then: speed up slowly
//! while replies are quick, step back at once when they slow.

use std::collections::VecDeque;

/// Where polite downloading starts, and the least it ever slows to, in Mbps.
const START: f64 = 40.0;
const LEAST: f64 = 8.0;
/// While the line is calm, take this much more every second.
const SPEED_UP: f64 = 4.0;
/// When it is crowded, keep this share, then give the line a moment to clear.
const STEP_BACK: f64 = 0.7;
const LET_IT_CLEAR: f64 = 0.5;
/// Replies this much slower than usual, and this many times as slow, mean the line is crowded.
const CROWDED_MS: f64 = 25.0;
const CROWDED: f64 = 1.5;
/// What is usual is the quickest of this many replies.
const REMEMBER: usize = 64;
/// Left free beside what the others use, in Mbps: on a full line somebody who wants more looks
/// like somebody who wants little. This much when nobody is online, half as much as they use on
/// top, and this at most.
const SPARE: (f64, f64) = (4.0, 12.0);
/// What a film's bytes take on the line, with everything around them.
const WRAPPED: f64 = 1.05;
/// What the router says is taken over this many times, and is good for this many seconds.
const OVER: usize = 3;
const GOOD_FOR: f64 = 5.0;
/// Downloading at full speed for this many times in a row shows what the line can carry.
const FULL_SPEED: u32 = 4;

/// The whole home, from what the router says.
#[derive(Default)]
struct Home {
    /// Seconds, and the megabits that came in meanwhile: for everyone, and for us.
    recent: VecDeque<(f64, f64, f64)>,
    /// What the line can carry, in Mbps. Zero until we know.
    line: f64,
    others: f64,
    at_full_speed: u32,
    heard: f64,
}

pub struct Manners {
    allowed: f64,
    replies: VecDeque<f64>,
    noticed: f64,
    clear_at: f64,
    home: Home,
}

impl Default for Manners {
    fn default() -> Self {
        Manners {
            allowed: START,
            replies: VecDeque::new(),
            noticed: 0.0,
            clear_at: 0.0,
            home: Home::default(),
        }
    }
}

impl Manners {
    /// A reply came `reply_ms` after asking, at second `now`. `using` is what we download at,
    /// in Mbps. True when this made us step back.
    pub fn notice(&mut self, now: f64, reply_ms: f64, using: f64) -> bool {
        let since = (now - self.noticed).clamp(0.0, 1.0);
        self.noticed = now;
        let usual = self.replies.iter().copied().fold(reply_ms, f64::min);
        if self.replies.len() == REMEMBER {
            self.replies.pop_front();
        }
        self.replies.push_back(reply_ms);
        if reply_ms > (usual + CROWDED_MS).max(usual * CROWDED) {
            if now >= self.clear_at {
                self.allowed = (self.allowed * STEP_BACK).max(LEAST);
                self.clear_at = now + LET_IT_CLEAR;
                return true;
            }
        } else if using > self.allowed * 0.8 {
            // Only grow an allowance that is being used, or it would mean nothing.
            self.allowed += SPEED_UP * since;
        }
        false
    }

    /// The router said, at second `now`, that this many megabits came in over the last `secs`
    /// seconds; `ours` of them were film. `hurried`: we took all we could get meanwhile.
    pub fn router_said(&mut self, now: f64, secs: f64, all: f64, ours: f64, hurried: bool) {
        let home = &mut self.home;
        if now - home.heard > GOOD_FOR {
            home.recent.clear();
            home.at_full_speed = 0;
        }
        home.heard = now;
        if home.recent.len() == OVER {
            home.recent.pop_front();
        }
        home.recent.push_back((secs, all, ours * WRAPPED));
        let sum = |f: fn(&(f64, f64, f64)) -> f64| home.recent.iter().map(f).sum::<f64>();
        let secs = sum(|r| r.0).max(0.1);
        let all = sum(|r| r.1) / secs;
        home.others = (all - sum(|r| r.2) / secs).max(0.0);
        home.at_full_speed = if hurried { home.at_full_speed + 1 } else { 0 };
        if home.at_full_speed >= FULL_SPEED && home.line < all {
            home.line = all;
        } else if home.at_full_speed >= FULL_SPEED {
            // Slower than before: maybe only TorBox is, so this is believed bit by bit.
            home.line += (all - home.line) * 0.1;
        } else if home.line > 0.0 {
            home.line = home.line.max(all);
        }
    }

    /// What the others at home use, in Mbps, when the router tells.
    pub fn others(&self, now: f64) -> Option<f64> {
        let knows = self.home.line > 0.0 && now - self.home.heard <= GOOD_FOR;
        knows.then_some(self.home.others)
    }

    /// How fast what can wait may come, in Mbps. Never slower than the films need it.
    pub fn limit(&self, now: f64, keep_up: f64) -> f64 {
        let allowed = match self.others(now) {
            Some(others) => {
                let spare = (SPARE.0 + others * 0.5).min(SPARE.1);
                (self.home.line - others - spare).max(LEAST)
            }
            None => self.allowed,
        };
        allowed.max(keep_up)
    }
}
