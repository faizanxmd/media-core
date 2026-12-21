//! One gate for "is anyone watching right now?", whatever the film streams over.
//!
//! `Handle::playing()` only sees `core://` connections to library files, so a TorBox stream
//! or a plain HTTP stream left background jobs (thumbnails, probes, downloads) free to take
//! the CPU and the network mid-film. Every stream registers here instead: `register` hands
//! back a `PlaybackGuard` that unregisters when it is dropped (the connection closed, the
//! thread returned or panicked). A prepared connection keeps its registration
//! while resting but counts as active only while loading or after takeover.
//!
//! Background work asks `should_yield_background()` (or a closure / flag from
//! `yield_check` / `subscribe_yield_flag`) between steps. `is_playing()` is a single atomic
//! load, so asking often costs nothing.
//!
//! Each session also carries where its viewer is (`PlaybackGuard::update_position`), so a
//! cloud cache can keep `[earliest viewer - back window, read position + ahead]` of a file
//! when several devices watch it (`min_play_offset_for_file`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// What a stream is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamKind {
    /// `core://` from a file in the library.
    LocalCore,
    /// `core://` from a cloud file (TorBox), read through the server.
    CloudCore,
    /// A plain HTTP byte stream (a player fetching the file itself).
    HttpStream,
}

/// One registered stream, as `/api/system` lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveSession {
    pub session_id: u64,
    pub kind: StreamKind,
    /// Whether the bytes come from the cloud (every `CloudCore`, and HTTP streams of cloud
    /// files).
    pub cloud: bool,
    /// The v2 file id, or the library-relative path of a local file.
    pub file_key: String,
    /// A title or path a person can read.
    pub label: String,
    /// The paired device's id; `None` for the token or this computer.
    pub device: Option<String>,
    pub started_at: Instant,
    /// Where the viewer is in the film (ms), when the stream knows.
    pub play_pos_ms: Option<i64>,
    /// The file byte offset the viewer is at, when the stream knows.
    pub play_byte_offset: Option<u64>,
    /// Media payload bytes written to the player so far, across seeks (`core://` only;
    /// protocol framing not counted). A snapshot taken when the list was made.
    pub media_bytes: u64,
}

/// A session in the map, with its byte counter: the stream adds to it without the lock.
struct Entry {
    idle: bool,
    session: ActiveSession,
    media_bytes: Arc<AtomicU64>,
}

impl Entry {
    fn snapshot(&self) -> ActiveSession {
        let mut s = self.session.clone();
        s.media_bytes = self.media_bytes.load(Ordering::Relaxed);
        s
    }
}

struct Inner {
    sessions: Mutex<BTreeMap<u64, Entry>>,
    /// Sessions registered now; read without the lock.
    active: AtomicUsize,
    /// Cloud sessions registered now.
    cloud_active: AtomicUsize,
    next_id: AtomicU64,
    /// Mirrors `active > 0`; handed out by `subscribe_yield_flag`.
    flag: Arc<AtomicBool>,
    /// After the last stream stops, background work still waits this long (a player that
    /// reconnects or seeks opens its next stream within it).
    cooldown: Duration,
    /// When the gate was made; `last_stop_ns` counts from it.
    base: Instant,
    /// Nanoseconds after `base` the last session ended, plus one (0: never).
    last_stop_ns: AtomicU64,
}

/// The playback gate. Cheap to clone: every clone is the same gate.
#[derive(Clone)]
pub struct ActivityGate {
    inner: Arc<Inner>,
}

impl Default for ActivityGate {
    fn default() -> Self {
        ActivityGate::new()
    }
}

impl std::fmt::Debug for ActivityGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActivityGate")
            .field("active", &self.inner.active.load(Ordering::Relaxed))
            .field("cooldown", &self.inner.cooldown)
            .finish()
    }
}

impl ActivityGate {
    /// A gate with no cooldown: background work may go the moment the last stream ends.
    pub fn new() -> ActivityGate {
        ActivityGate::with_cooldown(Duration::ZERO)
    }

