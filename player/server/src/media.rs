//! One opened film: its demuxer, the sidecar sound files beside it, and the merge of their
//! packets into one stream. And the cache that keeps films warm between connections.

use coreplayer::container::{self, Demuxer, IndexedKeyframe};
use coreplayer::io::{ByteSource, FileSource, Source};
use coreplayer::media::{normalise_language, Kind, MediaInfo, Packet, Track, TrackId};
use coreplayer::{Error, Result, Us};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

/// What every connection to a film is told first.
pub struct Manifest {
    pub info: MediaInfo,
    pub keyframes: Vec<Us>,
    /// The main track's keyframes with where their bytes are, from the film's index: for
    /// warming a cache ahead of a likely landing. Never sent; empty when the index can't say.
    pub index: Vec<IndexedKeyframe>,
}

/// A drag rests this long (no newer scrub or hint) before its landing is fetched ahead.
pub const AHEAD_SETTLE: Duration = Duration::from_millis(350);
/// A landing's warm-up covers this much film from its keyframe...
const AHEAD_SPAN: Us = Us::from_secs(6);
/// ...in no more bytes than this, and no fewer (a keyframe with nothing indexed after it).
const AHEAD_MAX: u64 = 16 << 20;
const AHEAD_MIN: u64 = 1 << 20;
/// A seek's first bytes further than this before the keyframe's are fetched apart, this many.
const AHEAD_HEAD_GAP: u64 = 1 << 20;
const AHEAD_HEAD: u64 = 256 << 10;

/// What a landing reads first: its keyframe and the file's byte ranges `(offset, len)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landing {
    pub keyframe: Us,
    pub ranges: Vec<(u64, u64)>,
}

impl Landing {
    /// For diagnostics.
    pub fn detail(&self, to: Us) -> String {
        let mut s = format!("to_ms={} kf_ms={}", to.ms(), self.keyframe.ms());
        for (off, len) in &self.ranges {
            s += &format!(" range={off}+{len}");
        }
        s
    }
}

impl Manifest {
    /// The bytes a seek to `to` reads first, by the index, in a file of `file_len` bytes:
    /// from where the seek starts reading through about `AHEAD_SPAN` of film, bounded.
    /// None without an index.
    pub fn landing(&self, to: Us, file_len: u64) -> Option<Landing> {
        let idx = &self.index;
        let i = idx.partition_point(|k| k.time <= to).checked_sub(1).or(
            // Before the first keyframe a seek lands on the first.
            (!idx.is_empty()).then_some(0),
        )?;
        let k = idx[i];
        let at = k.at.max(k.head);
        if at >= file_len {
            return None;
        }
        let until = k.time + AHEAD_SPAN;
        let next = idx[i + 1..]
            .iter()
            .find(|n| n.time >= until)
            .map(|n| n.head)
            .filter(|&e| e > at)
            .unwrap_or(file_len);
        let end = next.clamp(at + AHEAD_MIN, at + AHEAD_MAX).min(file_len);
        let mut ranges = Vec::with_capacity(2);
        let head = k.head.min(at);
        if at - head <= AHEAD_HEAD_GAP {
            ranges.push((head, end - head));
        } else {
            ranges.push((head, AHEAD_HEAD));
            ranges.push((at, end - at));
        }
        Some(Landing {
            keyframe: k.time,
            ranges,
        })
    }
}

/// Fetches where a drag settles, ahead of the landing that likely follows: each scrub or
/// hint restarts a short wait, and once the drag has rested `AHEAD_SETTLE` its landing's
/// bytes go to `fetch` (a cache's low-priority prefetch, where a newer landing replaces what
/// is left of an older one). A seek in the meantime calls it off, and `forget` drops what is
/// still queued: the seek reads those bytes itself. Nothing here touches a stream, its position or
/// what was watched. One thread, started at the first hint, ends with this.
pub struct ScrubAhead {
    inner: Arc<Ahead>,
}

type Fetch = Box<dyn Fn(Us, &Landing) + Send>;

struct Ahead {
    m: Mutex<AheadState>,
    cv: Condvar,
    forget: Box<dyn Fn() + Send + Sync>,
}

impl Ahead {
    fn lock(&self) -> MutexGuard<'_, AheadState> {
        self.m.lock().unwrap_or_else(|p| p.into_inner())
    }
}

struct AheadState {
    /// The latest place asked, and when.
    hint: Option<(Us, Instant)>,
    /// What the worker needs, until it starts.
    job: Option<(Arc<Manifest>, u64, Fetch)>,
    /// The first range last fetched: the same landing twice in a row goes once.
    last: Option<(u64, u64)>,
    closed: bool,
}

impl ScrubAhead {
    /// For `manifest`'s film, `file_len` bytes long.
    pub fn new(
        manifest: Arc<Manifest>,
        file_len: u64,
        fetch: impl Fn(Us, &Landing) + Send + 'static,
        forget: impl Fn() + Send + Sync + 'static,
    ) -> ScrubAhead {
        ScrubAhead {
            inner: Arc::new(Ahead {
                m: Mutex::new(AheadState {
                    hint: None,
                    job: Some((manifest, file_len, Box::new(fetch))),
                    last: None,
                    closed: false,
                }),
                cv: Condvar::new(),
                forget: Box::new(forget),
            }),
        }
    }

