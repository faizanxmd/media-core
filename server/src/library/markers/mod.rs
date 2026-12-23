//! Intro and credits markers found by listening, for files whose chapters don't name them.
//!
//! Episodes of a season share their title music: the start of each episode is fingerprinted
//! with ffmpeg's `chromaprint` muxer (32-bit sub-fingerprints, one every ~0.124 s), and two
//! episodes are lined up at every plausible shift; the longest stretch whose sub-fingerprints
//! differ in at most a few bits is the shared intro. The end of each episode is matched the
//! same way for shared credits music. Where that finds nothing (films, single episodes,
//! credits over changing songs), the end is watched for rolling credits or a fade to black
//! with silence.
//!
//! `listening` hears an episode and `matching` compares them; this is the worker over all
//! episodes in the library folder. What it finds is kept in the database (`heard`), and the
//! fingerprints in `<state>/markers/<id>.fp`, so a file is listened to once. Chapters named
//! "Intro"/"Credits" always win.

mod listening;
mod matching;

pub use listening::chromaprint_available;

use super::{Heard, Library, LocalVideo, Result, Span, TitleKind};
use listening::{cues, duration, print_of, Step};
use matching::{credits_from_cues, cue_window, season_markers, Print, NEIGHBOURS};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Bumped when detection changes enough to look at every file again.
pub const VERSION: i64 = 1;

pub struct Markers {
    state: Option<PathBuf>,
    gen_lock: Mutex<()>,
    wake: (Mutex<bool>, Condvar),
}

/// What one pass did: files given markers (or found to have none), and whether files are
/// left for the next pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pass {
    pub done: usize,
    pub more: bool,
}

impl Markers {
    pub fn new(state: Option<&Path>) -> Markers {
        Markers {
            state: state.map(Path::to_path_buf),
            gen_lock: Mutex::new(()),
            wake: (Mutex::new(false), Condvar::new()),
        }
    }

    fn dir(&self) -> Option<PathBuf> {
        Some(self.state.as_ref()?.join("markers"))
    }

    /// Forgets an item's fingerprint (it was deleted from the library).
    pub fn remove(&self, id: &str) {
        if let Some(d) = self.dir() {
            let _ = std::fs::remove_file(d.join(format!("{id}.fp")));
        }
    }

    /// Asks the worker to look at the library now (new files arrived).
    pub fn nudge(&self) {
        *self.wake.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.wake.1.notify_all();
    }

    /// Waits up to `t`, returning true if nudged.
    pub fn wait(&self, t: Duration) -> bool {
        let g = self.wake.0.lock().unwrap_or_else(|p| p.into_inner());
        let (mut g, _) = self
            .wake
            .1
            .wait_timeout_while(g, t, |nudged| !*nudged)
            .unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *g)
    }

    /// Looks for intros and credits in episodes not looked at yet, for up to `budget`, standing
    /// aside as soon as `busy()`. Films have no use for them, and an episode whose chapters say
    /// both is left alone.
    pub fn detect_missing(
        &self,
        library: &Library,
        busy: &dyn Fn() -> bool,
        budget: Duration,
    ) -> Result<Pass> {
        let mut pass = Pass::default();
        let Some(dir) = self.dir().filter(|_| crate::ffmpeg::available()) else {
            return Ok(pass);
        };
        let _one_at_a_time = self.gen_lock.lock().unwrap_or_else(|p| p.into_inner());
        let started = Instant::now();
        let mut videos = library.local_videos()?;
        videos.retain(|v| v.kind == TitleKind::Episode);
        let place = |v: &LocalVideo| (v.folder().to_string(), v.season, v.episode, v.rel.clone());
        videos.sort_by_cached_key(place);
        for eps in videos.chunk_by(|a, b| a.folder() == b.folder() && a.season == b.season) {
            let todo: Vec<bool> = eps.iter().map(|e| to_do(e, peers_in(eps.len()))).collect();
            if !todo.contains(&true) {
                continue;
            }
            let time = started.elapsed() < budget && !busy();
            let prints = time.then(|| prints_of(eps, &todo, &dir, busy)).flatten();
            let Some(prints) = prints else {
                pass.more = true;
                break;
            };
            let done = listen(library, eps, &todo, &prints, busy)?;
            pass.done += done;
            if done < todo.iter().filter(|&&t| t).count() {
                pass.more = true;
                break;
            }
        }
        Ok(pass)
    }
}

/// The intro and credits known of an episode: its chapters', else what was heard.
fn marks(e: &LocalVideo) -> (Option<Span>, Option<Span>) {
    let (intro, credits) = e.named_marks();
    let heard = e.heard.as_ref();
    (
        intro.or(heard.and_then(|h| h.intro)),
        credits.or(heard.and_then(|h| h.credits)),
    )
}

