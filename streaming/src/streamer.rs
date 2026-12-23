//! Every film that comes over the network, for everyone in the house at once.
//!
//! A reader only says what it needs and gets it from the Film Store (`film_store`), as if the film
//! were a file on this disk. What isn't there yet it waits for. One Planner (`planner`) decides
//! for all of them what is fetched next and what is dropped; the Fetcher's hands (`fetcher`)
//! bring it; and each film's Journal says what was decided and why.
//!
//! There is one lock, and nothing slow is done while holding it.

use crate::fetcher;
use crate::film_file::{CacheKey, FilmFile};
use crate::film_map::{self, FilmMap};
use crate::film_store::{self as store, Pieces, Room};
use crate::http::{asked_lately, Kept, Url};
use crate::journal::{self, Journal, Kind};
use crate::link::Link;
use crate::manners::Manners;
use crate::pieces::{Piece, PIECE};
use crate::planner::{self as decide, Coming, Order, Reader, Why, BIGGEST_BITE};
use shared::bytes::{
    abort, ByteSource, HttpOptions, SourceStats, UpstreamEvent, UpstreamStats, Who,
};
use shared::error::{Error, Result};
use shared::time::Us;
use std::collections::BTreeMap;
use std::net::TcpStream;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::film_map::KeyPicture;

/// While something is on its way, the Planner looks at least this often.
const LOOK_EVERY: Duration = Duration::from_millis(250);
/// A download with nothing arriving for this long is quiet: at least, and at most.
const QUIET: (f64, f64) = (1.0, 3.0);
/// The same, at most, while nothing comes at all.
const QUIET_AT_MOST: f64 = 4.0;
/// When nothing at all has come for this long, a film's server counts as silent.
const SILENT: Duration = Duration::from_secs(1);
/// A read that waits says so this often.
const TELL_EVERY: Duration = Duration::from_secs(2);
/// A film the server refused is asked for again after this, if anyone still wants it.
const REFUSED_FOR: Duration = Duration::from_secs(10);
/// A deleted film's last readers are gone after this at most.
const LET_GO: Duration = Duration::from_secs(10);
/// A read this far from the last one is a look elsewhere (an index), not reading on.
const NEARBY: u64 = 8 << 20;

#[derive(Clone, Debug)]
pub struct StreamerConfig {
    /// Where films are kept. None: in memory only.
    pub dir: Option<PathBuf>,
    /// The most the films there may take.
    pub max_bytes: u64,
    /// Never write when the disk would have less than this free.
    pub min_free_bytes: u64,
    /// How much film is held in memory when it can't go to disk.
    pub memory: usize,
    /// How many downloads run at once.
    pub hands: usize,
    /// The most of them for one film.
    pub hands_per_film: usize,
    /// How often one server may be asked for something within a minute.
    pub requests_a_minute: usize,
}

/// Asked more than some 300 times a minute, whatever for, TorBox's servers shut a home out for an
/// hour. (Someone measured it; TorBox doesn't say so.)
const REQUESTS_A_MINUTE: usize = 240;

impl StreamerConfig {
    pub fn new(dir: impl Into<PathBuf>) -> StreamerConfig {
        StreamerConfig {
            dir: Some(dir.into()),
            max_bytes: 32 << 30,
            min_free_bytes: 4 << 30,
            memory: 96 << 20,
            hands: 6,
            // What TorBox asks for.
            hands_per_film: 4,
            requests_a_minute: REQUESTS_A_MINUTE,
        }
    }

    pub fn in_memory(memory: usize) -> StreamerConfig {
        StreamerConfig {
            dir: None,
            max_bytes: 0,
            min_free_bytes: 0,
            memory,
            hands: 4,
            hands_per_film: 4,
            requests_a_minute: REQUESTS_A_MINUTE,
        }
    }
}

/// How much of a film is here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// On disk.
    pub cached_bytes: u64,
    pub total_bytes: u64,
    pub mem_bytes: u64,
    /// The disk failed or is full; films play on from memory.
    pub disk_degraded: bool,
}

