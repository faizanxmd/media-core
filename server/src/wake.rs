//! Waking a worker that sleeps until there is something to do.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

#[derive(Default)]
pub struct Wake {
    nudged: Mutex<bool>,
    changed: Condvar,
}

impl Wake {
    pub fn nudge(&self) {
        *self.nudged.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.changed.notify_all();
    }

    /// Waits up to `t`, returning true if nudged.
    pub fn wait(&self, t: Duration) -> bool {
        let g = self.nudged.lock().unwrap_or_else(|p| p.into_inner());
        let waited = self.changed.wait_timeout_while(g, t, |nudged| !*nudged);
        let (mut g, _) = waited.unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *g)
    }
}
