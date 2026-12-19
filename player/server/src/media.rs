//! One opened film: its demuxer, the sidecar sound files beside it, and the merge of their
//! packets into one stream. And the cache that keeps films warm between connections.

use coreplayer::container::{self, Demuxer};
use coreplayer::io::{ByteSource, FileSource, Source};
use coreplayer::media::{normalise_language, Kind, MediaInfo, Packet, Track, TrackId};
use coreplayer::{Error, Result, Us};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// What every connection to a film is told first.
pub struct Manifest {
    pub info: MediaInfo,
    pub keyframes: Vec<Us>,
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
        let main_ids: Vec<TrackId> = info.tracks.iter().map(|t| t.id).collect();
        Ok(Media {
            manifest: Arc::new(Manifest { info, keyframes }),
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
            manifest: Arc::new(Manifest { info, keyframes }),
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
