//! One opened film: its demuxer, the sidecar sound files beside it, and the merge of their
//! packets into one stream. And the shelf that remembers films as parsed between connections.

use crate::films::Place;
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
    /// Its file's label (`SideFile::label`).
    file: String,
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

/// A sidecar's file, open.
struct SideFile {
    label: String,
    src: Source,
}

// 256 KiB read chunks: 4x fewer pread syscalls on 4K remuxes.
fn parse(src: Source) -> Result<Box<dyn Demuxer>> {
    container::open_with_chunk(src, 256 * 1024)
}

impl Media {
    /// Reads what a film is from `main`, and from the sidecars beside it.
    fn open(main: Source, side_files: &[SideFile]) -> Result<Media> {
        let main = parse(main)?;
        let mut info = main.info().clone();
        let keyframes = main.keyframes().to_vec();
        let index = main.keyframe_index();
        let main_ids: Vec<TrackId> = info.tracks.iter().map(|t| t.id).collect();
        let mut next_id = main_ids.iter().max().map_or(0, |m| m + 1);
        let mut sides = Vec::new();
        for f in side_files {
            // A broken sidecar never stops the film from playing.
            let Ok(d) = parse(f.src.clone()) else {
                continue;
            };
            let lang = f.label.split('.').next().unwrap_or("");
            let lang_ok =
                (2..=3).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_lowercase());
            for t in d.info().of_kind(Kind::Audio) {
                // Each sound track has a demuxer of its own: each has its own read position.
                let Ok(mut demux) = parse(f.src.clone()) else {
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
                    track.name = f.label.clone();
                }
                info.tracks.push(track);
                sides.push(Side {
                    demux,
                    file: f.label.clone(),
                    inner: t.id,
                    id: next_id,
                    on: true,
                    next: None,
                    done: false,
                });
                next_id += 1;
            }
        }
        let manifest = Arc::new(Manifest {
            info,
            keyframes,
            index,
        });
        Ok(Media::at_start(manifest, main, main_ids, sides))
    }

    /// Every track on, at the very first packet.
    fn at_start(
        manifest: Arc<Manifest>,
        main: Box<dyn Demuxer>,
        main_ids: Vec<TrackId>,
        sides: Vec<Side>,
    ) -> Media {
        Media {
            manifest,
            main,
            main_sel: main_ids.clone(),
            main_ids,
            main_on: true,
            main_next: None,
            main_done: false,
            sides,
            last_pos: 0,
            fresh: true,
        }
    }

    /// A copy reading the same files opened again, sharing everything parsed, so it reads
    /// nothing to start. None when a container can't fork (a fragmented file).
    fn fork_onto(&self, main: Source, side_file: impl Fn(&str) -> Option<Source>) -> Option<Media> {
        let main = self.main.fork_onto(main)?;
        let mut sides = Vec::with_capacity(self.sides.len());
        for s in &self.sides {
            let mut demux = s.demux.fork_onto(side_file(&s.file)?)?;
            demux.select(&[s.inner]);
            sides.push(Side {
                demux,
                file: s.file.clone(),
                inner: s.inner,
                id: s.id,
                on: true,
                next: None,
                done: false,
            });
        }
        Some(Media::at_start(
            self.manifest.clone(),
            main,
            self.main_ids.clone(),
            sides,
        ))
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

/// One exact version of a film: where it is and, on this disk, the state of its files.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Key {
    place: Place,
    /// The film's own file, then its sidecars.
    files: Vec<(PathBuf, FileStamp)>,
}

impl Key {
    pub fn of(place: &Place) -> Result<Key> {
        let mut files = Vec::new();
        if let Place::Disk(film) = place {
            for p in std::iter::once(film.clone()).chain(sidecars(film)) {
                let stamp = FileStamp::read(&p)?;
                files.push((p, stamp));
            }
        }
        Ok(Key {
            place: place.clone(),
            files,
        })
    }

    fn side_files(&self) -> Vec<SideFile> {
        let mut files = self.files.iter().map(|f| f.0.as_path());
        let Some(film) = files.next() else {
            return Vec::new();
        };
        files
            .filter_map(|p| {
                Some(SideFile {
                    label: label(film, p),
                    src: Arc::new(FileSource::open(p.to_str()?).ok()?),
                })
            })
            .collect()
    }
}

/// How an open was served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warmth {
    /// Forked from the film as parsed earlier: nothing read.
    Forked,
    /// Parsed from scratch.
    Cold,
}

impl Warmth {
    pub fn name(self) -> &'static str {
        match self {
            Warmth::Forked => "forked",
            Warmth::Cold => "cold",
        }
    }
}

/// Stands in for the file under a parsed film no one streams from: holds no file, no
/// connection and no memory, and every read fails.
struct Detached;