    /// The drag is at `to` now. The same place again (a held key pinned at the film's end
    /// repeats it) keeps the wait already running: resting there is what settling means.
    pub fn hint(&self, to: Us) {
        let mut s = self.inner.lock();
        if s.closed || s.hint.is_some_and(|(at, _)| at == to) {
            return;
        }
        s.hint = Some((to, Instant::now()));
        if let Some(job) = s.job.take() {
            let inner = self.inner.clone();
            let started = std::thread::Builder::new()
                .name("core-engine-scrub-ahead".into())
                .spawn(move || ahead(inner, job));
            if started.is_err() {
                // No thread: no fetching ahead, and nothing else changes.
                s.closed = true;
            }
        }
        drop(s);
        self.inner.cv.notify_all();
    }

    /// A seek: what was hinted is not fetched ahead.
    pub fn cancel(&self) {
        let mut s = self.inner.lock();
        s.hint = None;
        let fetched = s.last.take().is_some();
        drop(s);
        if fetched {
            (self.inner.forget)();
        }
    }
}

impl Drop for ScrubAhead {
    fn drop(&mut self) {
        self.inner.lock().closed = true;
        self.inner.cv.notify_all();
    }
}

fn ahead(inner: Arc<Ahead>, (manifest, file_len, fetch): (Arc<Manifest>, u64, Fetch)) {
    let mut s = inner.lock();
    loop {
        if s.closed {
            return;
        }
        let Some((to, at)) = s.hint else {
            s = inner.cv.wait(s).unwrap_or_else(|p| p.into_inner());
            continue;
        };
        let rest = AHEAD_SETTLE.saturating_sub(at.elapsed());
        if !rest.is_zero() {
            s = inner
                .cv
                .wait_timeout(s, rest)
                .unwrap_or_else(|p| p.into_inner())
                .0;
            continue;
        }
        s.hint = None;
        let Some(landing) = manifest.landing(to, file_len) else {
            continue;
        };
        let first = landing.ranges.first().copied();
        if s.last == first {
            continue;
        }
        s.last = first;
        // Under the lock, so a seek's `cancel` comes wholly before or after it: never a
        // landing queued just after the seek forgot the last one. (`fetch` only queues.)
        fetch(to, &landing);
    }
}

/// A sound track in a separate file beside the film (`Film.mc.en.stereo.m4a`), offered as
/// one more track of the film so a compatibility track needs no rewrite of the whole file.
struct Side {
    demux: Box<dyn Demuxer>,
    /// The track's id inside its own file, and the id it has in the film's manifest.
    inner: TrackId,
    id: TrackId,
    on: bool,
    next: Option<Packet>,
    done: bool,
}

/// An opened film, ready to stream from wherever it is sought to.
pub struct Media {
    pub manifest: Arc<Manifest>,
    main: Box<dyn Demuxer>,
    main_ids: Vec<TrackId>,
    /// The film's own tracks selected now.
    main_sel: Vec<TrackId>,
    main_on: bool,
    main_next: Option<Packet>,
    main_done: bool,
    sides: Vec<Side>,
    /// File position of the last packet from the film: sidecar packets share it, so the
    /// player's "skip what was already read" after a reconnect counts them in the same place.
    last_pos: u64,
    /// Never sought: reading starts at the very first packet.
    fresh: bool,
}

/// `<stem>.mc.<label>.m4a` or `.mp4` beside `film`, sorted by name.
pub fn sidecars(film: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (film.parent(), film.file_stem().and_then(|s| s.to_str())) else {
        return Vec::new();
    };
    let prefix = format!("{stem}.mc.");
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file() && !t.is_symlink()))
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            name.starts_with(&prefix)
                && name.len() > prefix.len() + ext.len() + 1
                && (ext.eq_ignore_ascii_case("m4a") || ext.eq_ignore_ascii_case("mp4"))
        })
        .collect();
    out.sort();
    out
}

/// The label of a sidecar: `Film.mc.en.stereo.m4a` → `en.stereo`.
fn label(film: &Path, side: &Path) -> String {
    let stem = film.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let name = side.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    name.strip_prefix(stem)
        .and_then(|r| r.strip_prefix(".mc."))
        .unwrap_or("")
        .to_string()
}

fn open_file(p: &Path) -> Result<Box<dyn Demuxer>> {
    let path = p
        .to_str()
        .ok_or_else(|| Error::Refused("the file's name isn't UTF-8".into()))?;
    let src: Source = Arc::new(FileSource::open(path)?);
    // 256 KiB read chunks: 4x fewer pread syscalls on 4K remuxes.
    container::open_with_chunk(src, 256 * 1024)
}

