//! Scrub pictures from the keyframes a cloud stream already reads for playback.
//!
//! While someone watches, the very keyframes a strip needs pass through the server on their
//! way to the player. A stream hands them over here, and a thread of its own decodes them
//! into the same unfinished strip the worker adds to. So a watched stretch has its scrub
//! pictures without a second download, and the worker only fills in what playback never
//! reached. When playback has brought every picture, the strip is finished here.
//!
//! Playback never waits: a keyframe goes into a queue of limited size, and when that is full
//! it is left for the worker. So is one that didn't decode or was cut short by a seek:
//! playback never marks a picture as missing.

use crate::pictures::making::{Plan, BATCH};
use crate::pictures::strip::strip_path;
use crate::pictures::unfinished::{By, Pictures};
use shared::media::{MediaInfo, Packet};
use shared::Us;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Keyframes waiting to be decoded, at most.
const QUEUE: usize = 32;

#[derive(Clone, Debug)]
pub struct Options {
    /// Bytes of keyframes waiting or being decoded, at most.
    pub queue_bytes: usize,
    /// How long the first keyframe of a batch waits for more before the batch is decoded.
    pub linger: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            queue_bytes: 32 << 20,
            linger: Duration::from_secs(15),
        }
    }
}

type Finished = Box<dyn Fn(&str, usize) + Send + Sync>;

/// What the capture asks of the library, and tells it.
pub struct Hooks {
    /// Whether the library still has a film: one that is gone gets no pictures.
    pub known: Box<dyn Fn(&str) -> bool + Send + Sync>,
    /// Playback finished this film's strip, with so many pictures.
    pub finished: Finished,
}

/// Counters, for diagnostics and tests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Keyframes taken into the queue.
    pub queued: u64,
    /// Keyframes left for the worker because the queue was full.
    pub dropped: u64,
    /// Pictures saved.
    pub saved: u64,
    /// Keyframes that didn't decode (left for the worker).
    pub undecoded: u64,
    /// Strips playback finished.
    pub finished: u64,
    /// Films left alone: the worker began their strip for other pictures, or the disk failed.
    pub skipped: u64,
}

struct Shared {
    v2_dir: PathBuf,
    opts: Options,
    hooks: Hooks,
    stats: Mutex<Stats>,
    /// Bytes queued or in the current batch.
    queued_bytes: AtomicUsize,
    stop: AtomicBool,
}

impl Shared {
    fn count(&self, change: impl FnOnce(&mut Stats)) {
        change(&mut self.stats.lock().unwrap_or_else(|p| p.into_inner()));
    }
}

/// One file's capture, shared by every stream of it.
struct Job {
    file_id: String,
    plan: Plan,
    /// Picks not yet saved, queued or being decoded.
    wanted: Mutex<HashSet<i64>>,
    /// Nothing more is taken (strip made, begun for other pictures, film gone).
    done: AtomicBool,
    loaded: AtomicBool,
}

impl Job {
    /// Nobody holds this for longer than it takes to look something up.
    fn wanted(&self) -> MutexGuard<'_, HashSet<i64>> {
        self.wanted.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether this picture was still wanted. It is the caller's to bring now.
    fn claim(&self, pick: i64) -> bool {
        self.wanted().remove(&pick)
    }

    fn release(&self, pick: i64) {
        if !self.done.load(Ordering::Relaxed) {
            self.wanted().insert(pick);
        }
    }
}

enum Msg {
    /// Looks at what is saved already, so those keyframes aren't copied again.
    Load(Arc<Job>),
    Keyframe {
        job: Arc<Job>,
        pick: Us,
        data: Vec<u8>,
    },
    /// Decodes what is waiting now, then answers (tests).
    Flush(SyncSender<()>),
}

/// The server's capture: one worker, started with the first stream that uses it.
pub struct Capture {
    shared: Option<Arc<Shared>>,
    tx: Mutex<Option<SyncSender<Msg>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    jobs: Mutex<HashMap<String, Weak<Job>>>,
}

