//! Scrub pictures from the keyframes a cloud stream already reads for playback.
//!
//! Making a strip for a cloud film reads each picked keyframe through the cache (see
//! `thumbs_v2.rs`). But while someone watches, those same keyframes pass through the engine
//! on their way to the player. Here a stream hands over each keyframe that is one of the
//! strip's picks, and a background worker decodes it into the same `MCK2` checkpoint the
//! idle run keeps. So a watched stretch of a film has its previews without a second
//! download, and the idle run only fills in what playback never reached.
//!
//! The playback side never waits: a picked keyframe is copied into a bounded queue (by count
//! and by bytes), and when the queue is full it is simply not kept; the idle run reads it
//! later. Everything else (decoding with a polite ffmpeg, writing the checkpoint) happens on
//! the worker. Only pictures that decoded are written: a keyframe that didn't (or a frame
//! cut short by a seek or the stream closing) is left for the idle run, so playback never
//! marks a picture as missing.
//!
//! The checkpoint is shared with the idle run through `thumbs_v2::Plan`: the same header
//! (file id, picks, length), appended under one lock, records whole or not at all. A
//! checkpoint started with another header is left alone. When playback has filled every
//! pick, the worker writes the strip itself.

use crate::thumbs_v2::{self, Plan};
use coreplayer::media::{MediaInfo, Packet};
use coreplayer::Us;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct CaptureOptions {
    /// Keyframes waiting for the worker, at most.
    pub queue_items: usize,
    /// Bytes of keyframes waiting or being decoded, at most.
    pub queue_bytes: usize,
    /// Keyframes decoded per ffmpeg run.
    pub batch_size: usize,
    /// How long the first keyframe of a batch waits for more before the batch is decoded.
    pub linger: Duration,
    /// One ffmpeg run taking longer than this is stopped.
    pub ffmpeg_timeout: Duration,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        CaptureOptions {
            queue_items: 32,
            queue_bytes: 32 << 20,
            batch_size: thumbs_v2::DEFAULT_BATCH_SIZE,
            linger: Duration::from_secs(15),
            ffmpeg_timeout: Duration::from_secs(120),
        }
    }
}

/// Whether the library still has a file (a removed file gets no new checkpoint).
pub type KnownHook = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// Called with the file id and picture count when playback finished a strip.
pub type FinishedHook = Arc<dyn Fn(&str, usize) + Send + Sync>;

/// Counters, for diagnostics and tests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureStats {
    /// Picked keyframes copied into the queue.
    pub queued: u64,
    /// Picked keyframes not kept because the queue was full.
    pub dropped: u64,
    /// Pictures written to checkpoints.
    pub saved: u64,
    /// Keyframes that didn't decode (left for the idle run).
    pub undecoded: u64,
    /// Strips playback finished.
    pub finished: u64,
    /// Checkpoints left alone (another run's header) or that couldn't be written.
    pub skipped: u64,
}

#[derive(Default)]
struct Counters {
    queued: AtomicU64,
    dropped: AtomicU64,
    saved: AtomicU64,
    undecoded: AtomicU64,
    finished: AtomicU64,
    skipped: AtomicU64,
}

struct Shared {
    v2_dir: PathBuf,
    opts: CaptureOptions,
    counters: Counters,
    /// Bytes queued or in the worker's current batch.
    queued_bytes: AtomicUsize,
    stop: AtomicBool,
    known: Mutex<Option<KnownHook>>,
    finished: Mutex<Option<FinishedHook>>,
}

/// One file's capture, shared by every stream of it.
struct Job {
    plan: Plan,
    /// Picks not yet saved, queued or being decoded.
    wanted: Mutex<HashSet<i64>>,
    /// Nothing more is taken (strip made, another run's checkpoint, file gone).
    done: AtomicBool,
    loaded: AtomicBool,
}

impl Job {
    fn release(&self, pick: i64) {
        if !self.done.load(Ordering::Relaxed) {
            if let Ok(mut w) = self.wanted.lock() {
                w.insert(pick);
            }
        }
    }
}

enum Msg {
    /// Reads what the checkpoint already holds, so those keyframes aren't copied again.
    Load(Arc<Job>),
    Keyframe {
        job: Arc<Job>,
        pick: Us,
        data: Vec<u8>,
    },
    /// Decodes what is waiting now, then answers (tests).
    Flush(SyncSender<()>),
}

/// The engine's capture: one worker, started with the first stream that uses it.
pub struct Capture {
    shared: Option<Arc<Shared>>,
    tx: Mutex<Option<SyncSender<Msg>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    jobs: Mutex<HashMap<String, Weak<Job>>>,
}