    /// A gate where background work keeps waiting `cooldown` after the last stream ends (2 s
    /// suits production: a seek or reconnect opens the next stream well within it).
    pub fn with_cooldown(cooldown: Duration) -> ActivityGate {
        ActivityGate {
            inner: Arc::new(Inner {
                sessions: Mutex::new(BTreeMap::new()),
                active: AtomicUsize::new(0),
                cloud_active: AtomicUsize::new(0),
                next_id: AtomicU64::new(1),
                flag: Arc::new(AtomicBool::new(false)),
                cooldown,
                base: Instant::now(),
                last_stop_ns: AtomicU64::new(0),
            }),
        }
    }

    fn sessions(&self) -> MutexGuard<'_, BTreeMap<u64, Entry>> {
        // A guard dropped while unwinding must still unregister: never give up on poison.
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Registers a stream. Only idle prewarms can release the gate before close. A `CloudCore`
    /// stream counts as cloud; use `register_with` for an HTTP stream of a cloud file.
    pub fn register(
        &self,
        kind: StreamKind,
        file_key: impl Into<String>,
        label: impl Into<String>,
        device: Option<String>,
    ) -> PlaybackGuard {
        let cloud = kind == StreamKind::CloudCore;
        self.register_with(kind, cloud, file_key, label, device)
    }

    /// `register`, saying whether the bytes come from the cloud.
    pub fn register_with(
        &self,
        kind: StreamKind,
        cloud: bool,
        file_key: impl Into<String>,
        label: impl Into<String>,
        device: Option<String>,
    ) -> PlaybackGuard {
        let cloud = cloud || kind == StreamKind::CloudCore;
        let session_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let session = ActiveSession {
            session_id,
            kind,
            cloud,
            file_key: file_key.into(),
            label: label.into(),
            device,
            started_at: Instant::now(),
            play_pos_ms: None,
            play_byte_offset: None,
            media_bytes: 0,
        };
        let media_bytes = Arc::new(AtomicU64::new(0));
        {
            // The map, the counters and the flag change together under the lock, so the flag
            // never disagrees with the count once the lock is let go.
            let mut map = self.sessions();
            map.insert(
                session_id,
                Entry {
                    idle: false,
                    session,
                    media_bytes: media_bytes.clone(),
                },
            );
            self.activate(cloud);
        }
        PlaybackGuard {
            gate: self.clone(),
            session_id,
            media_bytes,
        }
    }

    fn unregister(&self, session_id: u64) {
        let mut map = self.sessions();
        let Some(e) = map.remove(&session_id) else {
            return;
        };
        if !e.idle {
            self.deactivate(e.session.cloud);
        }
    }

    // Called only under the sessions lock, including on prewarm handover.
    fn activate(&self, cloud: bool) {
        self.inner.active.fetch_add(1, Ordering::SeqCst);
        if cloud {
            self.inner.cloud_active.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.flag.store(true, Ordering::SeqCst);
    }

    fn deactivate(&self, cloud: bool) {
        if cloud {
            self.inner.cloud_active.fetch_sub(1, Ordering::SeqCst);
        }
        if self.inner.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            let ns = u64::try_from(self.inner.base.elapsed().as_nanos()).unwrap_or(u64::MAX - 1);
            self.inner
                .last_stop_ns
                .store(ns.saturating_add(1), Ordering::SeqCst);
            self.inner.flag.store(false, Ordering::SeqCst);
        }
    }

    /// Whether any stream is active (including prewarm loading, excluding idle prewarms). One atomic load.
    pub fn is_playing(&self) -> bool {
        self.inner.active.load(Ordering::SeqCst) > 0
    }

    /// Whether any stream reads from the cloud.
    pub fn is_cloud_playing(&self) -> bool {
        self.inner.cloud_active.load(Ordering::SeqCst) > 0
    }

    /// Whether background work should stand aside: something plays, or the last stream ended
    /// less than the cooldown ago.
    pub fn should_yield_background(&self) -> bool {
        if self.is_playing() {
            return true;
        }
        if self.inner.cooldown.is_zero() {
            return false;
        }
        match self.inner.last_stop_ns.load(Ordering::SeqCst) {
            0 => false,
            stopped => {
                let now = self.inner.base.elapsed().as_nanos();
                let since = now.saturating_sub(u128::from(stopped - 1));
                since < self.inner.cooldown.as_nanos()
            }
        }
    }

