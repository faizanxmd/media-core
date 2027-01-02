//! A film somebody has open ([`OpenFilm`]), and each one reading it ([`FilmReader`]).

use super::state::{Film, Found, Seat, Shared};
use super::{Coverage, NEARBY, TELL_EVERY};
use crate::fetcher;
use crate::film_map::{self, FilmMap, KeyPicture};
use crate::journal::{self, Kind};
use crate::pieces::{Piece, PIECE};
use shared::bytes::{ByteSource, HttpOptions, SourceStats, UpstreamEvent, Who};
use shared::error::{Error, Result};
use shared::time::Us;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A film, open. When the last of these goes, nothing more is fetched for it, and what has
/// arrived is kept.
pub struct OpenFilm {
    pub(super) shared: Arc<Shared>,
    pub(super) id: u64,
    pub(super) http: HttpOptions,
}

impl Drop for OpenFilm {
    fn drop(&mut self) {
        let mut s = self.shared.lock();
        if let Some(f) = s.films.get_mut(&self.id) {
            f.handles -= 1;
        }
        self.shared.ask(&mut s);
        self.shared.write.notify_one();
    }
}

impl OpenFilm {
    /// Runs `f` on this film. It is there as long as this is.
    fn with<T>(&self, f: impl FnOnce(&mut Film, f64) -> T) -> Option<T> {
        let mut s = self.shared.lock();
        let clock = s.clock();
        s.films.get_mut(&self.id).map(|film| f(film, clock))
    }

    /// The film's size.
    pub fn size(&self) -> u64 {
        self.with(|f, _| f.key.size).unwrap_or(0)
    }

    /// A reader. Any number may read at once, each for its own reason.
    pub fn reader(self: &Arc<Self>, who: Who) -> Arc<FilmReader> {
        let mut s = self.shared.lock();
        let id = s.next_id();
        if let Some(f) = s.films.get_mut(&self.id) {
            let seat = Seat {
                who,
                at: None,
                asked: None,
                began: (0, Instant::now()),
                viewer: None,
                ended: None,
                interrupts: 0,
                cancelled: false,
                stats: SourceStats::default(),
            };
            f.readers.insert(id, seat);
        }
        drop(s);
        let reader = Arc::new(FilmReader {
            film: self.clone(),
            id,
            tell: Mutex::default(),
        });
        if let Some(halt) = &self.http.halt {
            let weak: std::sync::Weak<dyn ByteSource> = Arc::downgrade(&reader) as _;
            halt.watch_source(weak);
        }
        reader
    }

    /// What the film's own index says: where its key pictures are. `scrub_pictures`: fetch
    /// the ones the scrub bar shows. Without this a film is simply read in order.
    pub fn set_index(&self, pictures: Vec<KeyPicture>, seconds: f64, scrub_pictures: bool) {
        if pictures.is_empty() || seconds.is_nan() || seconds <= 0.0 {
            return;
        }
        let map = Arc::new(FilmMap::new(pictures, self.size(), seconds, scrub_pictures));
        self.with(|f, _| {
            f.map = map;
        });
        self.shared.ask(&mut self.shared.lock());
    }

    /// Someone's finger rests on the scrub bar: these bytes (offset, length) are where letting
    /// go would land. They replace the last ones; none when it is over.
    pub fn landing(&self, ranges: &[(u64, u64)]) {
        let landing = ranges
            .iter()
            .map(|&(at, len)| film_map::pieces(at..at + len))
            .collect();
        self.with(|f, _| f.landing = landing);
        self.shared.ask(&mut self.shared.lock());
    }

    /// The film is here to stay: nothing of it is dropped, and it doesn't count towards the
    /// most that films may take. (`Who::Keeping` is what has the rest of it fetched.)
    pub fn keep(&self, kept: bool) {
        self.with(|f, _| f.kept = kept);
        self.shared.ask(&mut self.shared.lock());
    }

    /// Nobody else has it open.
    pub fn is_alone(&self) -> bool {
        self.with(|f, _| f.handles == 1).unwrap_or(true)
    }

    /// It was deleted.
    pub fn is_gone(&self) -> bool {
        self.with(|f, _| f.gone).unwrap_or(true)
    }

    /// Why nothing more comes, when the server said no.
    pub fn refused(&self) -> Option<String> {
        self.with(|f, _| f.refused.as_ref().map(|(e, _)| e.to_string()))?
    }

    pub fn coverage(&self) -> Coverage {
        let s = self.shared.lock();
        let Some(f) = s.films.get(&self.id) else {
            return Coverage::default();
        };
        let resting = s.room.resting_until.is_some_and(|t| Instant::now() < t);
        Coverage {
            cached_bytes: f.pieces.disk_bytes(),
            total_bytes: f.key.size,
            mem_bytes: f.pieces.memory_bytes(),
            disk_degraded: f.pieces.disk.is_none() || resting,
        }
    }
}