impl Capture {
    /// `v2_dir`: where `thumbs/` lives; None turns capture off.
    pub fn new(v2_dir: Option<PathBuf>, opts: Options, hooks: Hooks) -> Capture {
        Capture {
            shared: v2_dir.map(|v2_dir| {
                Arc::new(Shared {
                    v2_dir,
                    opts,
                    hooks,
                    stats: Mutex::default(),
                    queued_bytes: AtomicUsize::new(0),
                    stop: AtomicBool::new(false),
                })
            }),
            tx: Mutex::new(None),
            worker: Mutex::new(None),
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn stats(&self) -> Stats {
        let shared = self.shared.as_ref();
        shared.map_or_else(Stats::default, |s| {
            s.stats.lock().unwrap_or_else(|p| p.into_inner()).clone()
        })
    }

    /// A capture for one stream of `file_id`, from the manifest it plays: None when there is
    /// nothing to do (capture off, the strip made, no usable index or codec). Cheap: no file
    /// is read here.
    pub fn session(
        &self,
        file_id: &str,
        info: &MediaInfo,
        keyframes: &[Us],
        film_len: u64,
    ) -> Option<Session> {
        let shared = self.shared.as_ref()?;
        if shared.stop.load(Ordering::Relaxed) || strip_path(&shared.v2_dir, file_id).is_file() {
            return None;
        }
        let plan = Plan::new(&shared.v2_dir, file_id, info, keyframes, film_len).ok()?;
        let tx = self.sender(shared)?;
        let (job, fresh) = {
            let mut jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
            jobs.retain(|_, j| j.strong_count() > 0);
            match jobs.get(file_id).and_then(Weak::upgrade) {
                Some(j)
                    if j.plan.unfinished == plan.unfinished && !j.done.load(Ordering::Relaxed) =>
                {
                    (j, false)
                }
                _ => {
                    let j = Arc::new(Job {
                        file_id: file_id.to_string(),
                        wanted: Mutex::new(plan.picks.iter().map(|p| p.0).collect()),
                        plan,
                        done: AtomicBool::new(false),
                        loaded: AtomicBool::new(false),
                    });
                    jobs.insert(file_id.to_string(), Arc::downgrade(&j));
                    (j, true)
                }
            }
        };
        if fresh {
            // Not kept when the queue is full: it is loaded with its first keyframe.
            let _ = tx.try_send(Msg::Load(job.clone()));
        }
        Some(Session {
            video: job.plan.video,
            job,
            tx,
            shared: shared.clone(),
            pending: None,
        })
    }

    /// Decodes everything queued so far and waits for it (tests and shutdown).
    pub fn flush(&self, timeout: Duration) -> bool {
        let Some(tx) = self.tx.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
            return true;
        };
        let (ack, done) = mpsc::sync_channel(1);
        if tx.send(Msg::Flush(ack)).is_err() {
            return false;
        }
        done.recv_timeout(timeout).is_ok()
    }

    fn sender(&self, shared: &Arc<Shared>) -> Option<SyncSender<Msg>> {
        let mut tx = self.tx.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(t) = tx.as_ref() {
            return Some(t.clone());
        }
        let (t, rx) = mpsc::sync_channel(QUEUE);
        let worker_shared = shared.clone();
        let handle = std::thread::Builder::new()
            .name("core-engine-thumb-capture".into())
            .spawn(move || run(&worker_shared, &rx))
            .ok()?;
        *self.worker.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
        *tx = Some(t.clone());
        Some(t)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(s) = &self.shared {
            s.stop.store(true, Ordering::Relaxed);
        }
        self.tx.lock().unwrap_or_else(|p| p.into_inner()).take();
        // The worker notices within a poll; a running ffmpeg is stopped. Nothing half done
        // is written.
        if let Some(h) = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = h.join();
        }
    }
}

/// One stream's side: sees every packet the stream reads, keeps the picked keyframes.
pub struct Session {
    job: Arc<Job>,
    tx: SyncSender<Msg>,
    shared: Arc<Shared>,
    video: shared::media::TrackId,
    /// A picked keyframe, held until the next video packet shows it is whole (a picture can
    /// span container blocks with the same time).
    pending: Option<(Us, Vec<u8>)>,
}

