//! What the player's tests share, and the server's that play: a player on simulated hardware
//! with its events recorded. (Clips, randomness and a pretend web server are in `testing`.)
// Each test file uses only some of this.
#![allow(dead_code)]

use playback::player::{Event, HeadStart, Options, Phase, Player};
use playback::sim::{SimConfig, SimPlatform, World};
use shared::Us;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
pub use testing::*;

pub struct Run {
    pub player: Option<Player>,
    pub events: Arc<Mutex<Vec<Event>>>,
    pub world: Arc<Mutex<World>>,
}

pub fn start(uri: &str, opts: Options) -> Run {
    start_on(uri, opts, SimConfig::default())
}

pub fn start_on(uri: &str, opts: Options, cfg: SimConfig) -> Run {
    let platform = Arc::new(SimPlatform::new(cfg));
    let world = platform.world.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    let player = Player::open(
        uri,
        platform,
        Arc::new(move |ev: Event| e.lock().unwrap().push(ev)),
        opts,
    );
    Run {
        player: Some(player),
        events,
        world,
    }
}

/// A simulated device to get a head start on, then play on with `start_prepared`.
pub fn sim() -> Arc<SimPlatform> {
    Arc::new(SimPlatform::new(SimConfig::default()))
}

/// Presses Play on a session with a head start, on the device it was opened for.
pub fn start_prepared(pw: HeadStart, platform: Arc<SimPlatform>, opts: Options) -> Run {
    let world = platform.world.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e = events.clone();
    let player = Player::open_prepared(
        pw,
        platform,
        Arc::new(move |ev: Event| e.lock().unwrap().push(ev)),
        opts,
    );
    Run {
        player: Some(player),
        events,
        world,
    }
}

impl Run {
    pub fn p(&self) -> &Player {
        self.player.as_ref().unwrap()
    }

    /// Waits until `f` holds, failing the test with `what` after `secs`.
    pub fn wait(&self, secs: f64, what: &str, f: impl Fn(&Run) -> bool) {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        while !f(self) {
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; snapshot {:?}; phases {:?}; errors {:?}",
                self.p().snapshot(),
                self.phases(),
                self.errors()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn phase(&self) -> Option<Phase> {
        self.p().snapshot().phase
    }

    pub fn phases(&self) -> Vec<Phase> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Phase(p) => Some(*p),
                _ => None,
            })
            .collect()
    }

    pub fn errors(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Error { kind, message } => Some(format!("{kind}: {message}")),
                _ => None,
            })
            .collect();
        out.extend(self.world.lock().unwrap().errors.iter().cloned());
        out
    }

    /// Pictures shown with pts in `from..to`.
    pub fn shown_between(&self, from: Us, to: Us) -> usize {
        let w = self.world.lock().unwrap();
        w.shown
            .iter()
            .filter(|(p, _)| (from..to).contains(p))
            .count()
    }

    /// The latest picture shown, by pts.
    pub fn last_shown(&self) -> Option<Us> {
        self.world.lock().unwrap().shown.iter().map(|s| s.0).max()
    }

    /// The media time last heard from the speakers.
    pub fn last_heard(&self) -> Us {
        self.world
            .lock()
            .unwrap()
            .heard
            .last()
            .map_or(Us::ZERO, |h| h.1)
    }

    /// The tracks the player opened with.
    pub fn opened(&self) -> playback::player::Opened {
        self.events
            .lock()
            .unwrap()
            .iter()
            .find_map(|e| match e {
                Event::Opened(o) => Some(o.clone()),
                _ => None,
            })
            .expect("opened")
    }

    /// Whether the first picture is up.
    pub fn first_frame(&self) -> bool {
        self.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, Event::FirstFrame))
    }

    pub fn shown_from(&self, t: Us) -> usize {
        self.world
            .lock()
            .unwrap()
            .shown
            .iter()
            .filter(|(pts, _)| *pts >= t)
            .count()
    }

    /// Closes the player and returns how long that took.
    pub fn close(&mut self) -> Duration {
        let t = Instant::now();
        drop(self.player.take());
        t.elapsed()
    }
}

/// How far apart picture and sound were for frames shown with pts in `from..to`: the worst
/// difference between a frame's pts and the media time heard when it was on screen.
pub fn worst_sync(w: &World, from: Us, to: Us) -> Option<Us> {
    let heard = &w.heard;
    let at = |ns: i64| -> Option<Us> {
        let i = heard.partition_point(|h| h.0 <= ns);
        let (a, b) = (*heard.get(i.checked_sub(1)?)?, *heard.get(i)?);
        (b.0 - a.0 < 50_000_000).then(|| a.1 + Us((ns - a.0) / 1000))
    };
    w.shown
        .iter()
        .filter(|(pts, _)| (from..to).contains(pts))
        .filter_map(|(pts, ns)| at(*ns).map(|h| Us((*pts - h).0.abs())))
        .max()
}
