//! [`Streamer`]: the one handle to all of it, which opens, keeps and deletes films.

use super::line::{Line, Meter, WORTH_TELLING};
use super::open_film::OpenFilm;
use super::state::{Film, Shared, State};
use super::{StreamerConfig, LET_GO, LOOK_EVERY};
use crate::film_file::{CacheKey, FilmFile};
use crate::film_map::FilmMap;
use crate::film_store::{self as store, Pieces, Room};
use crate::http::Url;
use crate::journal::{Journal, Kind};
use crate::link::Link;
use crate::manners::Manners;
use crate::pieces::PIECE;
use shared::bytes::{HttpOptions, SourceStats, UpstreamStats};
use shared::error::{Error, Result};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Films from the network, and everyone reading them.
#[derive(Clone)]
pub struct Streamer {
    shared: Arc<Shared>,
}

impl Streamer {
    /// Something is on its way, so it matters what the others at home are doing.
    pub fn is_downloading(&self) -> bool {
        !self.shared.lock().jobs.is_empty()
    }

    /// The router's count of the bytes that came in for the whole home, just now. It starts
    /// over at 4 GB.
    pub fn router_says(&self, count: u32) {
        let mut s = self.shared.lock();
        let clock = s.clock();
        let hurried = s.jobs.iter().any(|j| j.taken && j.why.is_urgent());
        let line = &mut s.line;
        let now = Instant::now();
        let before = line.router.replace((count, line.brought, now));
        let Some((count_before, brought_before, then)) = before else {
            return;
        };
        let secs = (now - then).as_secs_f64();
        // Too long ago to say anything about now, and it may have started over more than once.
        if secs > 5.0 {
            return;
        }
        let megabits = |bytes: u64| bytes as f64 * 8.0 / 1e6;
        let all = megabits(count.wrapping_sub(count_before) as u64);
        let ours = megabits(line.brought - brought_before);
        line.manners.router_said(clock, secs, all, ours, hurried);
        let Some(others) = line.manners.others(clock) else {
            return;
        };
        if (others - line.others_told).abs() < WORTH_TELLING {
            return;
        }
        line.others_told = others;
        let limit = line.manners.limit(clock, line.keep_up);
        let text =
            format!("the others use {others:.0} Mbps, so what can wait takes {limit:.0} at most");
        for f in s.films.values_mut() {
            f.journal.note(clock, Kind::Decision, text.clone());
        }
    }

    /// A folder that can't be written still gives a house: its films then stay in memory.
    pub fn new(cfg: StreamerConfig) -> Streamer {
        let now = Instant::now();
        let room = Room::new(cfg.dir.as_deref());
        Streamer {
            shared: Arc::new(Shared {
                cfg,
                state: Mutex::new(State {
                    began: now,
                    films: BTreeMap::new(),
                    jobs: Vec::new(),
                    room,
                    next: 0,
                    ask: false,
                    planning: false,
                    writing: false,
                    hands: 0,
                    idle: 0,
                    line: Line {
                        manners: Manners::default(),
                        keep_up: 0.0,
                        polite_from: now,
                        reply: 0.05,
                        per_hand: 40.0,
                        hello: 0.3,
                        meter: Meter::new(),
                        brought: 0,
                        router: None,
                        others_told: 0.0,
                        limit_told: 0.0,
                        fill_told: 0,
                    },
                }),
                arrived: Condvar::new(),
                think: Condvar::new(),
                work: Condvar::new(),
                write: Condvar::new(),
            }),
        }
    }

    pub fn config(&self) -> &StreamerConfig {
        &self.shared.cfg
    }

    pub fn punch_hole_supported(&self) -> bool {
        self.shared.lock().room.punch
    }

    /// The folder can hold films at all.
    pub fn disk_ok(&self) -> bool {
        self.shared.lock().room.dir.is_some()
    }

    /// How many bytes more of films to keep fit: films nobody has open make way for them.
    pub fn room_to_keep(&self) -> u64 {
        let mut s = self.shared.lock();
        let free = s.room.free().saturating_add(s.room.closed_bytes());
        free.saturating_sub(self.shared.cfg.min_free_bytes)
    }

    /// Bytes all films take on disk.
    pub fn disk_usage(&self) -> u64 {
        let s = self.shared.lock();
        let open: u64 = s.films.values().map(|f| f.pieces.disk_bytes()).sum();
        open + s.room.closed_bytes()
    }

