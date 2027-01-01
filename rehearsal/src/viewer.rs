//! Someone watching: the real player on a pretend TV that notes when every picture was shown.
//! What they saw is worked out from those times alone, not from what the player says of itself.

use playback::platform::mono_ns;
use playback::player::{Event, HeadStart, Options, Phase, Player, SeekMode};
use playback::sim::{SimConfig, SimPlatform};
use shared::time::Us;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A picture this late is a freeze a viewer notices.
const NOTICED_MS: f64 = 200.0;
/// The film is moving once this many pictures came one after the other.
const MOVING: usize = 12;
/// A TV with 3 GB of memory.
const MEMORY: u64 = 3 << 30;
const PATIENCE: Duration = Duration::from_secs(45);

pub struct Viewer {
    pub player: Player,
    tv: Arc<SimPlatform>,
    error: Arc<Mutex<Option<(i64, String)>>>,
    began: i64,
    /// Each time it began or stopped saying that TorBox is slow.
    #[cfg_attr(not(test), allow(dead_code))]
    late: Arc<Mutex<Vec<bool>>>,
    /// Each time it began or stopped saying that the film is too heavy.
    #[cfg_attr(not(test), allow(dead_code))]
    heavy: Arc<Mutex<Vec<bool>>>,
    /// Up to where the film was saved during an outage, each time it said.
    #[cfg_attr(not(test), allow(dead_code))]
    saved: Arc<Mutex<Vec<Option<Us>>>>,
}

/// What someone saw after pressing something: ms until the first right picture, and until the
/// film was moving. None: it never came.
#[derive(Clone, Copy, Debug)]
pub struct Landing {
    pub picture: Option<f64>,
    pub moving: Option<f64>,
}

/// How often and how long the picture stood still.
#[derive(Clone, Copy, Debug, Default)]
pub struct Freezes {
    pub times: usize,
    pub seconds: f64,
}

fn options(from: f64) -> Options {
    let mut o = Options {
        start_at: secs(from),
        ..Options::default()
    };
    o.fit_memory(MEMORY);
    o
}

pub fn secs(s: f64) -> Us {
    Us((s * 1e6) as i64)
}

pub fn wait(s: f64) {
    std::thread::sleep(Duration::from_secs_f64(s));
}

fn tv() -> Arc<SimPlatform> {
    Arc::new(SimPlatform::new(SimConfig::default()))
}

/// The film opened ahead by its page, before anyone presses Play.
pub struct Ready(HeadStart, Arc<SimPlatform>, f64);

pub fn open_page(uri: &str, from: f64) -> Ready {
    let tv = tv();
    Ready(HeadStart::begin(uri, tv.clone(), options(from)), tv, from)
}

impl Viewer {
    pub fn play(uri: &str, from: f64) -> Viewer {
        let tv = tv();
        Viewer::watch(tv.clone(), |l| Player::open(uri, tv, l, options(from)))
    }

    pub fn play_ready(Ready(p, tv, from): Ready) -> Viewer {
        Viewer::watch(tv.clone(), |l| {
            Player::open_prepared(p, tv, l, options(from))
        })
    }

    fn watch(
        tv: Arc<SimPlatform>,
        open: impl FnOnce(Arc<dyn playback::player::Listener>) -> Player,
    ) -> Viewer {
        let error = Arc::new(Mutex::new(None));
        let late: Arc<Mutex<Vec<bool>>> = Arc::default();
        let saved: Arc<Mutex<Vec<Option<Us>>>> = Arc::default();
        let heavy: Arc<Mutex<Vec<bool>>> = Arc::default();
        let (heard, said, told) = (error.clone(), late.clone(), saved.clone());
        let weighed = heavy.clone();
        let began = mono_ns();
        let player = open(Arc::new(move |e: Event| match e {
            Event::Error { message, .. } => *heard.lock().unwrap() = Some((mono_ns(), message)),
            Event::Network {
                film_late,
                too_heavy,
                saved_until,
                ..
            } => {
                said.lock().unwrap().push(film_late);
                weighed.lock().unwrap().push(too_heavy);
                told.lock().unwrap().push(saved_until);
            }
            _ => {}
        }));
        player.play();
        Viewer {
            player,
            tv,
            error,
            began,
            late,
            heavy,
            saved,
        }
    }