    /// A closure for code that takes `&dyn Fn() -> bool` (thumbnails, probes): true while
    /// background work should yield. It owns a clone of the gate, so it can move to a thread.
    pub fn yield_check(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let gate = self.clone();
        move || gate.should_yield_background()
    }

    /// A shared flag that is true exactly while a stream is active (it doesn't wait out the
    /// cooldown: use `yield_check` for that). Every call returns the same flag.
    pub fn subscribe_yield_flag(&self) -> Arc<AtomicBool> {
        self.inner.flag.clone()
    }

    /// Active streams, excluding idle prewarms, oldest first, one per device and file (a player may hold a few
    /// connections to the same film: the oldest stands for them).
    pub fn active_sessions(&self) -> Vec<ActiveSession> {
        let mut all: Vec<ActiveSession> = self
            .sessions()
            .values()
            .filter(|e| !e.idle)
            .map(Entry::snapshot)
            .collect();
        all.sort_by_key(|s| (s.started_at, s.session_id));
        let mut out: Vec<ActiveSession> = Vec::with_capacity(all.len());
        for s in all {
            if !out
                .iter()
                .any(|o| o.device == s.device && o.file_key == s.file_key)
            {
                out.push(s);
            }
        }
        out
    }

    /// Every stream open now (no merging), oldest first.
    pub fn all_sessions(&self) -> Vec<ActiveSession> {
        let mut all: Vec<ActiveSession> = self.sessions().values().map(Entry::snapshot).collect();
        all.sort_by_key(|s| (s.started_at, s.session_id));
        all
    }

    /// The earliest byte offset any viewer of `file_key` is at: a cache keeps from there
    /// (less its back window) so no viewer's position is thrown out under them.
    pub fn min_play_offset_for_file(&self, file_key: &str) -> Option<u64> {
        self.sessions()
            .values()
            .filter(|e| !e.idle)
            .map(|e| &e.session)
            .filter(|s| s.file_key == file_key)
            .filter_map(|s| s.play_byte_offset)
            .min()
    }
}

/// A registered stream; dropping it unregisters the stream.
#[must_use = "the stream counts as playing only while the guard lives"]
pub struct PlaybackGuard {
    gate: ActivityGate,
    session_id: u64,
    media_bytes: Arc<AtomicU64>,
}

impl PlaybackGuard {
    /// The sender has stopped at a prewarm boundary. Keep the open file visible
    /// to eviction checks, but release the background gate until the player takes it.
    pub(crate) fn prewarm_idle(&self, idle: bool) {
        let mut sessions = self.gate.sessions();
        let Some(entry) = sessions.get_mut(&self.session_id) else {
            return;
        };
        if entry.idle == idle {
            return;
        }
        entry.idle = idle;
        if idle {
            self.gate.deactivate(entry.session.cloud);
        } else {
            self.gate.activate(entry.session.cloud);
        }
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Records where the viewer is: the film time (ms) and the file byte offset, each when
    /// known. `None` leaves that one as it was.
    pub fn update_position(&self, play_pos_ms: Option<i64>, play_byte_offset: Option<u64>) {
        let mut map = self.gate.sessions();
        if let Some(s) = map.get_mut(&self.session_id).map(|e| &mut e.session) {
            if play_pos_ms.is_some() {
                s.play_pos_ms = play_pos_ms;
            }
            if play_byte_offset.is_some() {
                s.play_byte_offset = play_byte_offset;
            }
        }
    }

    /// The session's media byte counter: a stream adds each packet's payload to it (one
    /// relaxed atomic add, no lock), and `/api/v2/cache` reads it.
    pub fn media_bytes(&self) -> Arc<AtomicU64> {
        self.media_bytes.clone()
    }

    /// Changes the label shown for the stream (a title learnt after opening).
    pub fn set_label(&self, label: impl Into<String>) {
        if let Some(e) = self.gate.sessions().get_mut(&self.session_id) {
            e.session.label = label.into();
        }
    }
}

impl std::fmt::Debug for PlaybackGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaybackGuard")
            .field("session_id", &self.session_id)
            .finish()
    }
}

