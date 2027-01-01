//! What all the threads share behind the one lock: the films open, who reads them, and the
//! downloads under way.

use super::line::{Line, Meter};
use super::think::think;
use super::{StreamerConfig, NEARBY};
use crate::film_file::CacheKey;
use crate::film_map::FilmMap;
use crate::film_store::{self as store, Pieces, Room};
use crate::http::Kept;
use crate::journal::{Journal, Kind};
use crate::link::Link;
use crate::pieces::{Piece, PIECE};
use crate::planner::Why;
use shared::bytes::{SourceStats, UpstreamStats, Who};
use shared::error::{Error, Result};
use std::collections::BTreeMap;
use std::net::TcpStream;
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A player with less than this many seconds of film is nearly out of it ...
const SHORT: f64 = 5.0;
/// ... but not in the first moments after Play or a jump: then it is only filling up.
const SETTLED: Duration = Duration::from_secs(5);

pub(crate) struct Shared {
    pub cfg: StreamerConfig,
    pub(super) state: Mutex<State>,
    /// Something arrived, or a reader has to look again.
    pub arrived: Condvar,
    /// The Planner has something to think about.
    pub think: Condvar,
    /// There is an order nobody carries out yet.
    pub work: Condvar,
    /// The writer has something to do.
    pub write: Condvar,
}

pub(crate) struct State {
    pub(super) began: Instant,
    pub films: BTreeMap<u64, Film>,
    pub jobs: Vec<Job>,
    pub room: Room,
    pub(super) next: u64,
    /// The Planner should look again.
    pub ask: bool,
    pub(super) planning: bool,
    pub writing: bool,
    pub hands: usize,
    pub idle: usize,
    pub line: Line,
}

/// A download.
pub(crate) struct Job {
    pub id: u64,
    pub film: u64,
    pub pieces: Range<Piece>,
    pub why: Why,
    pub taken: bool,
    /// The open connection it gets, or none for a new one.
    pub kept: Option<Kept>,
    pub sock: Option<TcpStream>,
    /// When its connection last showed a sign of life.
    pub sign: Instant,
    pub(super) quiet: bool,
}

/// A film somebody has open.
pub(crate) struct Film {
    pub key: CacheKey,
    pub handles: usize,
    pub link: Link,
    pub connect_timeout: Duration,
    pub(super) patience: Duration,
    pub(super) map: Arc<FilmMap>,
    pub pieces: Pieces,
    pub(super) readers: BTreeMap<u64, Seat>,
    pub(super) landing: Vec<Range<Piece>>,
    /// All of it stays.
    pub kept: bool,
    /// Deleted while somebody had it open: reads fail, and its files go when they let go.
    pub gone: bool,
    /// TorBox was busy: ask again then.
    pub not_until: Option<Instant>,
    /// How often in a row it went wrong.
    pub failures: u32,
    pub trouble: Option<String>,
    /// The server refused for good, a moment ago.
    pub refused: Option<(Error, Instant)>,
    /// When a new link was last asked for, unless the internet was out.
    pub renewed: Option<Instant>,
    pub renewing: bool,
    /// Its server is dead, and a new link is on its way.
    pub leaving: bool,
    /// When that was last tried.
    pub left: Option<Instant>,
    /// Since when its server has been asked without sending a byte.
    pub knocking: Option<Instant>,
    /// How often another connection was tried in that time.
    pub knocks: u32,
    pub last_byte: Instant,
    pub journal: Journal,
    pub stats: SourceStats,
    pub upstream: UpstreamStats,
    pub meter: Meter,
}

/// One reader of a film.
pub(super) struct Seat {
    pub(super) who: Who,
    /// Where it reads on from, in order.
    pub(super) at: Option<u64>,
    /// The piece it asked for last.
    pub(super) asked: Option<Piece>,
    /// Where it began reading in order, and when: its viewer can't be further than this long
    /// after there, whatever has been read since.
    pub(super) began: (u64, Instant),
    /// What its viewer said last: the second on screen, whether it moves, and when.
    pub(super) viewer: Option<(f64, bool, Instant)>,
    /// Where its last read ended: reading on from there twice is reading in order.
    pub(super) ended: Option<u64>,
    pub(super) interrupts: u64,
    pub(super) cancelled: bool,
    pub(super) stats: SourceStats,
}

