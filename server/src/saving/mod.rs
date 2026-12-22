//! Keeping a film from TorBox. It isn't downloaded a second time: it goes on arriving in the
//! Film Store, like any film that plays, until all of it is here. What was watched already
//! counts, and whoever is watching goes first. Then it moves out into the library.
//!
//! `filing` keeps the list of jobs and asks here how each one is doing.

pub mod aria2;
pub mod deleting;
pub mod filing;
pub mod link_check;

use crate::playing::films::{Bytes, Stored};
use crate::saving::aria2::AriaStatus;
use crate::saving::filing::Job;
use crate::torbox::TorBox;
use shared::bytes::{Source, Who};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use streaming::{CacheKey, Streamer};

/// A film that can't be opened is tried again after this long.
const AGAIN: Duration = Duration::from_secs(15);
/// With TorBox saying no for this long, the job has failed.
const GIVE_UP: Duration = Duration::from_secs(600);

pub struct Saving {
    torbox: Arc<TorBox>,
    streamer: Streamer,
    /// By job id.
    going: Mutex<HashMap<String, Keep>>,
    /// Jobs cancelled, perhaps while being looked at.
    gone: Mutex<HashSet<String>>,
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

/// The TorBox torrent and file a job's film is.
pub fn place(job: &Job) -> Option<(u64, u64)> {
    let (torrent, file) = job.source.strip_prefix("torbox:")?.split_once(':')?;
    Some((torrent.parse().ok()?, file.parse().ok()?))
}

impl Saving {
    pub fn new(torbox: Arc<TorBox>, streamer: Streamer) -> Saving {
        Saving {
            torbox,
            streamer,
            going: Mutex::default(),
            gone: Mutex::default(),
        }
    }

    fn going(&self) -> MutexGuard<'_, HashMap<String, Keep>> {
        self.going.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn gone(&self) -> MutexGuard<'_, HashSet<String>> {
        self.gone.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn pause(&self, job: &str) {
        if let Some(f) = self.going().get_mut(job).and_then(|k| k.film.as_mut()) {
            f.fetching = None;
        }
    }

    /// Forgets a job. What has arrived may make way for other films again.
    pub fn cancel(&self, job: &str) {
        self.gone().insert(job.into());
        if let Some(keep) = self.going().remove(job) {
            self.let_go(keep);
        }
    }

    fn let_go(&self, keep: Keep) {
        if let Some(f) = keep.film {
            f.stored.file.keep(false);
        }
    }

    /// How a job is doing, seeing to it that it goes on. A film that has all arrived is then a
    /// file in `incoming`, and the job is complete.
    pub fn status(&self, job: &Job, incoming: &Path) -> AriaStatus {
        // Nobody else waits while TorBox answers or the film moves.
        let mut keep = self.going().remove(&job.id).unwrap_or_default();
        let now = self.look(job, incoming, &mut keep);
        if self.gone().contains(&job.id) {
            self.let_go(keep);
            let _ = std::fs::remove_dir_all(incoming);
        } else if matches!(now.status.as_str(), "active" | "paused") {
            self.going().insert(job.id.clone(), keep);
        } else {
            self.let_go(keep);
        }
        now
    }

    fn look(&self, job: &Job, incoming: &Path, keep: &mut Keep) -> AriaStatus {
        let paused = job.state == "paused";
        let status = |status: &str, total: u64, done: u64| AriaStatus {
            status: status.into(),
            total_bytes: total,
            completed_bytes: done,
            ..AriaStatus::default()
        };
        let failed = |why: String| AriaStatus {
            error_message: why,
            ..status("error", job.total_bytes, job.done_bytes)
        };
        let going = if paused { "paused" } else { "active" };
        let Some((torrent, file)) = place(job) else {
            return failed("Not a film from TorBox".into());
        };
        if keep.film.is_none() && keep.tried.is_none_or(|t| t.elapsed() >= AGAIN) {
            keep.tried = Some(Instant::now());
            let name = self.torbox.file_identity(torrent, file);
            if let Some((_, size, name)) = name {
                // It had moved out already when the server stopped.
                let here = std::fs::metadata(incoming.join(file_name(&name)));
                if here.is_ok_and(|m| m.len() == size && size > 0) {
                    return status("complete", size, size);
                }
            }
            match self
                .torbox
                .open(Some(&self.streamer), torrent, file, Who::Keeping)
            {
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
        let mut now = status(going, job.total_bytes, job.done_bytes);
        if let Some(f) = &mut keep.film {
            if paused {
                f.fetching = None;
            } else if f.fetching.is_none() {
                f.fetching = Some(f.stored.file.reader(Who::Keeping));
            }
            let here = f.stored.file.coverage().cached_bytes;
            now = status(going, f.size, here);
            now.speed_bps = f.fetching.as_ref().map_or(0, |r| r.stats().rate);
            let short = (f.size - here).saturating_sub(self.streamer.room_to_keep());
            if short > 0 && !paused {
                let gb = short as f64 / 1e9;
                return failed(format!("Not enough room on the disk: {gb:.1} GB short"));
            }
            match f.stored.file.refused() {
                Some(why) => keep.says_no(why),
                None => keep.refused = None,
            }
        }
        let whole = now.completed_bytes == now.total_bytes && now.total_bytes > 0;
        if whole && !paused {
            // It leaves once nobody is watching it.
            if let Some(f) = keep.film.take_if(|f| f.stored.file.is_alone()) {
                let key = CacheKey::new(f.stored.key.clone(), f.size);
                drop(f);
                match self.leave(&key, torrent, file, incoming) {
                    Ok(true) => return status("complete", now.total_bytes, now.total_bytes),
                    // Somebody just opened it.
                    Ok(false) => keep.tried = None,
                    Err(e) => return failed(format!("Couldn't move the film: {e}")),
                }
            }
        }
        if let Some((since, why)) = &keep.refused {
            if since.elapsed() >= GIVE_UP {
                return failed(why.clone());
            }
        }
        now
    }

    fn leave(
        &self,
        key: &CacheKey,
        torrent: u64,
        file: u64,
        incoming: &Path,
    ) -> std::io::Result<bool> {
        let name = self.torbox.file_identity(torrent, file);
        let name = name.map_or_else(|| "film.mkv".into(), |(_, _, name)| name);
        std::fs::create_dir_all(incoming)?;
        Ok(self.streamer.wait_closed(key, Duration::from_secs(5))
            && self
                .streamer
                .move_out(key, &incoming.join(file_name(&name)))?)
    }
}

impl Keep {
    fn says_no(&mut self, why: String) {
        let since = self.refused.take().map_or_else(Instant::now, |(t, _)| t);
        self.refused = Some((since, why));
    }
}

/// TorBox's name for a file, without any folders.
fn file_name(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}