pub(crate) struct Shared {
    pub cfg: StreamerConfig,
    state: Mutex<State>,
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
    began: Instant,
    pub films: BTreeMap<u64, Film>,
    pub jobs: Vec<Job>,
    pub room: Room,
    next: u64,
    /// The Planner should look again.
    pub ask: bool,
    planning: bool,
    pub writing: bool,
    pub hands: usize,
    pub idle: usize,
    pub line: Line,
}

/// What we know of the home line.
pub(crate) struct Line {
    pub manners: Manners,
    /// The least polite downloading may slow to now (Mbps), for the films to keep up.
    pub keep_up: f64,
    /// When what can wait may next take from the line.
    pub polite_from: Instant,
    /// How long a reply usually takes, in seconds, and how fast one connection is, in Mbps.
    pub reply: f64,
    pub per_hand: f64,
    /// How long a new connection takes until its first reply, in seconds.
    pub hello: f64,
    pub meter: Meter,
    /// Film bytes since the house opened.
    pub brought: u64,
    /// What the router said last, what we had brought by then, and when.
    router: Option<(u32, u64, Instant)>,
    /// What the others used when a journal last said so.
    others_told: f64,
    /// The limit a journal last gave because replies got slower.
    pub limit_told: f64,
}

impl Line {
    /// Counts `bytes` that came, and says how long something that can wait has to wait before it
    /// takes more. What is urgent doesn't wait, but it leaves less of the line for the rest.
    pub fn turn(&mut self, clock: f64, bytes: usize) -> Duration {
        let mbps = self.manners.limit(clock, self.keep_up);
        let took = Duration::from_secs_f64(bytes as f64 * 8.0 / 1e6 / mbps);
        let now = Instant::now();
        self.polite_from = (self.polite_from.max(now) + took).min(now + OWED);
        self.polite_from - now
    }
}

/// Bytes over about the last second.
pub(crate) struct Meter {
    since: Instant,
    bytes: u64,
    rate: f64,
}

impl Meter {
    fn new() -> Meter {
        Meter {
            since: Instant::now(),
            bytes: 0,
            rate: 0.0,
        }
    }

    pub fn add(&mut self, bytes: usize) {
        let secs = self.since.elapsed().as_secs_f64();
        if secs > 0.5 {
            // After a pause this counts from when bytes came again.
            self.rate = if secs > 3.0 {
                0.0
            } else {
                self.bytes as f64 / secs
            };
            self.since = Instant::now();
            self.bytes = 0;
        }
        self.bytes += bytes as u64;
    }

    /// Bytes a second.
    pub fn rate(&self) -> f64 {
        let old = self.since.elapsed().as_secs_f64() > 3.0;
        if old {
            0.0
        } else {
            self.rate
        }
    }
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
    quiet: bool,
}

/// A film somebody has open.
pub(crate) struct Film {
    pub key: CacheKey,
    pub handles: usize,
    pub link: Link,
    pub connect_timeout: Duration,
    patience: Duration,
    map: Arc<FilmMap>,
    pub pieces: Pieces,
    readers: BTreeMap<u64, Seat>,
    landing: Vec<Range<Piece>>,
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
struct Seat {
    who: Who,
    /// Where it reads on from, in order.
    at: Option<u64>,
    /// The piece it asked for last.
    asked: Option<Piece>,
    /// Where it began reading in order, and when: its viewer can't be further than this long
    /// after there, whatever has been read since.
    began: (u64, Instant),
    /// What its viewer said last: the second on screen, whether it moves, and when.
    viewer: Option<(f64, bool, Instant)>,
    /// Where its last read ended: reading on from there twice is reading in order.
    ended: Option<u64>,
    interrupts: u64,
    cancelled: bool,
    stats: SourceStats,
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