    /// When the player gave up (seconds after Play) and what it said, if it did.
    pub fn gave_up(&self) -> Option<(f64, String)> {
        let e = self.error.lock().unwrap().clone()?;
        Some(((e.0 - self.began) as f64 / 1e9, e.1))
    }

    /// Whether it said that TorBox is slow, and whether it still does.
    #[cfg(test)]
    pub fn said_late(&self) -> (bool, bool) {
        let said = self.late.lock().unwrap();
        (said.contains(&true), said.last() == Some(&true))
    }

    /// Whether it said that the film is too heavy, and whether it still does.
    #[cfg(test)]
    pub fn said_heavy(&self) -> (bool, bool) {
        let said = self.heavy.lock().unwrap();
        (said.contains(&true), said.last() == Some(&true))
    }

    /// What it said about outages: up to which second the film was saved, or that it was over.
    #[cfg(test)]
    pub fn said_saved(&self) -> Vec<Option<f64>> {
        let mut said = self.saved.lock().unwrap().clone();
        said.dedup();
        said.iter()
            .map(|t| Some(t.as_ref()?.0 as f64 / 1e6))
            .collect()
    }

    /// Seconds since Play.
    pub fn since_play(&self) -> f64 {
        (mono_ns() - self.began) as f64 / 1e9
    }

    /// Pictures shown since `since`: (film second, ms after `since`).
    fn shown(&self, since: i64) -> Vec<(f64, f64)> {
        let w = self.tv.world.lock().unwrap();
        w.shown
            .iter()
            .rev()
            .take_while(|p| p.1 >= since)
            .map(|p| (p.0 .0 as f64 / 1e6, (p.1 - since) as f64 / 1e6))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }

    /// Waits until the film is moving from about `to`.
    fn land(&self, since: i64, to: f64) -> Landing {
        let began = Instant::now();
        loop {
            let seen: Vec<(f64, f64)> = self
                .shown(since)
                .into_iter()
                .filter(|p| (to - 2.2..to + 60.0).contains(&p.0))
                .collect();
            let moving = seen
                .windows(MOVING)
                .find(|w| w.windows(2).all(|p| p[1].1 - p[0].1 < NOTICED_MS))
                .map(|w| w[0].1);
            let lost =
                began.elapsed() > PATIENCE || self.player.snapshot().phase == Some(Phase::Failed);
            if moving.is_some() || lost {
                return Landing {
                    picture: seen.first().map(|p| p.1),
                    moving,
                };
            }
            wait(0.02);
        }
    }

    pub fn started(&self, from: f64) -> Landing {
        self.land(self.began, from)
    }

    /// A jump to a far place, as OK on the TV does.
    pub fn jump(&self, to: f64) -> Landing {
        let now = mono_ns();
        self.player.seek(secs(to), SeekMode::Keyframe);
        self.land(now, to)
    }

    /// The remote's ten seconds.
    pub fn skip(&self, by: f64) -> Landing {
        let to = self.at() + by;
        let now = mono_ns();
        self.player.skip(secs(by));
        self.land(now, to)
    }

    pub fn at(&self) -> f64 {
        self.player.snapshot().position.0 as f64 / 1e6
    }

    /// Watches for a while, and says how often it froze.
    pub fn sit(&self, s: f64) -> Freezes {
        let since = mono_ns();
        wait(s);
        // Pictures are handed over a little before they show.
        let mut times: Vec<f64> = vec![0.0];
        times.extend(self.shown(since).iter().map(|p| p.1));
        times.push(times.last().unwrap().max(s * 1000.0));
        let late: Vec<f64> = times
            .windows(2)
            .map(|w| w[1] - w[0])
            .filter(|gap| *gap > NOTICED_MS)
            .collect();
        Freezes {
            times: late.len(),
            seconds: late.iter().fold(0.0, |a, b| a + b) / 1000.0,
        }
    }

    /// Drags to a place, and waits for its picture. Ms, or None when none came in 10 s.
    pub fn drag(&self, to: f64) -> Option<f64> {
        let now = mono_ns();
        self.player.scrub(secs(to));
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(10) {
            if let Some(p) = self
                .shown(now)
                .iter()
                .find(|p| (to - 2.2..to + 0.1).contains(&p.0))
            {
                return Some(p.1);
            }
            wait(0.01);
        }
        None
    }

    pub fn let_go(&self, at: f64) -> Landing {
        let now = mono_ns();
        self.player.commit_scrub(secs(at), SeekMode::Keyframe);
        self.player.play();
        self.land(now, at)
    }
}