impl Drop for PlaybackGuard {
    fn drop(&mut self) {
        self.gate.unregister(self.session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resting_prewarms_leave_other_viewers_active_and_keep_their_identity() {
        let gate = ActivityGate::new();
        let flag = gate.subscribe_yield_flag();
        let warm = gate.register(StreamKind::CloudCore, "film", "A", None);
        warm.update_position(Some(0), Some(1));
        let viewer = gate.register(StreamKind::CloudCore, "film", "A", None);
        viewer.update_position(Some(5000), Some(999));
        warm.prewarm_idle(true);
        warm.prewarm_idle(true);
        assert_eq!(gate.min_play_offset_for_file("film"), Some(999));
        assert_eq!(gate.active_sessions()[0].session_id, viewer.session_id());
        assert!(gate.is_cloud_playing() && flag.load(Ordering::SeqCst));
        drop(viewer);
        assert!(!gate.is_cloud_playing() && !flag.load(Ordering::SeqCst));
        assert_eq!(gate.all_sessions().len(), 1);
        warm.prewarm_idle(false);
        warm.prewarm_idle(false);
        assert_eq!(gate.active_sessions()[0].session_id, warm.session_id());
        warm.prewarm_idle(true);
        drop(warm);
        assert!(!gate.is_playing());
        assert!(gate.all_sessions().is_empty());
    }

    #[test]
    fn each_kind_counts_as_playing_until_its_guard_drops() {
        let gate = ActivityGate::new();
        assert!(!gate.is_playing());
        assert!(!gate.should_yield_background());
        for kind in [
            StreamKind::LocalCore,
            StreamKind::CloudCore,
            StreamKind::HttpStream,
        ] {
            let g = gate.register(kind, "Movies/A (2020)/A (2020).mkv", "A", None);
            assert!(gate.is_playing(), "{kind:?}");
            assert!(gate.should_yield_background(), "{kind:?}");
            assert_eq!(gate.is_cloud_playing(), kind == StreamKind::CloudCore);
            assert_eq!(gate.active_sessions().len(), 1);
            assert_eq!(gate.active_sessions()[0].kind, kind);
            drop(g);
            assert!(!gate.is_playing(), "{kind:?}");
            assert!(!gate.is_cloud_playing());
            assert!(gate.active_sessions().is_empty());
        }
    }

    #[test]
    fn a_cloud_http_stream_counts_as_cloud() {
        let gate = ActivityGate::new();
        let local = gate.register(StreamKind::HttpStream, "Shows/B/B.mkv", "B", None);
        assert!(gate.is_playing() && !gate.is_cloud_playing());
        let cloud = gate.register_with(StreamKind::HttpStream, true, "tb-1234", "C", None);
        assert!(gate.is_cloud_playing());
        drop(cloud);
        assert!(!gate.is_cloud_playing() && gate.is_playing());
        drop(local);
        assert!(!gate.is_playing());
    }

    #[test]
    fn clones_share_one_gate() {
        let gate = ActivityGate::new();
        let other = gate.clone();
        let g = other.register(StreamKind::CloudCore, "tb-1", "X", None);
        assert!(gate.is_playing());
        let flag = gate.subscribe_yield_flag();
        assert!(flag.load(Ordering::SeqCst));
        assert!(Arc::ptr_eq(&flag, &other.subscribe_yield_flag()));
        drop(g);
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn the_cooldown_holds_background_work_back_a_little_longer() {
        let gate = ActivityGate::with_cooldown(Duration::from_millis(150));
        // Nothing ever played: no reason to wait.
        assert!(!gate.should_yield_background());
        let g = gate.register(StreamKind::LocalCore, "a.mkv", "a", None);
        let check = gate.yield_check();
        assert!(check());
        drop(g);
        assert!(!gate.is_playing());
        assert!(gate.should_yield_background(), "inside the cooldown");
        assert!(check());
        // The flag mirrors streams only.
        assert!(!gate.subscribe_yield_flag().load(Ordering::SeqCst));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!gate.should_yield_background(), "after the cooldown");
        assert!(!check());
    }

    #[test]
    fn sessions_list_oldest_first_one_per_device_and_file() {
        let gate = ActivityGate::new();
        let tv = Some("tv-1".to_string());
        let phone = Some("phone-1".to_string());
        let a = gate.register(StreamKind::LocalCore, "f1", "Film One", tv.clone());
        std::thread::sleep(Duration::from_millis(2));
        // The same TV opens a second connection to the same film: listed once.
        let a2 = gate.register(StreamKind::LocalCore, "f1", "Film One", tv.clone());
        let b = gate.register(StreamKind::CloudCore, "f2", "Film Two", phone.clone());
        let c = gate.register(StreamKind::HttpStream, "f1", "Film One", phone.clone());
        let list = gate.active_sessions();
        assert_eq!(
            list.iter()
                .map(|s| (s.device.clone(), s.file_key.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (tv.clone(), "f1"),
                (phone.clone(), "f2"),
                (phone.clone(), "f1")
            ]
        );
        assert_eq!(list[0].session_id, a.session_id());
        assert_eq!(gate.all_sessions().len(), 4);
        drop(a);
        // The other connection now stands for the TV.
        let list = gate.active_sessions();
        assert_eq!(list[0].session_id, a2.session_id());
        drop((a2, b, c));
        assert!(gate.active_sessions().is_empty());
    }

    #[test]
    fn the_earliest_viewer_of_a_file_pins_the_cache() {
        let gate = ActivityGate::new();
        assert_eq!(gate.min_play_offset_for_file("f1"), None);
        let tv = gate.register(StreamKind::CloudCore, "f1", "F", Some("tv".into()));
        let phone = gate.register(StreamKind::CloudCore, "f1", "F", Some("phone".into()));
        let other = gate.register(StreamKind::CloudCore, "f2", "G", Some("mac".into()));
        // Positions not known yet.
        assert_eq!(gate.min_play_offset_for_file("f1"), None);
        tv.update_position(Some(600_000), Some(900_000_000));
        assert_eq!(gate.min_play_offset_for_file("f1"), Some(900_000_000));
        phone.update_position(Some(60_000), Some(80_000_000));
        other.update_position(None, Some(1_000));
        assert_eq!(gate.min_play_offset_for_file("f1"), Some(80_000_000));
        assert_eq!(gate.min_play_offset_for_file("f2"), Some(1_000));
        // A partial update keeps the other field.
        phone.update_position(Some(61_000), None);
        let s = gate
            .all_sessions()
            .into_iter()
            .find(|s| s.session_id == phone.session_id())
            .unwrap();
        assert_eq!(
            (s.play_pos_ms, s.play_byte_offset),
            (Some(61_000), Some(80_000_000))
        );
        drop(phone);
        assert_eq!(gate.min_play_offset_for_file("f1"), Some(900_000_000));
        drop(tv);
        assert_eq!(gate.min_play_offset_for_file("f1"), None);
        drop(other);
    }

    #[test]
    fn a_panicking_stream_still_unregisters() {
        let gate = ActivityGate::new();
        let g2 = gate.clone();
        let res = std::thread::spawn(move || {
            let _guard = g2.register(StreamKind::CloudCore, "f1", "F", None);
            assert!(g2.is_playing());
            panic!("the connection thread died");
        })
        .join();
        assert!(res.is_err());
        assert!(!gate.is_playing());
        assert!(!gate.is_cloud_playing());
        assert!(gate.active_sessions().is_empty());

        // Also when the panic happens while the session lock is poisoned by someone else.
        let keep = gate.register(StreamKind::LocalCore, "f2", "G", None);
        let g3 = gate.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = g3.sessions();
            panic!("poison the lock");
        }));
        drop(keep);
        assert!(!gate.is_playing());
        let again = gate.register(StreamKind::HttpStream, "f3", "H", None);
        assert!(gate.is_playing());
        drop(again);
        assert!(!gate.is_playing());
    }

    #[test]
    fn many_threads_register_and_drop_without_losing_count() {
        let gate = ActivityGate::new();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let g = gate.clone();
                std::thread::spawn(move || {
                    for j in 0..200 {
                        let guard = g.register(
                            if j % 2 == 0 {
                                StreamKind::CloudCore
                            } else {
                                StreamKind::LocalCore
                            },
                            format!("f{i}"),
                            "x",
                            None,
                        );
                        guard.update_position(Some(j), Some(j as u64));
                        assert!(g.is_playing());
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert!(!gate.is_playing());
        assert!(!gate.is_cloud_playing());
        assert!(!gate.subscribe_yield_flag().load(Ordering::SeqCst));
    }
}