    fn start(self: &Arc<Self>, s: &mut State) -> Result<()> {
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

/// What is urgent holds up what can wait by this much at most, once it is done.
const OWED: Duration = Duration::from_secs(1);
/// The others at home using this much more or less is worth a line in the journal (Mbps).
pub(crate) const WORTH_TELLING: f64 = 10.0;

/// The Planner's thread: looks, asks what now, and hands out the orders. It ends when no film
/// is open.
fn think(shared: Arc<Shared>) {
    let mut s = shared.lock();
    loop {
        while !s.ask {
            if s.films.is_empty() {
                s.planning = false;
                return;
            }
            // Whoever has to hold back may go on before long.
            let calm = s.jobs.is_empty()
                && s.films.values().all(|f| {
                    f.not_until.is_none()
                        && asked_lately(&f.link.url) * 2 < shared.cfg.requests_a_minute
                });
            let most = if calm {
                Duration::from_secs(2)
            } else {
                LOOK_EVERY
            };
            let began = Instant::now();
            s = shared.wait(&shared.think, s, most);
            if began.elapsed() >= most {
                break;
            }
        }
        s.ask = false;
        look(&shared, &mut s);
    }
}

fn look(shared: &Arc<Shared>, s: &mut State) {
    let now = Instant::now();
    let quiet_after = (s.line.reply * 3.0).clamp(QUIET.0, QUIET.1);
    for (id, f) in &mut s.films {
        let mut asking = s
            .jobs
            .iter()
            .filter(|j| j.film == *id && j.taken)
            .peekable();
        if asking.peek().is_some() {
            // A server can also die in the middle of its replies.
            if let Some(last) = asking
                .map(|j| j.sign)
                .max()
                .filter(|t| t.elapsed() > SILENT)
            {
                f.knocking.get_or_insert(last);
            }
            shared.leave_if_dead(*id, f);
        } else if f.not_until.is_none() {
            // Nobody is asking, and nobody is about to ask again.
            (f.knocking, f.knocks) = (None, 0);
        }
    }
    let mut went_quiet = Vec::new();
    for j in &mut s.jobs {
        // While nothing comes at all, each further try waits longer than the last: a server in
        // trouble isn't helped by more and more connections, and may shut us out for them.
        let knocks = s.films.get(&j.film).map_or(0, |f| f.knocks);
        let patience = (quiet_after * f64::from(1u32 << knocks.min(2))).min(QUIET_AT_MOST);
        // Once quiet it stays so until something arrives.
        let after = if j.quiet { quiet_after } else { patience };
        let quiet = j.taken && now.duration_since(j.sign).as_secs_f64() > after;
        if quiet && !j.quiet {
            went_quiet.push(j.film);
        }
        j.quiet = quiet;
    }
    for film in &went_quiet {
        if let Some(f) = s.films.get_mut(film) {
            f.upstream.timeouts += 1;
        }
    }
    went_quiet.sort_unstable();
    went_quiet.dedup();
    for film in &went_quiet {
        if let Some(f) = s.films.get_mut(film) {
            f.knocks += 1;
        }
    }

    let space = store::space(shared, s);
    let ids: Vec<u64> = s.films.keys().copied().collect();
    let readers: Vec<Vec<Reader>> = s
        .films
        .values()
        .map(|f| {
            let seats = f.readers.values().filter(|r| !r.cancelled && !f.gone);
            seats
                .map(|r| Reader {
                    who: r.who,
                    at: r.at,
                    asked: r.asked,
                    lead: f.lead(r),
                })
                .collect()
        })
        .collect();
    for f in s.films.values_mut() {
        f.not_until = f.not_until.filter(|t| *t > now);
        let refused = f.refused.take();
        f.refused = refused.filter(|(_, t)| t.elapsed() < REFUSED_FOR);
    }
    let films: Vec<decide::Film> = s
        .films
        .values()
        .zip(&readers)
        .map(|(f, readers)| decide::Film {
            map: &f.map,
            held: &f.pieces.held,
            loose: if space.on_disk && s.room.punch {
                &f.pieces.held
            } else {
                &f.pieces.in_memory
            },
            readers,
            landing: if f.gone { &[] } else { &f.landing },
            kept: f.kept,
            whole: f.kept || !space.on_disk || f.key.size <= shared.cfg.max_bytes,
            not_now: f.not_until.is_some() || f.refused.is_some(),
            open: Kept::count(&f.link.url),
            asked: asked_lately(&f.link.url) as f64 / shared.cfg.requests_a_minute as f64,
        })
        .collect();
    let coming: Vec<Coming> = s
        .jobs
        .iter()
        .map(|j| Coming {
            order: Order {
                // A film closed meanwhile is no longer in the list: nobody wants it.
                film: ids.binary_search(&j.film).unwrap_or(usize::MAX),
                pieces: j.pieces.clone(),
                why: j.why,
            },
            quiet: j.quiet,
        })
        .collect();
    // Waiting for a reply should take a fifth of a download's time, not most of it.
    let in_time = |secs: f64| secs * s.line.per_hand * 1e6 / 8.0 / PIECE as f64;
    let bite = in_time(s.line.reply) * 4.0;
    let meanwhile = in_time(s.line.hello).ceil();
    let plan = decide::plan(&decide::Home {
        films: &films,
        coming: &coming,
        hands: shared.cfg.hands,
        hands_per_film: shared.cfg.hands_per_film,
        // Two are enough while replies are quick; waiting for slow ones takes more.
        fill: 2 + (s.line.reply / 0.06).ceil() as usize,
        room: space.free,
        closed: space.closed,
        good_bite: (bite as Piece).clamp(1, BIGGEST_BITE),
        meanwhile: (meanwhile as Piece).clamp(1, BIGGEST_BITE),
    });
    let in_hand: Vec<f64> = films
        .iter()
        .map(|f| {
            let watching = f.readers.iter().filter(|r| r.who == Who::Watching);
            watching
                .filter_map(|r| Some(r.lead + decide::in_hand_at(f, r.at?)))
                .fold(f64::INFINITY, f64::min)
        })
        .collect();

    s.line.keep_up = plan.keep_up;
    for (job, why) in s.jobs.iter_mut().zip(&plan.now_for) {
        job.why = why.unwrap_or(job.why);
    }
    for (i, end) in plan.cut_short {
        s.jobs[i].pieces.end = end;
    }
    for &i in plan.call_off.iter().rev() {
        if let Some(sock) = s.jobs.remove(i).sock {
            abort(&sock);
        }
    }
    let dropped = !plan.drop.is_empty();
    for (film, piece) in plan.drop {
        if let Some(f) = s.films.get_mut(&ids[film]) {
            f.pieces.drop_piece(piece);
        }
    }
    if dropped {
        shared.write.notify_one();
    }
    let clock = s.clock();
    for order in plan.fetch {
        let film = ids[order.film];
        let id = s.next_id();
        let again = s
            .jobs
            .iter()
            .any(|j| j.film == film && j.quiet && j.pieces.contains(&order.pieces.start));
        let mut kept = None;
        if let Some(f) = s.films.get_mut(&film) {
            // The last open one is for whoever jumps next: what can wait opens another.
            let leave = usize::from(order.why > Why::Landing);
            if !again && Kept::count(&f.link.url) > leave {
                kept = Kept::claim(&f.link.url);
            }
            f.journal.fetching(clock, order.why, in_hand[order.film]);
            if again {
                f.upstream.fallbacks += 1;
                let text = "a connection went quiet, so another tries the same pieces";
                f.journal.note(clock, Kind::Trouble, text);
            }
        }
        s.jobs.push(Job {
            id,
            film,
            pieces: order.pieces,
            why: order.why,
            taken: false,
            kept,
            sock: None,
            sign: now,
            quiet: false,
        });
        fetcher::call_a_hand(shared, s);
    }
}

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
                f.link = link;
                f.refused = None;
                f.not_until = None;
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

/// A film, open. When the last of these goes, nothing more is fetched for it, and what has
/// arrived is kept.
pub struct OpenFilm {
    shared: Arc<Shared>,
    id: u64,
    http: HttpOptions,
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

/// Where a read found its bytes.
enum Found {
    Disk(Arc<store::Disk>, usize, u64),
    Copied(usize),
    Nothing,
}

impl Film {
    /// Seconds of film a reader's viewer surely has and hasn't watched yet.
    fn lead(&self, r: &Seat) -> f64 {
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

    fn find(&self, at: u64, buf: &mut [u8]) -> Found {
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
    fn moved(&mut self, reader: u64, at: u64, read: usize) -> bool {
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
    use super::*;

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
        // After a jump that is about another place.
        r.will_read(70 * MB);
        film.with(|f, _| f.moved(r.id, 70 * MB, 10 << 20));
        about(10.0);
    }
}