/// One reader of a film.
pub struct FilmReader {
    film: Arc<OpenFilm>,
    id: u64,
    /// Told while a read waits long.
    tell: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl Drop for FilmReader {
    fn drop(&mut self) {
        self.film.with(|f, _| f.readers.remove(&self.id));
        self.film.shared.ask(&mut self.film.shared.lock());
    }
}

impl FilmReader {
    fn seat(&self, f: impl FnOnce(&mut Seat)) {
        self.film
            .with(|film, _| film.readers.get_mut(&self.id).map(f));
        self.film.shared.ask(&mut self.film.shared.lock());
        self.film.shared.arrived.notify_all();
    }
}

impl ByteSource for FilmReader {
    fn len(&self) -> Option<u64> {
        Some(self.film.size())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let shared = &self.film.shared;
        let began = Instant::now();
        let mut interrupts = None;
        let mut waited = false;
        let mut told = began;
        let mut s = shared.lock();
        loop {
            let Some(f) = s.films.get_mut(&self.film.id) else {
                return Err(Error::Cancelled);
            };
            let Some(seat) = f.readers.get(&self.id) else {
                return Err(Error::Cancelled);
            };
            if seat.cancelled || *interrupts.get_or_insert(seat.interrupts) != seat.interrupts {
                return Err(Error::Cancelled);
            }
            if f.gone {
                return Err(Error::Refused("no such file".into()));
            }
            if offset >= f.key.size || buf.is_empty() {
                return Ok(0);
            }
            let want = (f.key.size - offset).min(buf.len() as u64) as usize;
            let found = f.find(offset, &mut buf[..want]);
            let (n, from_disk) = match found {
                Found::Copied(n) => (n, false),
                Found::Disk(disk, n, drops) => {
                    drop(s);
                    let read = disk.read(offset, &mut buf[..n]);
                    s = shared.lock();
                    let Some(f) = s.films.get_mut(&self.film.id) else {
                        return Err(Error::Cancelled);
                    };
                    match read {
                        Ok(()) if f.pieces.drops == drops => (n, true),
                        // Something was dropped meanwhile: perhaps this.
                        Ok(()) => continue,
                        Err(_) => {
                            f.pieces.lost((offset / PIECE) as Piece);
                            shared.ask(&mut s);
                            continue;
                        }
                    }
                }
                Found::Nothing => {
                    if let Some((e, _)) = &f.refused {
                        return Err(e.again());
                    }
                    if began.elapsed() >= f.patience && f.last_byte.elapsed() >= f.patience {
                        let why = f.trouble.clone();
                        let why = why.unwrap_or_else(|| "no data from the server".into());
                        let kind = std::io::ErrorKind::TimedOut;
                        return Err(Error::Io(std::io::Error::new(kind, why)));
                    }
                    waited = true;
                    if f.moved(self.id, offset, 0) {
                        shared.ask(&mut s);
                    }
                    s = shared.wait(&shared.arrived, s, Duration::from_millis(500));
                    if told.elapsed() >= TELL_EVERY {
                        told = Instant::now();
                        drop(s);
                        if let Some(tell) = &*self.tell.lock().unwrap_or_else(|p| p.into_inner()) {
                            tell();
                        }
                        s = shared.lock();
                    }
                    continue;
                }
            };
            let Some(f) = s.films.get_mut(&self.film.id) else {
                return Err(Error::Cancelled);
            };
            if let Some(r) = f.readers.get_mut(&self.id) {
                let st = &mut r.stats;
                *(if waited {
                    &mut st.cache_misses
                } else {
                    &mut st.cache_hits
                }) += 1;
                *(if from_disk {
                    &mut st.disk_bytes
                } else {
                    &mut st.mem_bytes
                }) += n as u64;
            }
            if f.moved(self.id, offset, n) {
                shared.ask(&mut s);
            }
            return Ok(n);
        }
    }

    fn will_read(&self, offset: u64) {
        self.film.with(|f, clock| {
            let Some(r) = f.readers.get_mut(&self.id) else {
                return;
            };
            let from = r.at.replace(offset);
            r.asked = None;
            r.began = (offset, Instant::now());
            let far = from.is_none_or(|a| a.abs_diff(offset) > NEARBY);
            if r.who == Who::Watching && far && f.map.has_index() {
                f.journal.turn_page();
                let to = journal::place(f.map.time_at(offset));
                f.journal.note(clock, Kind::Viewer, format!("on to {to}"));
            }
        });
        self.film.shared.ask(&mut self.film.shared.lock());
    }