impl ByteSource for Detached {
    fn len(&self) -> Option<u64> {
        None
    }
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize> {
        Err(Error::Cancelled)
    }
}

/// Recently opened films as parsed, wherever they are, least recently used dropped first.
/// Every later open of the same film forks the parsed one onto its own opened file, so
/// neither Play after a page's warm-up, a reconnect nor a second viewer reads the header and
/// index again.
pub struct Shelf {
    /// The films, and the clock for when each was last used.
    films: Mutex<(Vec<Parsed>, u64)>,
    cap: usize,
}

struct Parsed {
    key: Key,
    film: Media,
    used: u64,
}

impl Shelf {
    pub fn new(cap: usize) -> Shelf {
        Shelf {
            films: Mutex::new((Vec::new(), 0)),
            cap: cap.max(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, (Vec<Parsed>, u64)> {
        self.films.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The film `key` names, reading `main`, its file opened after `key` was made: forked
    /// from the film as parsed before, else parsed now (and kept for next time).
    pub fn take(&self, key: Key, main: Source) -> Result<(Media, Warmth)> {
        let sides = key.side_files();
        {
            let mut g = self.lock();
            let (films, clock) = &mut *g;
            *clock += 1;
            if let Some(p) = films.iter_mut().find(|p| p.key == key) {
                p.used = *clock;
                let side = |file: &str| {
                    let f = sides.iter().find(|s| s.label == file)?;
                    Some(f.src.clone())
                };
                if let Some(m) = p.film.fork_onto(main.clone(), side) {
                    return Ok((m, Warmth::Forked));
                }
            }
        }
        // Parsing happens outside the lock: other films stay quick to open meanwhile.
        let media = Media::open(main, &sides)?;
        if let Some(film) = media.fork_onto(Arc::new(Detached), |_| Some(Arc::new(Detached))) {
            let mut g = self.lock();
            let (films, clock) = &mut *g;
            *clock += 1;
            // The newest version of a film's file wins.
            films.retain(|p| p.key.place != key.place);
            if films.len() >= self.cap {
                let oldest = films.iter().enumerate().min_by_key(|(_, p)| p.used);
                if let Some(i) = oldest.map(|(i, _)| i) {
                    films.swap_remove(i);
                }
            }
            films.push(Parsed {
                key,
                film,
                used: *clock,
            });
        }
        Ok((media, Warmth::Cold))
    }

    /// The details of the film `key` names, when it's here.
    pub fn manifest(&self, key: &Key) -> Option<Arc<Manifest>> {
        let g = self.lock();
        let p = g.0.iter().find(|p| p.key == *key)?;
        Some(p.film.manifest.clone())
    }

    pub fn has(&self, key: &Key) -> bool {
        self.manifest(key).is_some()
    }

    /// Films here right now.
    pub fn len(&self) -> usize {
        self.lock().0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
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

    fn torbox(file: u64) -> Key {
        Key::of(&Place::TorBox { torrent: 1, file }).unwrap()
    }

    fn packets(m: &mut Media, n: usize) -> Vec<(TrackId, Us, usize)> {
        (0..n)
            .map_while(|_| m.read().ok())
            .map(|p| (p.track, p.pts, p.data.len()))
            .collect()
    }

    #[test]
    fn a_film_is_parsed_once_and_forked_onto_each_new_connection() {
        for name in ["clip.mkv", "clip.mp4"] {
            let shelf = Shelf::new(4);
            let (mut first, w) = shelf.take(torbox(1), clip(name)).unwrap();
            assert_eq!(w, Warmth::Cold, "{name}");
            // The first connection is gone: the next open forks onto its own.
            let (mut again, w) = shelf.take(torbox(1), clip(name)).unwrap();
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

    /// A deleted film's space comes back at once: nothing here keeps its file open.
    #[test]
    fn the_shelf_holds_no_file_open() {
        let shelf = Shelf::new(4);
        let src = clip("clip.mkv");
        let file = Arc::downgrade(&src);
        let (film, _) = shelf.take(torbox(1), src).unwrap();
        assert!(file.upgrade().is_some());
        drop(film);
        assert!(shelf.has(&torbox(1)) && file.upgrade().is_none());
    }

    /// The film's byte rate is timed on its picture, else its sound, never on subtitles or
    /// on nothing at all.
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
    fn films_past_the_cap_drop_the_least_recently_used() {
        let shelf = Shelf::new(2);
        for film in [1, 2, 1, 3] {
            shelf.take(torbox(film), clip("clip.mkv")).unwrap();
        }
        assert!(shelf.has(&torbox(1)) && shelf.has(&torbox(3)) && !shelf.has(&torbox(2)));
    }
}