impl Media {
    /// Opens an already-constructed `Source` (e.g. a ranged HTTPS stream from TorBox) with
    /// no local sidecars and builds its manifest.
    pub fn open_source(src: Source) -> Result<Media> {
        let main = container::open_with_chunk(src, 256 * 1024)?;
        let info = main.info().clone();
        let keyframes = main.keyframes().to_vec();
        let index = main.keyframe_index();
        let main_ids: Vec<TrackId> = info.tracks.iter().map(|t| t.id).collect();
        Ok(Media {
            manifest: Arc::new(Manifest {
                info,
                keyframes,
                index,
            }),
            main,
            main_sel: main_ids.clone(),
            main_ids,
            main_on: true,
            main_next: None,
            main_done: false,
            sides: Vec::new(),
            last_pos: 0,
            fresh: true,
        })
    }

    /// A copy of this film reading `src`, the same file opened again, sharing everything
    /// parsed: for films from elsewhere, which have no sidecars. None when it can't fork.
    pub fn fork_onto(&self, src: Source) -> Option<Media> {
        if !self.sides.is_empty() {
            return None;
        }
        Some(Media {
            manifest: self.manifest.clone(),
            main: self.main.fork_onto(src)?,
            main_ids: self.main_ids.clone(),
            main_sel: self.main_ids.clone(),
            main_on: true,
            main_next: None,
            main_done: false,
            sides: Vec::new(),
            last_pos: 0,
            fresh: true,
        })
    }