impl Capture {
    /// `v2_dir`: where `thumbs/` lives; None turns capture off.
    pub fn new(v2_dir: Option<PathBuf>, opts: CaptureOptions) -> Capture {
        Capture {
            shared: v2_dir.map(|v2_dir| {
                Arc::new(Shared {
                    v2_dir,
                    opts,
                    counters: Counters::default(),
                    queued_bytes: AtomicUsize::new(0),
                    stop: AtomicBool::new(false),
                    known: Mutex::new(None),
                    finished: Mutex::new(None),
                })
            }),
            tx: Mutex::new(None),
            worker: Mutex::new(None),
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_hooks(&self, known: KnownHook, finished: FinishedHook) {
        if let Some(s) = &self.shared {
            *s.known.lock().unwrap_or_else(|p| p.into_inner()) = Some(known);
            *s.finished.lock().unwrap_or_else(|p| p.into_inner()) = Some(finished);
        }
    }

    pub fn stats(&self) -> CaptureStats {
        let Some(s) = &self.shared else {
            return CaptureStats::default();
        };
        let c = &s.counters;
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        CaptureStats {
            queued: get(&c.queued),
            dropped: get(&c.dropped),
            saved: get(&c.saved),
            undecoded: get(&c.undecoded),
            finished: get(&c.finished),
            skipped: get(&c.skipped),
        }
    }

    /// A capture for one stream of `file_id`, from the manifest it plays: None when there is
    /// nothing to do (capture off, the strip made, no usable index or codec). Cheap: no file
    /// is read here.
    pub fn session(
        &self,
        file_id: &str,
        info: &MediaInfo,
        keyframes: &[Us],
        src_len: u64,
    ) -> Option<Session> {
        let shared = self.shared.as_ref()?;
        if shared.stop.load(Ordering::Relaxed)
            || thumbs_v2::strip_path(&shared.v2_dir, file_id).is_file()
        {
            return None;
        }
        let plan = Plan::from_index(file_id, info, keyframes, src_len)?;
        let tx = self.sender(shared)?;
        let (job, fresh) = {
            let mut jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
            jobs.retain(|_, j| j.strong_count() > 0);
            match jobs.get(file_id).and_then(Weak::upgrade) {
                Some(j) if j.plan.header == plan.header && !j.done.load(Ordering::Relaxed) => {
                    (j, false)
                }
                _ => {
                    let j = Arc::new(Job {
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
            // Not kept when the queue is full: the worker loads it with its first keyframe.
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
        let (t, rx) = mpsc::sync_channel(shared.opts.queue_items.max(1));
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
    video: coreplayer::media::TrackId,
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
        // Another stream of the file holding the set only costs this keyframe.
        let claimed = match self.job.wanted.try_lock() {
            Ok(mut w) => w.remove(&pick.0),
            Err(_) => false,
        };
        if claimed {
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
            s.counters.dropped.fetch_add(1, Ordering::Relaxed);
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
                s.counters.queued.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                s.queued_bytes.fetch_sub(len, Ordering::Relaxed);
                s.counters.dropped.fetch_add(1, Ordering::Relaxed);
                self.job.release(pick.0);
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Whether the last keyframe held is whole isn't known: the idle run reads it.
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
                if batch.len() >= s.opts.batch_size.max(1) {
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

/// Takes what the checkpoint already holds off the job's wanted list; a made strip ends it.
fn load(s: &Shared, job: &Job) {
    if job.loaded.swap(true, Ordering::Relaxed) {
        return;
    }
    if thumbs_v2::strip_path(&s.v2_dir, &job.plan.file_id).is_file() {
        job.done.store(true, Ordering::Relaxed);
        return;
    }
    let saved = job.plan.saved(&s.v2_dir);
    if let Ok(mut w) = job.wanted.lock() {
        w.retain(|p| !saved.contains_key(p));
    }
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

fn save(s: &Shared, job: &Job, keyframes: Vec<Keyframe>) {
    load(s, job);
    if job.done.load(Ordering::Relaxed) {
        return;
    }
    let file_id = job.plan.file_id.as_str();
    let known = s.known.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if known.is_some_and(|k| !k(file_id)) {
        job.done.store(true, Ordering::Relaxed);
        return;
    }
    // Saved by the idle run (or another stream) since it was queued: not decoded twice.
    let saved = job.plan.saved(&s.v2_dir);
    let keyframes: Vec<Keyframe> = keyframes
        .into_iter()
        .filter(|(p, _)| !saved.contains_key(&p.0))
        .collect();
    if keyframes.is_empty() {
        return;
    }
    let packets: Vec<&[u8]> = keyframes.iter().map(|(_, d)| d.as_slice()).collect();
    let stop = || s.stop.load(Ordering::Relaxed);
    let Some(pictures) = job.plan.decode(&packets, s.opts.ffmpeg_timeout, &stop) else {
        // Stopped: the keyframes go back for a later stream or the idle run.
        for (p, _) in &keyframes {
            job.release(p.0);
        }
        return;
    };
    let mut records = Vec::new();
    for ((pick, _), pic) in keyframes.iter().zip(pictures) {
        match pic {
            Some(jpeg) => records.push((pick.0, Some(jpeg))),
            None => {
                s.counters.undecoded.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    if records.is_empty() {
        return;
    }
    match job.plan.save(&s.v2_dir, &records) {
        Ok(on_disk) => {
            s.counters
                .saved
                .fetch_add(records.len() as u64, Ordering::Relaxed);
            if job.plan.picks.iter().all(|p| on_disk.contains_key(&p.0)) {
                if let Some(frames) = job.plan.finish(&s.v2_dir) {
                    job.done.store(true, Ordering::Relaxed);
                    s.counters.finished.fetch_add(1, Ordering::Relaxed);
                    let hook = s.finished.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    if let Some(h) = hook {
                        h(file_id, frames);
                    }
                }
            }
        }
        Err(_) => {
            // Another run's checkpoint (or a disk error): this file is left to the idle run.
            job.done.store(true, Ordering::Relaxed);
            s.counters.skipped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_decode;
    use coreplayer::container::Demuxer;
    use coreplayer::io::{ByteSource, FileSource, Source, SourceStats};
    use coreplayer::Error;
    use std::path::Path;
    use std::process::{Command, Stdio};

    fn test_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "thumbs-capture-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A 62 s H.264 film with a keyframe every second: 7 picks. None without libx264.
    fn film(dir: &Path) -> Option<PathBuf> {
        if !audio_decode::available() {
            eprintln!("no ffmpeg: skipped");
            return None;
        }
        let out = dir.join("film.mkv");
        let ok = Command::new(audio_decode::ffmpeg())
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
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> coreplayer::Result<usize> {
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
        let d = coreplayer::container::open_with_chunk(src, 256 * 1024).unwrap();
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

    fn quick() -> CaptureOptions {
        CaptureOptions {
            linger: Duration::from_millis(50),
            ..CaptureOptions::default()
        }
    }

    fn whole_strip(film: &Path) -> thumbs_v2::Generated {
        let src: Source = Arc::new(FileSource::open(film.to_str().unwrap()).unwrap());
        thumbs_v2::generate_strip(src, "f1", None, &thumbs_v2::Options::default(), &|| false)
            .unwrap()
    }

    #[test]
    fn a_watched_film_gets_its_whole_strip_without_reading_anything_again() {
        let dir = test_dir("whole");
        let Some(film) = film(&dir) else { return };
        let cap = Capture::new(Some(dir.clone()), quick());
        let finished: Arc<Mutex<Vec<(String, usize)>>> = Arc::default();
        let f = finished.clone();
        cap.set_hooks(
            Arc::new(|_| true),
            Arc::new(move |id, n| f.lock().unwrap().push((id.to_string(), n))),
        );
        let src = counting(&film);
        let (mut d, s) = play(&cap, src.clone(), "f1");
        let mut s = s.expect("a capture");
        read_through(d.as_mut(), &mut s, None);
        let played = src.read.load(Ordering::Relaxed);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));

        // The strip is the one the idle run makes, byte for byte, and nothing more was read.
        let strip = std::fs::read(thumbs_v2::strip_path(&dir, "f1")).expect("a strip");
        let whole = whole_strip(&film);
        assert_eq!(strip, whole.bin);
        assert_eq!(src.read.load(Ordering::Relaxed), played);
        assert!(!thumbs_v2::part_path(&dir, "f1").exists());
        assert_eq!(*finished.lock().unwrap(), vec![("f1".into(), whole.frames)]);
        let st = cap.stats();
        assert_eq!((st.saved, st.finished, st.dropped), (7, 1, 0), "{st:?}");
        // Played again: nothing to do.
        assert!(play(&cap, src, "f1").1.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partly_watched_film_leaves_a_checkpoint_the_idle_run_finishes() {
        let dir = test_dir("part");
        let Some(film) = film(&dir) else { return };
        let cap = Capture::new(Some(dir.clone()), quick());
        let (mut d, s) = play(&cap, counting(&film), "f1");
        let mut s = s.unwrap();
        // The first 25 s, then a seek away and the player closes.
        read_through(d.as_mut(), &mut s, Some(Us::from_secs(25)));
        s.seeked();
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        let part = thumbs_v2::part_path(&dir, "f1");
        let (done, total) = thumbs_v2::checkpoint_progress(&part, "f1").expect("a checkpoint");
        assert_eq!(total, 7);
        assert!((2..=3).contains(&done), "{done}");
        // A scrub can use them now.
        assert_eq!(
            thumbs_v2::partial_strip(&part, "f1").map(|p| p.1),
            Some(done)
        );

        // Idle: only the rest is decoded, one keyframe per run here.
        let opts = thumbs_v2::Options {
            batch_size: 1,
            ..thumbs_v2::Options::default()
        };
        let src: Source = counting(&film);
        let g = thumbs_v2::generate_strip(src, "f1", Some(&part), &opts, &|| false).unwrap();
        assert_eq!((g.batch_runs, g.single_runs), (0, total - done));
        assert_eq!(g.bin, whole_strip(&film).bin);
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_queue_never_holds_playback_up_and_leaves_the_keyframes_for_later() {
        let dir = test_dir("full");
        let Some(film) = film(&dir) else { return };
        let cap = Capture::new(
            Some(dir.clone()),
            CaptureOptions {
                queue_bytes: 1,
                ..quick()
            },
        );
        let (mut d, s) = play(&cap, counting(&film), "f1");
        let mut s = s.unwrap();
        read_through(d.as_mut(), &mut s, None);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        let st = cap.stats();
        assert_eq!((st.queued, st.dropped, st.saved), (0, 7, 0), "{st:?}");
        assert!(!thumbs_v2::part_path(&dir, "f1").exists());
        // Dropped keyframes go back: the next play (with room) takes them.
        let cap = Capture::new(Some(dir.clone()), quick());
        let (mut d, s) = play(&cap, counting(&film), "f1");
        let mut s = s.unwrap();
        read_through(d.as_mut(), &mut s, None);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        assert!(thumbs_v2::strip_path(&dir, "f1").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_keyframe_cut_by_a_seek_is_given_back_not_saved() {
        let dir = test_dir("seek");
        let Some(film) = film(&dir) else { return };
        let cap = Capture::new(Some(dir.clone()), quick());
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
    fn another_runs_checkpoint_and_a_made_strip_are_left_alone() {
        let dir = test_dir("other");
        let Some(film) = film(&dir) else { return };
        let src = counting(&film);
        let len = src.len().unwrap();
        let d = coreplayer::container::open(src.clone()).unwrap();
        // The idle run read another length for the file: its checkpoint stays as it is.
        let other = Plan::from_index("f1", d.info(), d.keyframes(), len + 1).unwrap();
        other.save(&dir, &[(other.picks[0].0, None)]).unwrap();
        let part = thumbs_v2::part_path(&dir, "f1");
        let before = std::fs::read(&part).unwrap();
        let cap = Capture::new(Some(dir.clone()), quick());
        let (mut d2, s) = play(&cap, src.clone(), "f1");
        let mut s = s.unwrap();
        read_through(d2.as_mut(), &mut s, None);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        assert_eq!(std::fs::read(&part).unwrap(), before);
        assert_eq!(cap.stats().skipped, 1);
        assert!(!thumbs_v2::strip_path(&dir, "f1").exists());

        // Once a strip is made, playback starts no checkpoint beside it.
        std::fs::remove_file(&part).unwrap();
        std::fs::write(thumbs_v2::strip_path(&dir, "f1"), b"MCT2").unwrap();
        let ours = Plan::from_index("f1", d.info(), d.keyframes(), len).unwrap();
        assert!(ours
            .save(&dir, &[(ours.picks[0].0, Some(vec![1]))])
            .is_err());
        assert!(!part.exists());
        assert!(play(&cap, src, "f1").1.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_the_library_dropped_gets_no_checkpoint() {
        let dir = test_dir("gone");
        let Some(film) = film(&dir) else { return };
        let cap = Capture::new(Some(dir.clone()), quick());
        cap.set_hooks(Arc::new(|_| false), Arc::new(|_, _| {}));
        let (mut d, s) = play(&cap, counting(&film), "f1");
        let mut s = s.unwrap();
        read_through(d.as_mut(), &mut s, None);
        drop(s);
        assert!(cap.flush(Duration::from_secs(60)));
        assert!(!thumbs_v2::part_path(&dir, "f1").exists());
        assert_eq!(cap.stats().saved, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_state_folder_or_no_index_means_no_capture() {
        let cap = Capture::new(None, quick());
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/clip.mkv");
        let (_, s) = play(&cap, counting(&clip), "f1");
        assert!(s.is_none());
        let dir = test_dir("noindex");
        let cap = Capture::new(Some(dir.clone()), quick());
        let d = coreplayer::container::open(counting(&clip)).unwrap();
        assert!(cap.session("f1", d.info(), &[], 1).is_none());
        assert!(cap.session("../f1", d.info(), d.keyframes(), 1).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