/// Whether an episode has to be listened to: something is unknown, and it was never compared
/// with this many others (`peers`).
fn to_do(e: &LocalVideo, peers: usize) -> bool {
    let done = |h: &Heard| h.peers >= peers || (h.intro.is_some() && h.credits.is_some());
    let (intro, credits) = marks(e);
    !e.heard.as_ref().is_some_and(done) && (intro.is_none() || credits.is_none())
}

/// The fingerprints of the episodes to do and of those they are compared with. None when
/// `busy`.
fn prints_of(
    eps: &[LocalVideo],
    todo: &[bool],
    dir: &Path,
    busy: &dyn Fn() -> bool,
) -> Option<Vec<Option<Print>>> {
    let mut prints = vec![None; eps.len()];
    if eps.len() < 2 || !chromaprint_available() {
        return Some(prints);
    }
    for (i, e) in eps.iter().enumerate() {
        let near = |(j, &todo): (usize, &bool)| todo && i.abs_diff(j) <= NEIGHBOURS;
        if todo.iter().enumerate().any(near) {
            match print_of(e, dir, busy) {
                Step::Ok(p) => prints[i] = Some(p),
                Step::Failed => {}
                Step::Preempted => return None,
            }
        }
    }
    Some(prints)
}

/// Finds the intro and credits of the episodes to do, by what the season shares and else by
/// where the picture is black and the sound silent. Stops when `busy`. Says how many it did.
fn listen(
    library: &Library,
    eps: &[LocalVideo],
    todo: &[bool],
    prints: &[Option<Print>],
    busy: &dyn Fn() -> bool,
) -> Result<usize> {
    let refs: Vec<Option<&Print>> = prints.iter().map(Option::as_ref).collect();
    let peers = peers_in(eps.len());
    let shared = if peers > 0 {
        season_markers(&refs)
    } else {
        vec![(None, None); eps.len()]
    };
    let mut done = 0;
    for (i, e) in eps.iter().enumerate().filter(|&(i, _)| todo[i]) {
        if busy() {
            break;
        }
        let before = e.heard.as_ref();
        let intro = shared[i].0.or(before.and_then(|h| h.intro));
        let mut credits = shared[i].1.or(before.and_then(|h| h.credits));
        if credits.is_none() && marks(e).1.is_none() {
            credits = match quiet_credits(e, prints[i].as_ref(), busy) {
                Step::Ok(credits) => credits,
                Step::Failed => None,
                Step::Preempted => break,
            };
        }
        let heard = Heard {
            peers,
            intro: intro.map(rounded),
            credits: credits.map(rounded),
        };
        library.save_heard(&e.file_id, &heard)?;
        done += 1;
    }
    Ok(done)
}

/// To the millisecond.
fn rounded((start, end): Span) -> Span {
    let round = |s: f64| (s * 1000.0).round() / 1000.0;
    (round(start), round(end))
}

/// Credits by the black and silent moments near the end.
fn quiet_credits(
    e: &LocalVideo,
    print: Option<&Print>,
    busy: &dyn Fn() -> bool,
) -> Step<Option<Span>> {
    let dur = print.map(|p| p.dur).or_else(|| duration(e));
    let Some(dur) = dur else {
        return Step::Failed;
    };
    let from = (dur - cue_window(e.kind, dur)).max(0.0);
    match cues(&e.path, from, busy) {
        Step::Ok((black, silent)) => Step::Ok(credits_from_cues(&black, &silent, from, dur)),
        Step::Failed => Step::Failed,
        Step::Preempted => Step::Preempted,
    }
}

/// How many episodes one is compared with in a season of `n`.
pub fn peers_in(n: usize) -> usize {
    n.saturating_sub(1).min(2 * NEIGHBOURS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_episode_is_heard_again_only_when_there_is_more_to_find() {
        let heard = |peers, intro, credits| Heard {
            peers,
            intro,
            credits,
        };
        let mut e = LocalVideo {
            file_id: "f1".into(),
            kind: TitleKind::Episode,
            title: "Lantern Bay".into(),
            year: 0,
            season: 1,
            episode: 1,
            rel: "TV Shows/Lantern Bay/Lantern Bay - S01E01.mkv".into(),
            path: PathBuf::new(),
            size: 1,
            details: None,
            heard: None,
        };
        assert!(to_do(&e, 0), "never heard");
        e.heard = Some(heard(2, Some((12.5, 70.25)), None));
        assert!(!to_do(&e, 2));
        assert!(to_do(&e, 3), "more episodes to compare with");
        e.heard = Some(heard(2, Some((12.5, 70.25)), Some((900.0, 960.0))));
        assert!(!to_do(&e, 6), "nothing left to find");
    }
}