    /// Opens `film` and the sidecars given (from `sidecars`), and builds the manifest.
    pub fn open(film: &Path, side_paths: &[PathBuf]) -> Result<Media> {
        let main = open_file(film)?;
        let mut info = main.info().clone();
        let keyframes = main.keyframes().to_vec();
        let index = main.keyframe_index();
        let main_ids: Vec<TrackId> = info.tracks.iter().map(|t| t.id).collect();
        let mut next_id = main_ids.iter().max().map_or(0, |m| m + 1);
        let mut sides = Vec::new();
        for p in side_paths {
            // A broken sidecar never stops the film from playing.
            let Ok(d) = open_file(p) else { continue };
            let lab = label(film, p);
            let lang = lab.split('.').next().unwrap_or("");
            let lang_ok =
                (2..=3).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_lowercase());
            for t in d.info().of_kind(Kind::Audio) {
                // Each sound track opens the file again: each has its own read position.
                let Ok(mut demux) = open_file(p) else {
                    continue;
                };
                demux.select(&[t.id]);
                let mut track: Track = t.clone();
                track.id = next_id;
                track.default = false;
                if track.language.is_empty() && lang_ok {
                    track.language = normalise_language(lang);
                }
                if track.name.is_empty() {
                    track.name = lab.clone();
                }
                info.tracks.push(track);
                sides.push(Side {
                    demux,
                    inner: t.id,
                    id: next_id,
                    on: true,
                    next: None,
                    done: false,
                });
                next_id += 1;
            }
        }
        Ok(Media {
            manifest: Arc::new(Manifest {
                info,
                keyframes,
                index,
            }),
            main,
            main_sel: main_ids.clone(),
            main_ids,
            main_on: true,
            main_next: None,
            main_done: false,
            sides,
            last_pos: 0,
            fresh: true,
        })
    }

    /// A second copy sharing everything opening this one parsed (the film's and sidecars'
    /// headers and indexes), so it reads nothing from disk to start: every track on, at the
    /// start. None when a container can't fork (a fragmented sidecar).
    pub fn fork(&self) -> Option<Media> {
        let main = self.main.fork()?;
        let mut sides = Vec::with_capacity(self.sides.len());
        for s in &self.sides {
            let mut demux = s.demux.fork()?;
            demux.select(&[s.inner]);
            sides.push(Side {
                demux,
                inner: s.inner,
                id: s.id,
                on: true,
                next: None,
                done: false,
            });
        }
        Some(Media {
            manifest: self.manifest.clone(),
            main,
            main_ids: self.main_ids.clone(),
            main_sel: self.main_ids.clone(),
            main_on: true,
            main_next: None,
            main_done: false,
            sides,
            last_pos: 0,
            fresh: true,
        })
    }

    /// Only these tracks are sent from now on.
    pub fn select(&mut self, tracks: &[TrackId]) {
        let main: Vec<TrackId> = tracks
            .iter()
            .copied()
            .filter(|t| self.main_ids.contains(t))
            .collect();
        self.main_on = !main.is_empty();
        self.main.select(&main);
        self.main_sel = main.clone();
        if let Some(p) = &self.main_next {
            if !main.contains(&p.track) {
                self.main_next = None;
            }
        }
        for s in &mut self.sides {
            s.on = tracks.contains(&s.id);
            if !s.on {
                s.next = None;
            }
        }
    }

    /// Moves to the keyframe at or before `to` (`Us::MIN`: the very start) and returns it.
    pub fn seek(&mut self, to: Us) -> Result<Us> {
        self.main_next = None;
        self.main_done = false;
        self.last_pos = 0;
        let kf = if self.fresh && to == Us::MIN {
            self.keyframe_at_start()
        } else if self.main_on || self.sides.iter().all(|s| !s.on) {
            self.main.seek(to)?
        } else {
            to.max(Us::ZERO)
        };
        self.fresh = false;
        for s in &mut self.sides {
            s.next = None;
            s.done = false;
            if s.on {
                // Sound from where the picture starts (every sound packet is a keyframe).
                s.demux.seek(kf.max(Us::ZERO))?;
            }
        }
        Ok(kf)
    }

    /// A scrub's preview: the selected picture's keyframe at or before `to`, alone. The
    /// stream is left nowhere in particular: the next request is a seek or another scrub.
    pub fn scrub(&mut self, to: Us) -> Result<(Us, Option<Packet>)> {
        self.main_next = None;
        self.main_done = false;
        self.fresh = false;
        for s in &mut self.sides {
            s.next = None;
            s.done = false;
        }
        match self.video_track() {
            Some(v) => self.main.scrub_frame(to, v),
            None => Ok((to.max(Us::ZERO), None)),
        }
    }

    /// The film's picture track, when it is selected.
    pub fn video_track(&self) -> Option<TrackId> {
        if !self.main_on {
            return None;
        }
        self.manifest
            .info
            .of_kind(Kind::Video)
            .map(|t| t.id)
            .find(|id| self.main_sel.contains(id))
    }

    /// The track whose packets time the film's byte rate (`FilmRateMeter`): the selected
    /// picture, else the first selected sound. Only the film's own tracks: a sidecar's packets
    /// carry the film's last position, not bytes of their own. Never subtitles: too sparse.
    pub fn film_rate_track(&self) -> Option<TrackId> {
        if !self.main_on {
            return None;
        }
        let info = &self.manifest.info;
        info.of_kind(Kind::Video)
            .chain(info.of_kind(Kind::Audio))
            .map(|t| t.id)
            .find(|id| self.main_sel.contains(id))
    }

    fn keyframe_at_start(&self) -> Us {
        self.manifest
            .keyframes
            .first()
            .copied()
            .unwrap_or(Us::ZERO)
            .min(Us::ZERO)
    }

    /// The next packet, film and sidecars merged in time order, or `Error::Eof`.
    pub fn read(&mut self) -> Result<Packet> {
        loop {
            if self.main_on && !self.main_done && self.main_next.is_none() {
                match self.main.read() {
                    Ok(p) => self.main_next = Some(p),
                    Err(Error::Eof) => self.main_done = true,
                    Err(e) => return Err(e),
                }
            }
            for s in &mut self.sides {
                if s.on && !s.done && s.next.is_none() {
                    match s.demux.read() {
                        Ok(mut p) if p.track == s.inner => {
                            p.track = s.id;
                            s.next = Some(p);
                        }
                        Ok(_) => {} // not ours: read again next time round
                        // A sidecar that breaks mid-way just ends; the film goes on.
                        Err(_) => s.done = true,
                    }
                }
            }
            let main_at = self.main_next.as_ref().map(|p| p.dts.unwrap_or(p.pts));
            let side = self
                .sides
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.next.as_ref().map(|p| (p.dts.unwrap_or(p.pts), i)))
                .filter(|(t, _)| main_at.is_none_or(|m| *t <= m))
                .min_by_key(|(t, _)| *t)
                .map(|(_, i)| i);
            if let Some(i) = side {
                let mut p = self.sides[i].next.take().expect("a sidecar packet");
                p.pos = if self.last_pos == 0 {
                    self.main_next.as_ref().map_or(0, |m| m.pos)
                } else {
                    self.last_pos
                };
                return Ok(p);
            }
            if let Some(p) = self.main_next.take() {
                self.last_pos = p.pos;
                return Ok(p);
            }
            let more =
                (self.main_on && !self.main_done) || self.sides.iter().any(|s| s.on && !s.done);
            if !more {
                return Err(Error::Eof);
            }
        }
    }

    /// Ready for the next connection: every track on, back at the start.
    fn reset(&mut self) -> Result<()> {
        let all: Vec<TrackId> = self.manifest.info.tracks.iter().map(|t| t.id).collect();
        self.select(&all);
        self.seek(Us::MIN)?;
        self.fresh = true;
        Ok(())
    }
}