impl State {
    /// Seconds since the house opened.
    pub fn clock(&self) -> f64 {
        self.began.elapsed().as_secs_f64()
    }

    pub fn next_id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    pub fn note(&mut self, film: u64, kind: Kind, text: impl Into<String>) {
        let clock = self.clock();
        if let Some(f) = self.films.get_mut(&film) {
            f.journal.note(clock, kind, text);
        }
    }
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn wait<'a>(
        &self,
        on: &Condvar,
        s: MutexGuard<'a, State>,
        most: Duration,
    ) -> MutexGuard<'a, State> {
        on.wait_timeout(s, most)
            .unwrap_or_else(|p| p.into_inner())
            .0
    }

    /// Has the Planner look again.
    pub fn ask(&self, s: &mut State) {
        s.ask = true;
        self.think.notify_one();
    }

    pub(super) fn start(self: &Arc<Self>, s: &mut State) -> Result<()> {
        let spawn = |name: &str, run: fn(Arc<Shared>)| {
            let shared = self.clone();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || run(shared))
                .map_err(Error::Io)
        };
        if !s.planning {
            spawn("film-planner", think)?;
            s.planning = true;
        }
        if !s.writing {
            spawn("film-store", store::writer)?;
            s.writing = true;
        }
        Ok(())
    }
}

/// Where a read found its bytes.
pub(super) enum Found {
    Disk(Arc<store::Disk>, usize, u64),
    Copied(usize),
    Nothing,
}

impl Film {
    /// Seconds of film a reader's viewer surely has and hasn't watched yet.
    pub(super) fn lead(&self, r: &Seat) -> f64 {
        let (Who::Watching, Some(at), true) = (r.who, r.at, self.map.has_index()) else {
            return 0.0;
        };
        // What was said before a jump is about the old place. Without a word the film surely
        // began no earlier than its reading, and has been playing since.
        let said = r.viewer.filter(|(_, _, when)| *when >= r.began.1);
        let from = (self.map.time_at(r.began.0), true, r.began.1);
        let (on_screen, moving, when) = said.unwrap_or(from);
        let since = when.elapsed().as_secs_f64();
        let on_screen = on_screen + if moving { since } else { 0.0 };
        (self.map.time_at(at) - on_screen).max(0.0)
    }

    /// Whether a reader's viewer has said that hardly any film is left there, other than just
    /// after beginning somewhere.
    pub(super) fn runs_short(&self, r: &Seat) -> bool {
        let said = r.viewer.is_some_and(|(_, _, when)| when >= r.began.1);
        said && r.began.1.elapsed() >= SETTLED && self.map.has_index() && self.lead(r) < SHORT
    }

    pub(super) fn find(&self, at: u64, buf: &mut [u8]) -> Found {
        let piece = (at / PIECE) as Piece;
        if self.pieces.on_disk.has(piece) {
            if let Some(disk) = &self.pieces.disk {
                let last = ((at + buf.len() as u64 - 1) / PIECE) as Piece;
                let here = (piece..=last).take_while(|&p| self.pieces.on_disk.has(p));
                let end = (piece as u64 + here.count() as u64) * PIECE;
                let n = (end - at).min(buf.len() as u64) as usize;
                return Found::Disk(disk.clone(), n, self.pieces.drops);
            }
        }
        match self.pieces.read_memory(at, buf) {
            0 => Found::Nothing,
            n => Found::Copied(n),
        }
    }

    /// A reader is at `at`. True when that changes what is needed.
    pub(super) fn moved(&mut self, reader: u64, at: u64, read: usize) -> bool {
        let Some(r) = self.readers.get_mut(&reader) else {
            return false;
        };
        let piece = (at / PIECE) as Piece;
        let mut news = r.asked.replace(piece) != Some(piece);
        let in_order = match r.at {
            Some(here) => at + NEARBY >= here && at <= here + NEARBY,
            None => false,
        };
        if in_order || (read > 0 && r.ended == Some(at)) {
            let end = at + read as u64;
            if r.at.is_none() {
                r.began = (at, Instant::now());
            }
            news |= r.at.is_none_or(|a| a / PIECE != end / PIECE);
            r.at = Some(end);
        }
        if read > 0 {
            r.ended = Some(at + read as u64);
            if matches!(r.who, Who::Watching) {
                self.pieces.watched(piece);
            }
        }
        news
    }
}