    /// How much of a film is on disk, open or not.
    pub fn cached_bytes(&self, key: &CacheKey) -> u64 {
        let dir = {
            let s = self.shared.lock();
            if let Some(f) = s.films.values().find(|f| f.key == *key) {
                return f.pieces.disk_bytes();
            }
            s.room.dir.clone()
        };
        dir.and_then(|d| FilmFile::saved_bytes(&d, key, PIECE as usize))
            .unwrap_or_default()
    }

    /// Deletes what is here of a film nobody has open. True if there was anything.
    pub fn evict(&self, key: &CacheKey) -> bool {
        matches!(self.evict_inactive(key), Ok(Some(true)))
    }

    /// The same; None when the film is open.
    pub fn evict_inactive(&self, key: &CacheKey) -> std::io::Result<Option<bool>> {
        let stem = key.file_stem();
        let mut s = self.shared.lock();
        while s.room.busy.contains(&stem) {
            s = self.shared.wait(&self.shared.arrived, s, LOOK_EVERY);
        }
        if s.films.values().any(|f| f.key == *key) {
            return Ok(None);
        }
        self.remove_closed(s, stem).map(Some)
    }

    /// Deletes a closed film's files. That is slow disk work for a big one, done without the
    /// lock.
    fn remove_closed(&self, mut s: MutexGuard<'_, State>, stem: String) -> std::io::Result<bool> {
        let Some(dir) = s.room.dir.clone() else {
            return Ok(false);
        };
        s.room.busy.insert(stem.clone());
        drop(s);
        let removed = store::remove_files(&dir, &stem);
        let mut s = self.shared.lock();
        s.room.busy.remove(&stem);
        if removed.is_ok() {
            s.room.closed.retain(|c| c.stem != stem);
        }
        self.shared.arrived.notify_all();
        removed
    }

    /// Deletes what is here of a film, also while somebody has it open: every read of it fails
    /// from now on, and its files go once the last of them has let go.
    pub fn delete(&self, key: &CacheKey) -> std::io::Result<()> {
        loop {
            let mut s = self.shared.lock();
            if let Some(f) = s.films.values_mut().find(|f| f.key == *key) {
                (f.gone, f.kept) = (true, false);
                self.shared.ask(&mut s);
                self.shared.arrived.notify_all();
                self.shared.write.notify_one();
                return Ok(());
            }
            drop(s);
            // None: somebody opened it just now.
            if self.evict_inactive(key)?.is_some() {
                return Ok(());
            }
        }
    }

    /// Deletes every film nobody has open that isn't one of `wanted` and wasn't used for
    /// `unused` at least.
    pub fn delete_others(&self, wanted: &[CacheKey], unused: Duration) {
        let wanted: Vec<String> = wanted.iter().map(CacheKey::file_stem).collect();
        let others: Vec<String> = {
            let s = self.shared.lock();
            let closed = s.room.closed.iter();
            let old = closed.filter(|c| c.used.elapsed().is_ok_and(|t| t >= unused));
            let others = old.filter(|c| !wanted.contains(&c.stem));
            others.map(|c| c.stem.clone()).collect()
        };
        for stem in others {
            let s = self.shared.lock();
            let still = s.room.closed.iter().any(|c| c.stem == stem);
            if still && !s.room.busy.contains(&stem) {
                // What can't be deleted now stays on the list for the next time.
                let _ = self.remove_closed(s, stem);
            }
        }
    }

    /// Opens a film. One that is open already is shared, and given this opener's link.
    /// `http.halt` cancels only the readers opened through the film returned.
    pub fn open(&self, key: CacheKey, url: &str, http: HttpOptions) -> Result<Arc<OpenFilm>> {
        let link = Link::new(Url::parse(url)?, &http);
        self.open_link(key, link, http)
    }

    /// Opens a film whose link can't be had just now, when its beginning is saved here: what is
    /// saved plays, and a link is asked for (`http.renew`) until there is one. None when its
    /// beginning isn't here.
    pub fn open_saved(&self, key: CacheKey, http: HttpOptions) -> Result<Option<Arc<OpenFilm>>> {
        if self.cached_bytes(&key) == 0 {
            return Ok(None);
        }
        let film = self.open_link(key, Link::missing(&http)?, http)?;
        let begins = {
            let s = self.shared.lock();
            let f = s.films.get(&film.id);
            f.is_some_and(|f| f.pieces.held.has(0))
        };
        Ok(begins.then_some(film))
    }