/// Unix identity catches atomic replacement, and change time catches rewrites
/// even when an importer restores the original modification time.
#[derive(Clone, PartialEq, Eq, Debug)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path)?;
        Ok(Self {
            len: m.len(),
            modified: m.modified().ok(),
            #[cfg(unix)]
            identity: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Key {
    files: Vec<(PathBuf, FileStamp)>,
}

impl Key {
    pub fn of(film: &Path, sides: &[PathBuf]) -> Result<Key> {
        let mut files = Vec::new();
        for p in std::iter::once(film).chain(sides.iter().map(PathBuf::as_path)) {
            files.push((p.to_path_buf(), FileStamp::read(p)?));
        }
        Ok(Key { files })
    }

    fn still_present(&self) -> bool {
        self.files
            .iter()
            .all(|(p, stamp)| FileStamp::read(p).is_ok_and(|current| current == *stamp))
    }
}

struct Entry {
    key: Key,
    manifest: Arc<Manifest>,
    /// The film as parsed, never streamed from: forked for each connection that finds no
    /// idle copy, so a second viewer (or a reconnect while the first copy is still held)
    /// costs no disk reads either.
    seed: Option<Media>,
    /// Opened films no connection is using, ready to stream at once.
    idle: Vec<Media>,
    used: u64,
}

/// Recently opened films, least recently used dropped first: a repeat open (the player
/// reconnecting, or coming back to a film) skips reading and parsing the file's header and
/// index. Each film's entry holds one parsed copy to fork from, and a few used ones handed
/// back by connections that ended.
pub struct Cache {
    entries: Mutex<(Vec<Entry>, u64)>,
    cap: usize,
    idle_per_film: usize,
}

/// How an open was served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warmth {
    /// A film already open, ready to go.
    Hot,
    /// Forked from the film as parsed earlier: no disk reads.
    Forked,
    /// Parsed from scratch.
    Cold,
}

impl Warmth {
    pub fn name(self) -> &'static str {
        match self {
            Warmth::Hot => "hot",
            Warmth::Forked => "forked",
            Warmth::Cold => "cold",
        }
    }
}