impl Session {
    /// Called with every packet read, on the playback thread: a compare for most, a copy
    /// for a picked keyframe. Never blocks.
    pub fn packet(&mut self, p: &Packet) {
        if p.track != self.video {
            return;
        }
        if let Some((pts, data)) = &mut self.pending {
            if !p.key && p.pts == *pts {
                data.extend_from_slice(&p.data);
                return;
            }
            if let Some((pick, data)) = self.pending.take() {
                self.submit(pick, data);
            }
        }
        if !p.key || self.job.done.load(Ordering::Relaxed) {
            return;
        }
        let Some(pick) = self.job.plan.pick_near(p.pts) else {
            return;
        };
        if self.job.claim(pick.0) {
            self.pending = Some((pick, p.data.clone()));
        }
    }

    /// After a seek: a keyframe held may be cut short, so it is given back.
    pub fn seeked(&mut self) {
        if let Some((pick, _)) = self.pending.take() {
            self.job.release(pick.0);
        }
    }

    fn submit(&mut self, pick: Us, data: Vec<u8>) {
        let len = data.len();
        let s = &self.shared;
        let before = s.queued_bytes.fetch_add(len, Ordering::Relaxed);
        if before + len > s.opts.queue_bytes {
            s.queued_bytes.fetch_sub(len, Ordering::Relaxed);
            s.count(|n| n.dropped += 1);
            self.job.release(pick.0);
            return;
        }
        let msg = Msg::Keyframe {
            job: self.job.clone(),
            pick,
            data,
        };
        match self.tx.try_send(msg) {
            Ok(()) => {
                s.count(|n| n.queued += 1);
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                s.queued_bytes.fetch_sub(len, Ordering::Relaxed);
                s.count(|n| n.dropped += 1);
                self.job.release(pick.0);
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Whether the last keyframe held is whole isn't known: the worker reads it.
        self.seeked();
    }
}

/// A picked keyframe (its pick, the packet as the container holds it).
type Keyframe = (Us, Vec<u8>);
type Item = (Arc<Job>, Us, Vec<u8>);

/// How often the worker checks for `stop` while it waits.
const STOP_POLL: Duration = Duration::from_millis(500);

fn run(s: &Shared, rx: &mpsc::Receiver<Msg>) {
    let mut batch: Vec<Item> = Vec::new();
    let mut deadline: Option<Instant> = None;
    loop {
        if s.stop.load(Ordering::Relaxed) {
            return;
        }
        let wait = deadline.map_or(STOP_POLL, |d| {
            d.saturating_duration_since(Instant::now()).min(STOP_POLL)
        });
        match rx.recv_timeout(wait) {
            Ok(Msg::Load(job)) => load(s, &job),
            Ok(Msg::Keyframe { job, pick, data }) => {
                batch.push((job, pick, data));
                deadline.get_or_insert_with(|| Instant::now() + s.opts.linger);
                if batch.len() >= BATCH {
                    process(s, &mut batch);
                    deadline = None;
                }
            }
            Ok(Msg::Flush(ack)) => {
                process(s, &mut batch);
                deadline = None;
                let _ = ack.send(());
            }
            Err(RecvTimeoutError::Timeout) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    process(s, &mut batch);
                    deadline = None;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                process(s, &mut batch);
                return;
            }
        }
    }
}

/// Takes what is saved already off the wanted list; a finished strip ends it.
fn load(s: &Shared, job: &Job) {
    if job.loaded.swap(true, Ordering::Relaxed) {
        return;
    }
    if strip_path(&s.v2_dir, &job.file_id).is_file() {
        job.done.store(true, Ordering::Relaxed);
        return;
    }
    let saved = job.plan.unfinished.pictures();
    job.wanted().retain(|p| !saved.contains_key(p));
}

fn process(s: &Shared, batch: &mut Vec<Item>) {
    let items = std::mem::take(batch);
    let bytes: usize = items.iter().map(|(_, _, d)| d.len()).sum();
    // One file at a time, in the order they came.
    let mut groups: Vec<(Arc<Job>, Vec<Keyframe>)> = Vec::new();
    for (job, pick, data) in items {
        match groups.iter_mut().find(|(j, _)| Arc::ptr_eq(j, &job)) {
            Some((_, v)) => v.push((pick, data)),
            None => groups.push((job, vec![(pick, data)])),
        }
    }
    for (job, keyframes) in groups {
        if s.stop.load(Ordering::Relaxed) {
            break;
        }
        save(s, &job, keyframes);
    }
    s.queued_bytes.fetch_sub(bytes, Ordering::Relaxed);
}

fn save(s: &Shared, job: &Job, mut keyframes: Vec<Keyframe>) {
    load(s, job);
    if job.done.load(Ordering::Relaxed) {
        return;
    }
    if !(s.hooks.known)(&job.file_id) {
        job.done.store(true, Ordering::Relaxed);
        return;
    }
    // Saved by the worker since it was queued: not decoded twice.
    let saved = job.plan.unfinished.pictures();
    keyframes.retain(|(p, _)| !saved.contains_key(&p.0));
    if keyframes.is_empty() {
        return;
    }
    let (picks, packets): (Vec<Us>, Vec<_>) =
        keyframes.into_iter().map(|(p, d)| (p, Some(d))).unzip();
    let stop = || s.stop.load(Ordering::Relaxed);
    let Some(decoded) = job.plan.decoder.jpegs(&packets, &stop) else {
        // Stopped: the keyframes go back for a later stream or the worker.
        picks.iter().for_each(|p| job.release(p.0));
        return;
    };
    let tried = picks.len();
    let new = picks.iter().map(|p| p.0).zip(decoded.jpegs);
    let new: Pictures = new.filter(|(_, jpeg)| jpeg.is_some()).collect();
    s.count(|n| n.undecoded += (tried - new.len()) as u64);
    if new.is_empty() {
        return;
    }
    let Ok(all) = job.plan.unfinished.add(&new, By::Playback) else {
        job.done.store(true, Ordering::Relaxed);
        s.count(|n| n.skipped += 1);
        return;
    };
    s.count(|n| n.saved += new.len() as u64);
    if !job.plan.complete(&all) {
        return;
    }
    // With too few pictures the worker decides, as for any film.
    let Some((bin, pictures)) = job.plan.strip(all) else {
        return;
    };
    if job.plan.unfinished.finish(&bin).is_ok() {
        job.done.store(true, Ordering::Relaxed);
        s.count(|n| n.finished += 1);
        (s.hooks.finished)(&job.file_id, pictures);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pictures::making::{make, tests::test_dir, Outcome};
    use crate::pictures::unfinished::{part_path, progress};
    use shared::bytes::{ByteSource, FileSource, Source, SourceStats};
    use shared::container::{Demuxer, OPEN_CHUNK};
    use shared::Error;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicU64;

    /// A 62 s H.264 film with a keyframe every second: 7 picks. None without libx264.
    fn film(dir: &Path) -> Option<PathBuf> {
        if !crate::ffmpeg::available() {
            eprintln!("no ffmpeg: skipped");
            return None;
        }
        let out = dir.join("film.mkv");
        let ok = Command::new(crate::ffmpeg::program())
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc2=size=192x108:rate=10", "-t", "62"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "10"])
            .arg(&out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("no libx264: skipped");
        }
        ok.then_some(out)
    }

    /// Counts the bytes read: playback's, and anything else that reads the film.
    struct Counting {
        inner: FileSource,
        read: AtomicU64,
    }

    impl ByteSource for Counting {
        fn len(&self) -> Option<u64> {
            self.inner.len()
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> shared::Result<usize> {
            let n = self.inner.read_at(offset, buf)?;
            self.read.fetch_add(n as u64, Ordering::Relaxed);
            Ok(n)
        }
        fn stats(&self) -> SourceStats {
            self.inner.stats()
        }
    }

    fn counting(path: &Path) -> Arc<Counting> {
        Arc::new(Counting {
            inner: FileSource::open(path.to_str().unwrap()).unwrap(),
            read: AtomicU64::new(0),
        })
    }

    /// Opens the film as a stream does and starts a capture for it.
    fn play(cap: &Capture, src: Source, file_id: &str) -> (Box<dyn Demuxer>, Option<Session>) {
        let len = src.len().unwrap_or(0);
        let d = shared::container::open_with_chunk(src, OPEN_CHUNK).unwrap();
        let s = cap.session(file_id, d.info(), d.keyframes(), len);
        (d, s)
    }

    /// Reads packets into the session until `until` (or the end).
    fn read_through(d: &mut dyn Demuxer, s: &mut Session, until: Option<Us>) {
        loop {
            match d.read() {
                Ok(p) => {
                    if until.is_some_and(|u| p.pts > u) {
                        return;
                    }
                    s.packet(&p);
                }
                Err(Error::Eof) => return,
                Err(e) => panic!("{e}"),
            }
        }
    }

    fn capture(dir: &Path) -> Capture {
        capture_with(dir, Options::default().queue_bytes, |_, _| {})
    }

    fn capture_with(
        dir: &Path,
        queue_bytes: usize,
        finished: impl Fn(&str, usize) + Send + Sync + 'static,
    ) -> Capture {
        let opts = Options {
            queue_bytes,
            linger: Duration::from_millis(50),
        };
        let hooks = Hooks {
            known: Box::new(|id| id != "gone"),
            finished: Box::new(finished),
        };
        Capture::new(Some(dir.to_path_buf()), opts, hooks)
    }

    /// The strip the worker makes of the same film.
    fn worker_strip(film: &Path) -> Vec<u8> {
        let dir = test_dir("worker");
        let src: Source = Arc::new(FileSource::open(film.to_str().unwrap()).unwrap());
        let end = make(src, "f1", &dir, BATCH, &|| false);
        assert!(matches!(end, Outcome::Done { .. }), "{end:?}");
        let bin = std::fs::read(strip_path(&dir, "f1")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        bin
    }

    #[test]
    fn a_watched_film_gets_its_whole_strip_without_reading_anything_again() {
        let dir = test_dir("whole");
        let Some(film) = film(&dir) else { return };
        let finished: Arc<Mutex<Vec<(String, usize)>>> = Arc::default();
        let f = finished.clone();
        let cap = capture_with(&dir, 32 << 20, move |id, n| {
            f.lock().unwrap().push((id.to_string(), n))
        });
        let src = counting(&film);
        let (mut d, s) = play(&cap, src.clone(), "f1");
        let mut s = s.expect("a capture");
        read_through(d.as_mut(), &mut s, None);
        let played = src.read.load(Ordering::Relaxed);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));

        // The strip is the one the worker makes, byte for byte, and nothing more was read.
        let strip = std::fs::read(strip_path(&dir, "f1")).expect("a strip");
        assert!(strip == worker_strip(&film));
        assert_eq!(src.read.load(Ordering::Relaxed), played);
        assert!(!part_path(&dir, "f1").exists());
        assert_eq!(*finished.lock().unwrap(), vec![("f1".into(), 7)]);
        let st = cap.stats();
        assert_eq!((st.saved, st.finished, st.dropped), (7, 1, 0), "{st:?}");
        // Played again: nothing to do.
        assert!(play(&cap, src, "f1").1.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partly_watched_film_leaves_the_rest_to_the_worker() {
        let dir = test_dir("part");
        let Some(film) = film(&dir) else { return };
        let cap = capture(&dir);
        let (mut d, s) = play(&cap, counting(&film), "f1");
        let mut s = s.unwrap();
        // The first 25 s, then a seek away and the player closes.
        read_through(d.as_mut(), &mut s, Some(Us::from_secs(25)));
        s.seeked();
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        let part = part_path(&dir, "f1");
        let so_far = progress(&part).expect("some pictures");
        assert_eq!(so_far.total, 7);
        assert!((2..=3).contains(&so_far.done), "{so_far:?}");

        // Only the rest is decoded, one keyframe per run here.
        let end = make(counting(&film), "f1", &dir, 1, &|| false);
        let runs = so_far.total - so_far.done;
        assert_eq!(end, Outcome::Done { pictures: 7, runs });
        assert!(std::fs::read(strip_path(&dir, "f1")).unwrap() == worker_strip(&film));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_queue_never_holds_playback_up_and_leaves_the_keyframes_for_later() {
        let dir = test_dir("full");
        let Some(film) = film(&dir) else { return };
        let cap = capture_with(&dir, 1, |_, _| {});
        let (mut d, s) = play(&cap, counting(&film), "f1");
        let mut s = s.unwrap();
        read_through(d.as_mut(), &mut s, None);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        let st = cap.stats();
        assert_eq!((st.queued, st.dropped, st.saved), (0, 7, 0), "{st:?}");
        assert!(!part_path(&dir, "f1").exists());
        // Dropped keyframes go back: the next play (with room) takes them.
        let cap = capture(&dir);
        let (mut d, s) = play(&cap, counting(&film), "f1");
        let mut s = s.unwrap();
        read_through(d.as_mut(), &mut s, None);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        assert!(strip_path(&dir, "f1").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_keyframe_is_taken_while_the_worker_looks_at_what_is_saved() {
        let dir = test_dir("busy");
        let Some(film) = film(&dir) else { return };
        let cap = capture(&dir);
        let (mut d, s) = play(&cap, counting(&film), "f1");
        let mut s = s.unwrap();
        let job = s.job.clone();
        let (held, holding) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _looking = job.wanted();
            held.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        });
        holding.recv().unwrap();
        let first = loop {
            let p = d.read().unwrap();
            if p.track == s.video && p.key {
                break p;
            }
        };
        s.packet(&first);
        assert!(s.pending.is_some());
        worker.join().unwrap();
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_keyframe_cut_by_a_seek_is_given_back_not_saved() {
        let dir = test_dir("seek");
        let Some(film) = film(&dir) else { return };
        let cap = capture(&dir);
        let (mut d, s) = play(&cap, counting(&film), "f1");
        let mut s = s.unwrap();
        let first = loop {
            let p = d.read().unwrap();
            if p.track == s.video && p.key {
                break p;
            }
        };
        assert!(s.job.plan.pick_near(first.pts).is_some());
        s.packet(&first);
        s.seeked();
        assert_eq!(cap.stats().queued, 0);
        // Seen again and followed by another packet: whole, so it goes.
        s.packet(&first);
        let next = d.read().unwrap();
        s.packet(&Packet {
            track: s.video,
            key: false,
            pts: first.pts + Us(100_000),
            ..next
        });
        assert_eq!(cap.stats().queued, 1);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        assert_eq!(cap.stats().saved, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pictures_begun_for_another_and_a_made_strip_are_left_alone() {
        let dir = test_dir("other");
        let Some(film) = film(&dir) else { return };
        let src = counting(&film);
        let len = src.len().unwrap();
        let d = shared::container::open(src.clone()).unwrap();
        // The worker read another length for the film: what it began stays as it is.
        let plan = |len| Plan::new(&dir, "f1", d.info(), d.keyframes(), len).unwrap();
        let one = Pictures::from([(0, None)]);
        plan(len + 1).unfinished.add(&one, By::Worker).unwrap();
        let part = part_path(&dir, "f1");
        let before = std::fs::read(&part).unwrap();
        let cap = capture(&dir);
        let (mut d2, s) = play(&cap, src.clone(), "f1");
        let mut s = s.unwrap();
        read_through(d2.as_mut(), &mut s, None);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        assert_eq!(std::fs::read(&part).unwrap(), before);
        assert_eq!(cap.stats().skipped, 1);
        assert!(!strip_path(&dir, "f1").exists());

        // Once a strip is made, playback begins nothing beside it.
        std::fs::remove_file(&part).unwrap();
        std::fs::write(strip_path(&dir, "f1"), b"MCT2").unwrap();
        assert!(plan(len).unfinished.add(&one, By::Playback).is_err());
        assert!(!part.exists());
        assert!(play(&cap, src, "f1").1.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_film_the_library_dropped_gets_no_pictures() {
        let dir = test_dir("gone");
        let Some(film) = film(&dir) else { return };
        let cap = capture(&dir);
        let (mut d, s) = play(&cap, counting(&film), "gone");
        let mut s = s.unwrap();
        read_through(d.as_mut(), &mut s, None);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        assert!(!part_path(&dir, "gone").exists());
        assert_eq!(cap.stats().saved, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_state_folder_or_no_index_means_no_capture() {
        let hooks = Hooks {
            known: Box::new(|_| true),
            finished: Box::new(|_, _| {}),
        };
        let cap = Capture::new(None, Options::default(), hooks);
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/tests/data/clip.mkv");
        let (_, s) = play(&cap, counting(&clip), "f1");
        assert!(s.is_none());
        let dir = test_dir("noindex");
        let cap = capture(&dir);
        let d = shared::container::open(counting(&clip)).unwrap();
        assert!(cap.session("f1", d.info(), &[], 1).is_none());
        assert!(cap.session("../f1", d.info(), d.keyframes(), 1).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