    pub(crate) fn open_link(
        &self,
        key: CacheKey,
        link: Link,
        http: HttpOptions,
    ) -> Result<Arc<OpenFilm>> {
        if key.size == 0 {
            return Err(Error::unsupported("an empty file"));
        }
        let shared = &self.shared;
        let stem = key.file_stem();
        let mut s = shared.lock();
        let until = Instant::now() + LET_GO;
        let id = loop {
            if s.films.values().any(|f| f.key == key && f.gone) {
                // It was deleted, and is wanted again before everyone let go.
                if Instant::now() >= until {
                    return Err(Error::Io(std::io::ErrorKind::TimedOut.into()));
                }
                s = shared.wait(&shared.arrived, s, LOOK_EVERY);
                continue;
            }
            if let Some((&id, f)) = s.films.iter_mut().find(|(_, f)| f.key == key) {
                f.handles += 1;
                if !link.missing {
                    f.link = link;
                    f.refused = None;
                    f.not_until = None;
                }
                break id;
            }
            if s.room.busy.contains(&stem) {
                s = shared.wait(&shared.arrived, s, LOOK_EVERY);
                continue;
            }
            // Opening its files is slow disk work, done without the lock.
            s.room.busy.insert(stem.clone());
            s.room.closed.retain(|c| c.stem != stem);
            let dir = s.room.dir.clone();
            drop(s);
            let disk = dir.and_then(|d| FilmFile::open(&d, &key, PIECE as usize).ok());
            let pieces = Pieces::new(key.size, disk);
            s = shared.lock();
            s.room.busy.remove(&stem);
            shared.arrived.notify_all();
            let id = s.next_id();
            let film = Film {
                map: Arc::new(FilmMap::without_index(key.size)),
                key,
                handles: 1,
                link,
                connect_timeout: http.connect_timeout,
                patience: http.read_timeout,
                pieces,
                readers: BTreeMap::new(),
                landing: Vec::new(),
                kept: false,
                gone: false,
                not_until: None,
                failures: 0,
                trouble: None,
                refused: None,
                renewed: None,
                renewing: false,
                leaving: false,
                left: None,
                knocking: None,
                knocks: 0,
                last_byte: Instant::now(),
                journal: Journal::default(),
                stats: SourceStats::default(),
                upstream: UpstreamStats::default(),
                meter: Meter::new(),
            };
            s.films.insert(id, film);
            break id;
        };
        let film = Arc::new(OpenFilm {
            shared: shared.clone(),
            id,
            http,
        });
        shared.start(&mut s)?;
        shared.ask(&mut s);
        Ok(film)
    }

    /// Makes a film that has all arrived an ordinary file, `to`, and forgets it. False, with
    /// nothing changed, while somebody has it open or some of it is missing.
    pub fn move_out(&self, key: &CacheKey, to: &Path) -> std::io::Result<bool> {
        let stem = key.file_stem();
        let mut s = self.shared.lock();
        while s.room.busy.contains(&stem) {
            s = self.shared.wait(&self.shared.arrived, s, LOOK_EVERY);
        }
        let Some(dir) = s.room.dir.clone() else {
            return Ok(false);
        };
        if s.films.values().any(|f| f.key == *key) {
            return Ok(false);
        }
        let Some(at) = s.room.closed.iter().position(|c| c.stem == stem) else {
            return Ok(false);
        };
        let closed = s.room.closed.remove(at);
        s.room.busy.insert(stem.clone());
        drop(s);
        let moved = store::move_out(&dir, key, to);
        let mut s = self.shared.lock();
        s.room.busy.remove(&stem);
        if !matches!(moved, Ok(true)) {
            s.room.closed.push(closed);
        }
        self.shared.arrived.notify_all();
        moved
    }

    /// Waits until a film's last bytes are written and its files are let go. True if they are.
    pub fn wait_closed(&self, key: &CacheKey, most: Duration) -> bool {
        let until = Instant::now() + most;
        let mut s = self.shared.lock();
        while s.films.values().any(|f| f.key == *key) {
            if Instant::now() >= until {
                return false;
            }
            s = self
                .shared
                .wait(&self.shared.arrived, s, Duration::from_millis(20));
        }
        true
    }
}