impl Cache {
    pub fn new(cap: usize, idle_per_film: usize) -> Cache {
        Cache {
            entries: Mutex::new((Vec::new(), 0)),
            cap: cap.max(1),
            idle_per_film,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Vec<Entry>, u64)> {
        self.entries.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// An opened `film`: an idle one when there is one, else forked from the one parsed
    /// before, else freshly opened.
    pub fn take(&self, film: &Path) -> Result<(Media, Warmth)> {
        let sides = sidecars(film);
        let key = Key::of(film, &sides)?;
        if let Some(got) = self.ready(&key) {
            return Ok(got);
        }
        // Parsing happens outside the lock: other films stay quick to open meanwhile.
        let media = Media::open(film, &sides)?;
        let seed = media.fork();
        self.insert(key, &media.manifest, seed);
        Ok((media, Warmth::Cold))
    }

    /// Parses `film` now (when it isn't cached already), so the next `take` of it is quick.
    pub fn warm(&self, film: &Path) -> Result<()> {
        let sides = sidecars(film);
        let key = Key::of(film, &sides)?;
        {
            let mut g = self.lock();
            let (entries, clock) = &mut *g;
            if let Some(e) = entries.iter_mut().find(|e| e.key == key) {
                *clock += 1;
                e.used = *clock;
                return Ok(());
            }
        }
        let media = Media::open(film, &sides)?;
        let manifest = media.manifest.clone();
        self.insert(key, &manifest, Some(media));
        Ok(())
    }

    /// An idle copy of the film `key` names, or a fork of its seed.
    fn ready(&self, key: &Key) -> Option<(Media, Warmth)> {
        let mut g = self.lock();
        let (entries, clock) = &mut *g;
        *clock += 1;
        let e = entries.iter_mut().find(|e| e.key == *key)?;
        e.used = *clock;
        if let Some(m) = e.idle.pop() {
            return Some((m, Warmth::Hot));
        }
        e.seed.as_ref()?.fork().map(|m| (m, Warmth::Forked))
    }

    /// Remembers a parsed film (the newest version of its file wins).
    fn insert(&self, key: Key, manifest: &Arc<Manifest>, seed: Option<Media>) {
        let mut g = self.lock();
        let (entries, clock) = &mut *g;
        *clock += 1;
        entries.retain(|e| e.key.files[0].0 != key.files[0].0 || e.key == key);
        if let Some(e) = entries.iter_mut().find(|e| e.key == key) {
            // Two first opens at once: keep the first, but give it a seed if it has none.
            if e.seed.is_none() {
                e.seed = seed.filter(|s| Arc::ptr_eq(&s.manifest, &e.manifest));
            }
            return;
        }
        if entries.len() >= self.cap {
            if let Some(i) = entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.used)
                .map(|(i, _)| i)
            {
                entries.swap_remove(i);
            }
        }
        entries.push(Entry {
            key,
            manifest: manifest.clone(),
            seed,
            idle: Vec::new(),
            used: *clock,
        });
    }

    /// Hands a film back after its connection closed, to serve the next one at once.
    pub fn give_back(&self, mut media: Media) {
        if self.idle_per_film == 0 || media.reset().is_err() {
            return;
        }
        let mut g = self.lock();
        if let Some(e) =
            g.0.iter_mut()
                .find(|e| Arc::ptr_eq(&e.manifest, &media.manifest))
        {
            if e.idle.len() < self.idle_per_film {
                e.idle.push(media);
            }
        }
    }

    /// The details of `film` as parsed, when it's cached and unchanged since.
    pub fn manifest(&self, film: &Path) -> Option<Arc<Manifest>> {
        let key = Key::of(film, &sidecars(film)).ok()?;
        let g = self.lock();
        g.0.iter()
            .find(|e| e.key == key)
            .map(|e| e.manifest.clone())
    }

    pub fn has(&self, film: &Path) -> bool {
        self.manifest(film).is_some()
    }

    /// Drops entries whose files were removed or replaced on disk, closing their open file
    /// descriptors so the OS can reclaim the disk space immediately.
    pub fn prune_missing(&self) -> usize {
        let keys: Vec<Key> = self.lock().0.iter().map(|e| e.key.clone()).collect();
        let stale: Vec<Key> = keys.into_iter().filter(|k| !k.still_present()).collect();
        if stale.is_empty() {
            return 0;
        }
        let mut g = self.lock();
        let before = g.0.len();
        g.0.retain(|e| !stale.contains(&e.key));
        before - g.0.len()
    }

    /// Films cached right now.
    pub fn len(&self) -> usize {
        self.lock().0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Stands in for the file under a parsed film no one streams from: holds no connection and
/// no memory, and every read fails.
struct Detached;

impl ByteSource for Detached {
    fn len(&self) -> Option<u64> {
        None
    }
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize> {
        Err(Error::Cancelled)
    }
}

/// Films from elsewhere (TorBox), each parsed once: every later open forks the parsed film
/// onto its own new connection to the file, so neither Play after a page's warm-up nor a
/// reconnect reads the header and index over the internet again. Keyed by the film's id.
pub struct Remote {
    /// Each film as parsed, by id, with when it was last used; and the clock for that.
    seeds: Mutex<(Vec<Seed>, u64)>,
    cap: usize,
}

struct Seed {
    key: String,
    media: Media,
    used: u64,
}

impl Remote {
    pub fn new(cap: usize) -> Remote {
        Remote {
            seeds: Mutex::new((Vec::new(), 0)),
            cap: cap.max(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Vec<Seed>, u64)> {
        self.seeds.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The film `key` names, reading `src`: forked from the film as parsed before, else
    /// parsed now (and kept for next time).
    pub fn take(&self, key: &str, src: Source) -> Result<(Media, Warmth)> {
        {
            let mut g = self.lock();
            let (seeds, clock) = &mut *g;
            *clock += 1;
            if let Some(e) = seeds.iter_mut().find(|e| e.key == key) {
                e.used = *clock;
                if let Some(m) = e.media.fork_onto(src.clone()) {
                    return Ok((m, Warmth::Forked));
                }
            }
        }
        let media = Media::open_source(src)?;
        if let Some(seed) = media.fork_onto(Arc::new(Detached)) {
            let mut g = self.lock();
            let (seeds, clock) = &mut *g;
            *clock += 1;
            seeds.retain(|e| e.key != key);
            if seeds.len() >= self.cap {
                if let Some(i) = seeds
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.used)
                    .map(|(i, _)| i)
                {
                    seeds.swap_remove(i);
                }
            }
            seeds.push(Seed {
                key: key.to_string(),
                media: seed,
                used: *clock,
            });
        }
        Ok((media, Warmth::Cold))
    }

    pub fn has(&self, key: &str) -> bool {
        self.lock().0.iter().any(|e| e.key == key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn clip(name: &str) -> Source {
        let p = format!("{}/../core/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
        Arc::new(FileSource::open(&p).unwrap())
    }

    fn packets(m: &mut Media, n: usize) -> Vec<(TrackId, Us, usize)> {
        (0..n)
            .map_while(|_| m.read().ok())
            .map(|p| (p.track, p.pts, p.data.len()))
            .collect()
    }

    #[test]
    fn a_remote_film_is_parsed_once_and_forked_onto_each_new_connection() {
        for name in ["clip.mkv", "clip.mp4"] {
            let remote = Remote::new(4);
            let (mut first, w) = remote.take("torbox/1/1", clip(name)).unwrap();
            assert_eq!(w, Warmth::Cold, "{name}");
            // The first connection is gone: the next open forks onto its own.
            let (mut again, w) = remote.take("torbox/1/1", clip(name)).unwrap();
            assert_eq!(w, Warmth::Forked, "{name}");
            assert!(Arc::ptr_eq(&first.manifest, &again.manifest));
            assert_eq!(packets(&mut first, 200), packets(&mut again, 200), "{name}");
            // And it seeks like the film opened afresh.
            let to = Us::from_secs(1);
            first.seek(to).unwrap();
            again.seek(to).unwrap();
            assert_eq!(packets(&mut first, 50), packets(&mut again, 50), "{name}");
        }
    }

    /// The film's byte rate is timed on its picture, else its sound, never on subtitles or
    /// on nothing at all.
    #[test]
    fn the_film_rate_is_timed_on_the_picture_else_the_sound() {
        let (mut m, _) = Remote::new(4).take("torbox/1/1", clip("clip.mkv")).unwrap();
        let info = m.manifest.info.clone();
        let video = info.of_kind(Kind::Video).next().unwrap().id;
        let audio = info.of_kind(Kind::Audio).next().unwrap().id;
        let subs: Vec<TrackId> = info.of_kind(Kind::Subtitle).map(|t| t.id).collect();
        assert!(!subs.is_empty());
        assert_eq!(m.film_rate_track(), Some(video));
        let mut sel = subs.clone();
        sel.push(audio);
        m.select(&sel);
        assert_eq!(m.film_rate_track(), Some(audio));
        m.select(&subs);
        assert_eq!(m.film_rate_track(), None);
        m.select(&[]);
        assert_eq!(m.film_rate_track(), None);
    }

    /// A file that notes every offset read.
    struct Noted {
        inner: Source,
        reads: Mutex<Vec<u64>>,
    }

    impl ByteSource for Noted {
        fn len(&self) -> Option<u64> {
            self.inner.len()
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            self.reads.lock().unwrap().push(offset);
            self.inner.read_at(offset, buf)
        }
    }

    fn covered(l: &Landing, at: u64) -> bool {
        l.ranges.iter().any(|&(o, n)| (o..o + n).contains(&at))
    }

    /// The index's bytes are where a real seek reads: every read a landing makes, up to its
    /// keyframe, falls in what is fetched ahead, and the first range starts where it reads.
    /// Small read chunks, so the reads say where the seek went.
    #[test]
    fn a_landing_fetches_exactly_where_the_seek_reads() {
        for name in ["clip.mkv", "clip.mp4", "frag-sidx.mp4"] {
            let noted = Arc::new(Noted {
                inner: clip(name),
                reads: Mutex::default(),
            });
            let len = noted.len().unwrap();
            let open = || container::open_with_chunk(noted.clone(), 4096).unwrap();
            let d = open();
            let man = Manifest {
                info: d.info().clone(),
                keyframes: d.keyframes().to_vec(),
                index: d.keyframe_index(),
            };
            assert!(
                man.index.len() > 1 && man.index.len() == man.keyframes.len(),
                "{name}: {} indexed",
                man.index.len()
            );
            let video = man.info.of_kind(Kind::Video).next().unwrap().id;
            let mut checked = 0;
            for (i, k) in man.index.iter().enumerate() {
                assert_eq!(k.time, man.keyframes[i], "{name}");
                assert!(k.head <= k.at && k.at < len, "{name} {k:?}");
                // Between two keyframes: the one before is where it lands.
                for to in [k.time, k.time + Us::from_ms(10)] {
                    let landing = man.landing(to, len).unwrap();
                    assert_eq!(landing.keyframe, k.time, "{name} {to:?}");
                    let mut d = open();
                    noted.reads.lock().unwrap().clear();
                    assert_eq!(d.seek(to).unwrap(), k.time, "{name}");
                    let kf = loop {
                        let p = d.read().unwrap();
                        if p.track == video && p.key {
                            break p;
                        }
                    };
                    assert_eq!(kf.pts, k.time, "{name}");
                    assert!(
                        covered(&landing, kf.pos),
                        "{name} {to:?} {landing:?} {}",
                        kf.pos
                    );
                    let reads = noted.reads.lock().unwrap().clone();
                    if reads.is_empty() || name.starts_with("frag") {
                        // Still buffered from opening: nothing to fetch. A fragmented file's
                        // seek also rereads the start's samples of a track whose fragment there
                        // isn't scanned yet: bytes opening read already.
                        continue;
                    }
                    checked += 1;
                    for r in &reads {
                        assert!(covered(&landing, *r), "{name} {to:?} {landing:?} read {r}");
                    }
                    // Where it starts reading, give or take a fragment's header (a fragment
                    // already scanned is read from its samples).
                    let first = *reads.iter().min().unwrap();
                    let start = landing.ranges[0].0;
                    assert!(
                        first >= start && first - start < 4096,
                        "{name} {to:?}: reads from {first}, fetched from {start}"
                    );
                }
            }
            if !name.starts_with("frag") {
                assert!(checked >= man.index.len(), "{name}: {checked} seeks read");
            }
        }
    }

    fn manifest(index: &[(i64, u64, u64)]) -> Manifest {
        Manifest {
            info: MediaInfo::default(),
            keyframes: index.iter().map(|k| Us::from_secs(k.0)).collect(),
            index: index
                .iter()
                .map(|&(t, head, at)| IndexedKeyframe {
                    time: Us::from_secs(t),
                    head,
                    at,
                })
                .collect(),
        }
    }

    #[test]
    fn a_landing_covers_a_few_seconds_within_bounds() {
        const MB: u64 = 1 << 20;
        let m = manifest(&[
            (0, 0, 0),
            (4, 3 * MB, 3 * MB + 100),
            (8, 6 * MB, 6 * MB),
            (12, 40 * MB, 40 * MB),
            (16, 41 * MB, 44 * MB),
        ]);
        let len = 100 * MB;
        let at = |s: i64| m.landing(Us::from_secs(s), len).unwrap();
        // Up to the keyframe `AHEAD_SPAN` on: 0 s reads to the 8 s keyframe.
        assert_eq!(at(1).ranges, vec![(0, 6 * MB)]);
        // A cluster's header just before the block comes in the same range.
        assert_eq!(at(5).ranges, vec![(3 * MB, AHEAD_MAX + 100)]);
        // A long gap of film costs no more than AHEAD_MAX.
        assert_eq!(at(9).ranges, vec![(6 * MB, AHEAD_MAX)]);
        // The seek's first bytes far before the block: a small range of their own.
        assert_eq!(
            at(17).ranges,
            vec![(41 * MB, AHEAD_HEAD), (44 * MB, AHEAD_MAX)]
        );
        assert_eq!(at(17).keyframe, Us::from_secs(16));
        // Before the first keyframe: the first. Past the file's end: nothing.
        assert_eq!(
            m.landing(Us::from_secs(-1), len).unwrap().keyframe,
            Us::ZERO
        );
        assert_eq!(m.landing(Us::from_secs(13), 40 * MB), None);
        // The last keyframe reads to the end of the file, at most.
        assert_eq!(
            m.landing(Us::from_secs(13), 40 * MB + 10).unwrap().ranges,
            vec![(40 * MB, 10)]
        );
        assert_eq!(manifest(&[]).landing(Us::ZERO, len), None);
    }

    type Fetched = Arc<Mutex<Vec<(Us, Landing)>>>;

    fn ahead_with(index: &[(i64, u64, u64)]) -> (ScrubAhead, Fetched, Arc<AtomicUsize>) {
        let got: Fetched = Arc::default();
        let forgot = Arc::new(AtomicUsize::new(0));
        let g = got.clone();
        let f = forgot.clone();
        let a = ScrubAhead::new(
            Arc::new(manifest(index)),
            1 << 30,
            move |to, l| {
                g.lock().unwrap().push((to, l.clone()));
            },
            move || {
                f.fetch_add(1, Ordering::Relaxed);
            },
        );
        (a, got, forgot)
    }

    const INDEX: &[(i64, u64, u64)] = &[
        (0, 0, 0),
        (10, 10 << 20, 10 << 20),
        (20, 20 << 20, 20 << 20),
    ];

    #[test]
    fn scrub_ahead_fetches_once_the_drag_settles() {
        let (a, got, _) = ahead_with(INDEX);
        // A drag: a hint every 50 ms is never fetched while it moves.
        for s in 0..8 {
            a.hint(Us::from_secs(s * 2));
            std::thread::sleep(Duration::from_millis(50));
            assert!(got.lock().unwrap().is_empty(), "fetched mid-drag");
        }
        std::thread::sleep(AHEAD_SETTLE * 3);
        let got = got.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, Us::from_secs(14));
        assert_eq!(got[0].1.keyframe, Us::from_secs(10));
        assert_eq!(got[0].1.ranges[0].0, 10 << 20);
    }

    #[test]
    fn scrub_ahead_settles_while_the_same_place_repeats() {
        let (a, got, _) = ahead_with(INDEX);
        // A held key pinned at the end hints the same place every 50 ms.
        let until = Instant::now() + AHEAD_SETTLE * 3;
        while Instant::now() < until {
            a.hint(Us::from_secs(25));
            std::thread::sleep(Duration::from_millis(50));
        }
        let got = got.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1.keyframe, Us::from_secs(20));
    }

    #[test]
    fn scrub_ahead_skips_a_repeat_and_what_a_seek_calls_off() {
        let (a, got, forgot) = ahead_with(INDEX);
        // A seek with nothing fetched ahead has nothing to forget.
        a.cancel();
        assert_eq!(forgot.load(Ordering::Relaxed), 0);
        a.hint(Us::from_secs(12));
        std::thread::sleep(AHEAD_SETTLE * 3);
        // The same landing again: already on its way.
        a.hint(Us::from_secs(15));
        std::thread::sleep(AHEAD_SETTLE * 3);
        assert_eq!(got.lock().unwrap().len(), 1);
        // A seek before the drag settles: it reads those bytes itself, and what is still
        // queued of the landing fetched before is dropped.
        a.hint(Us::from_secs(25));
        a.cancel();
        assert_eq!(forgot.load(Ordering::Relaxed), 1);
        std::thread::sleep(AHEAD_SETTLE * 3);
        assert_eq!(got.lock().unwrap().len(), 1);
        // After a seek the same place may be warmed again.
        a.hint(Us::from_secs(12));
        std::thread::sleep(AHEAD_SETTLE * 3);
        assert_eq!(got.lock().unwrap().len(), 2);
        // Closed: nothing more, and its thread ends.
        a.hint(Us::from_secs(25));
        drop(a);
        std::thread::sleep(AHEAD_SETTLE * 3);
        assert_eq!(got.lock().unwrap().len(), 2);
    }

    #[test]
    fn remote_films_past_the_cap_drop_the_least_recently_used() {
        let remote = Remote::new(2);
        for key in ["a", "b"] {
            remote.take(key, clip("clip.mkv")).unwrap();
        }
        remote.take("a", clip("clip.mkv")).unwrap();
        remote.take("c", clip("clip.mkv")).unwrap();
        assert!(remote.has("a") && remote.has("c") && !remote.has("b"));
    }
}
