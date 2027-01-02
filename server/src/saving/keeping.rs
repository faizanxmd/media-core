//! Keeping a film from TorBox. It isn't downloaded a second time: it goes on arriving in the
//! Film Store, like any film that plays, until all of it is here. What was watched already
//! counts, and whoever is watching goes first. Then it moves out into the job's folder.

use crate::playing::films::{Bytes, Stored};
use crate::saving::jobs::{Job, State};
use crate::torbox::TorBox;
use shared::bytes::{Source, Who};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use streaming::{CacheKey, Streamer};

/// A film that can't be opened is tried again after this long.
const AGAIN: Duration = Duration::from_secs(15);
/// With TorBox saying no for this long, the job has failed.
const GIVE_UP: Duration = Duration::from_secs(600);

pub struct Keeper {
    torbox: Arc<TorBox>,
    streamer: Streamer,
    /// By job id.
    going: Mutex<HashMap<String, Keep>>,
}

/// How a film's arriving goes.
pub enum Progress {
    Coming {
        total: u64,
        here: u64,
        speed: u64,
    },
    /// All of it is this file, in the job's folder.
    Arrived(PathBuf),
    Failed(String),
}

#[derive(Default)]
struct Keep {
    film: Option<Open>,
    tried: Option<Instant>,
    /// TorBox has been saying no since then, and why.
    refused: Option<(Instant, String)>,
}

struct Open {
    stored: Stored,
    size: u64,
    /// While this is here, the rest of the film is fetched.
    fetching: Option<Source>,
}

impl Keeper {
    pub fn new(torbox: Arc<TorBox>, streamer: Streamer) -> Keeper {
        Keeper {
            torbox,
            streamer,
            going: Mutex::default(),
        }
    }

    fn going(&self) -> MutexGuard<'_, HashMap<String, Keep>> {
        self.going.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// TorBox's name for a film, without any folders.
    pub fn name(&self, film: (u64, u64)) -> Option<String> {
        self.known(film).map(|(name, _)| name)
    }

    fn known(&self, (torrent, file): (u64, u64)) -> Option<(String, u64)> {
        let (identity, name) = self.torbox.file(torrent, file)?;
        let name = name.rsplit(['/', '\\']).next().unwrap_or(&name);
        Some((name.to_string(), identity.size))
    }

    pub fn pause(&self, job: &str) {
        if let Some(f) = self.going().get_mut(job).and_then(|k| k.film.as_mut()) {
            f.fetching = None;
        }
    }

    /// Lets go of a job's film. What has arrived may make way for other films again.
    pub fn forget(&self, job: &str) {
        let keep = self.going().remove(job);
        if let Some(f) = keep.and_then(|k| k.film) {
            f.stored.file.keep(false);
        }
    }

    /// How a job's film is doing, seeing to it that it goes on.
    pub fn look(&self, job: &Job, film: (u64, u64), folder: &Path) -> Progress {
        // Nobody else waits while TorBox answers or the film moves.
        let mut keep = self.going().remove(&job.id).unwrap_or_default();
        let now = self.go_on(job, film, folder, &mut keep);
        self.going().insert(job.id.clone(), keep);
        if !matches!(now, Progress::Coming { .. }) {
            self.forget(&job.id);
        }
        now
    }

    fn go_on(&self, job: &Job, film: (u64, u64), folder: &Path, keep: &mut Keep) -> Progress {
        let paused = job.state == State::Paused;
        if keep.film.is_none() && keep.tried.is_none_or(|t| t.elapsed() >= AGAIN) {
            keep.tried = Some(Instant::now());
            if let Some((name, size)) = self.known(film) {
                // It had moved out already when the server stopped.
                let file = folder.join(name);
                let here = std::fs::metadata(&file).map_or(0, |m| m.len());
                if here == size && size > 0 {
                    return Progress::Arrived(file);
                }
            }
            self.open(film, keep);
        }
        if keep.film.as_ref().is_some_and(|f| f.stored.file.is_gone()) {
            return Progress::Failed("This film was deleted from TorBox".into());
        }
        let mut now = (job.total, job.here, 0);
        if let Some(f) = &mut keep.film {
            if paused {
                f.fetching = None;
            } else if f.fetching.is_none() {
                f.fetching = Some(f.stored.file.reader(Who::Keeping));
            }
            let here = f.stored.file.coverage().cached_bytes;
            let speed = f.fetching.as_ref().map_or(0, |r| r.stats().rate);
            now = (f.size, here, speed);
            let short = (f.size - here).saturating_sub(self.streamer.room_to_keep());
            if short > 0 && !paused {
                let gb = short as f64 / 1e9;
                return Progress::Failed(format!("Not enough room on the disk: {gb:.1} GB short"));
            }
            match f.stored.file.refused() {
                Some(why) => keep.says_no(why),
                None => keep.refused = None,
            }
        }
        let (total, here, speed) = now;
        if total > 0 && here == total && !paused {
            // It leaves once nobody is watching it.
            if let Some(f) = keep.film.take_if(|f| f.stored.file.is_alone()) {
                let key = CacheKey::new(f.stored.key.clone(), f.size);
                drop(f);
                let file = folder.join(self.name(film).unwrap_or_else(|| "film.mkv".into()));
                match self.move_out(&key, &file) {
                    Ok(true) => return Progress::Arrived(file),
                    // Somebody just opened it.
                    Ok(false) => keep.tried = None,
                    Err(e) => return Progress::Failed(format!("Couldn't move the film: {e}")),
                }
            }
        }
        match &keep.refused {
            Some((since, why)) if since.elapsed() >= GIVE_UP => Progress::Failed(why.clone()),
            _ => Progress::Coming { total, here, speed },
        }
    }

    fn open(&self, (torrent, file): (u64, u64), keep: &mut Keep) {
        match self.torbox.open(torrent, file, None, Who::Keeping) {
            Ok(Bytes {
                src,
                stored: Some(stored),
            }) => {
                stored.file.keep(true);
                keep.film = Some(Open {
                    size: stored.file.size(),
                    stored,
                    fetching: Some(src),
                });
            }
            Ok(_) => keep.says_no("TorBox doesn't list this film".into()),
            Err(e) => keep.says_no(e.to_string()),
        }
    }

    fn move_out(&self, key: &CacheKey, to: &Path) -> std::io::Result<bool> {
        if let Some(folder) = to.parent() {
            std::fs::create_dir_all(folder)?;
        }
        Ok(self.streamer.wait_closed(key, Duration::from_secs(5))
            && self.streamer.move_out(key, to)?)
    }
}

impl Keep {
    fn says_no(&mut self, why: String) {
        let since = self.refused.take().map_or_else(Instant::now, |(t, _)| t);
        self.refused = Some((since, why));
    }
}
