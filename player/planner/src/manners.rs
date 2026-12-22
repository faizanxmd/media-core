//! Manners: how much of the home line may be used for what can wait.
//!
//! We can't see who else is online. But when a line gets full, replies start taking longer, and
//! that we can see. So: speed up slowly while replies are quick, step back at once when they slow.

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

pub struct Manners {
    allowed: f64,
    replies: VecDeque<f64>,
    noticed: f64,
    clear_at: f64,
}

impl Default for Manners {
    fn default() -> Self {
        Manners {
            allowed: START,
            replies: VecDeque::new(),
            noticed: 0.0,
            clear_at: 0.0,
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

    /// How fast what can wait may come, in Mbps. Never slower than the films need it.
    pub fn limit(&self, keep_up: f64) -> f64 {
        self.allowed.max(keep_up)
    }
}