    fn reads_as(&self, who: Who) {
        self.seat(|r| {
            if r.who != who {
                r.who = who;
                r.began.1 = Instant::now();
            }
        });
    }

    fn viewer_at(&self, at: Us, moving: bool) {
        self.seat(|r| r.viewer = Some((at.0 as f64 / 1e6, moving, Instant::now())));
    }

    fn outage(&self) -> Option<Us> {
        let until = |f: &mut Film, _| {
            let silent = f.knocking.is_some_and(|t| t.elapsed() > fetcher::DEAD);
            let at = f
                .readers
                .get(&self.id)?
                .at
                .filter(|_| silent && f.map.has_index())?;
            let here = (at / PIECE) as Piece;
            let gap = f.pieces.held.next_missing(here..f.map.pieces())?;
            let until = f.map.time_at((gap as u64 * PIECE).max(at));
            Some(Us((until * 1e6) as i64))
        };
        self.film.with(until)?
    }

    fn tell_waits(&self, tell: Box<dyn Fn() + Send + Sync>) {
        *self.tell.lock().unwrap_or_else(|p| p.into_inner()) = Some(tell);
    }

    fn cancel(&self) {
        self.seat(|r| r.cancelled = true);
    }

    fn interrupt(&self) {
        self.seat(|r| {
            r.interrupts += 1;
            r.asked = None;
        });
    }

    fn stats(&self) -> SourceStats {
        let own = |f: &mut Film, _| {
            let mut st = f
                .readers
                .get(&self.id)
                .map_or_else(Default::default, |r| r.stats);
            st.bytes_in = f.stats.bytes_in;
            st.net_bytes = f.stats.net_bytes;
            st.reconnects = f.stats.reconnects;
            st.rate = f.meter.rate() as u64;
            st.cached = f.pieces.memory_bytes();
            st.upstream = Some(f.upstream);
            st
        };
        self.film.with(own).unwrap_or_default()
    }

    fn upstream_events(&self, since: u64) -> (Vec<UpstreamEvent>, u64, u64) {
        let s = self.film.shared.lock();
        let began = s.began;
        let Some(f) = s.films.get(&self.film.id) else {
            return (Vec::new(), since, 0);
        };
        if since == u64::MAX {
            return (Vec::new(), f.journal.written(), 0);
        }
        let (entries, lost) = f.journal.since(since);
        let events = entries
            .map(|e| UpstreamEvent {
                seq: e.number,
                at: began + Duration::from_secs_f64(e.clock),
                kind: match e.kind {
                    Kind::Viewer => "viewer",
                    Kind::Decision => "decision",
                    Kind::Trouble => "trouble",
                },
                detail: e.text.clone(),
            })
            .collect();
        (events, f.journal.written(), lost)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Streamer, StreamerConfig};
    use super::*;
    use crate::film_file::CacheKey;

    #[test]
    fn what_the_viewer_says_goes_before_what_we_would_guess() {
        const MB: u64 = 1 << 20;
        let streamer = Streamer::new(StreamerConfig::in_memory(1 << 20));
        let nowhere = "http://127.0.0.1:1/film";
        let key = CacheKey::new("a film", 100 * MB);
        let film = streamer.open(key, nowhere, HttpOptions::default()).unwrap();
        // A key picture every second, a MB each.
        let pictures = (0..100).map(|s| KeyPicture {
            at: s as f64,
            head: s * MB,
            byte: s * MB,
        });
        film.set_index(pictures.collect(), 100.0, false);
        let r = film.reader(Who::Watching);
        let lead = || film.with(|f, _| f.lead(&f.readers[&r.id])).unwrap();
        let about = |s: f64| {
            let lead = lead();
            assert!((s - 0.2..=s).contains(&lead), "{lead} s, not {s}");
        };

        r.will_read(20 * MB);
        film.with(|f, _| f.moved(r.id, 20 * MB, 30 << 20));
        about(30.0);
        // Playing for this long already, as far as we can tell.
        film.with(|f, _| {
            f.readers.get_mut(&r.id).unwrap().began.1 -= Duration::from_secs(25);
        });
        about(5.0);
        // But it was paused, near the start.
        r.viewer_at(Us::from_secs(22), false);
        about(28.0);
        r.viewer_at(Us::from_secs(30), true);
        about(20.0);
        // Nearly out of film, whether it moves or has stopped for more.
        let short = || film.with(|f, _| f.runs_short(&f.readers[&r.id])).unwrap();
        assert!(!short());
        r.viewer_at(Us::from_secs(46), false);
        assert!(short());
        // After a jump that is about another place.
        r.will_read(70 * MB);
        film.with(|f, _| f.moved(r.id, 70 * MB, 10 << 20));
        about(10.0);
        assert!(!short());
    }
}
