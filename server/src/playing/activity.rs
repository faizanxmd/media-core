//! Whether anyone is watching right now, whatever the film comes over.
//!
//! Every stream registers here and gets a `PlaybackGuard`, which takes it off the list when it
//! is dropped, also when its thread panics. Background work (pictures, probes, copies) asks
//! `should_yield_background` between its steps and stands aside. A head start that is resting
//! stays on the list, so its film isn't thrown out, but doesn't count as watching.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// What a stream goes over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Over {
    /// Our own Protocol (`core://`).
    Protocol,
    /// Plain HTTP: a player fetching the file itself.
    Http,
}

impl Over {
    /// What the Journal and the web page call it.
    pub fn name(self, cloud: bool) -> &'static str {
        match (self, cloud) {
            (Over::Protocol, false) => "local_core",
            (Over::Protocol, true) => "cloud_core",
            (Over::Http, _) => "http",
        }
    }
}

/// One stream, as `/api/v2/cache` lists them.
#[derive(Clone, Debug)]
pub struct ActiveSession {
    pub session_id: u64,
    pub over: Over,
    /// The film's bytes come from TorBox.
    pub cloud: bool,
    /// The v2 file id, or the library-relative path of a local file.
    pub file_key: String,
    /// A title or path a person can read.
    pub label: String,
    /// The paired device's id; `None` for the token or this computer.
    pub device: Option<String>,
    pub started_at: Instant,
    /// Where the viewer is, in the film (ms) and in its file, when the stream knows.
    pub play_pos_ms: Option<i64>,
    pub play_byte_offset: Option<u64>,
    /// The film's own bytes sent so far, which the stream counts itself (not over HTTP).
    pub media_bytes: Arc<AtomicU64>,
    /// A head start waiting for its player.
    resting: bool,
    /// Its film was deleted.
    stopped: bool,
}

#[derive(Default)]
struct Streams {
    /// By number, so the oldest first.
    open: BTreeMap<u64, ActiveSession>,
    last_id: u64,
    /// How to tell a stream that its film was deleted, by number.
    stops: BTreeMap<u64, Box<dyn Fn() + Send>>,
    /// When the last one that counted as watching ended.
    quiet_since: Option<Instant>,
}

impl Streams {
    fn playing(&self) -> bool {
        self.open.values().any(|s| !s.resting)
    }

    fn one_stopped(&mut self) {
        if !self.playing() {
            self.quiet_since = Some(Instant::now());
        }
    }
}

/// The playback gate. Every clone is the same gate.
#[derive(Clone, Default)]
pub struct ActivityGate {
    streams: Arc<Mutex<Streams>>,
    /// Background work waits this long after the last stream ends: a player that seeks or
    /// reconnects is back within it.
    cooldown: Duration,
}

impl ActivityGate {
    pub fn with_cooldown(cooldown: Duration) -> ActivityGate {
        ActivityGate {
            cooldown,
            ..ActivityGate::default()
        }
    }

    fn streams(&self) -> MutexGuard<'_, Streams> {
        self.streams.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn register(
        &self,
        over: Over,
        cloud: bool,
        file_key: impl Into<String>,
        label: impl Into<String>,
        device: Option<String>,
    ) -> PlaybackGuard {
        let mut streams = self.streams();
        streams.last_id += 1;
        let session = ActiveSession {
            session_id: streams.last_id,
            over,
            cloud,
            file_key: file_key.into(),
            label: label.into(),
            device,
            started_at: Instant::now(),
            play_pos_ms: None,
            play_byte_offset: None,
            media_bytes: Arc::default(),
            resting: false,
            stopped: false,
        };
        let guard = PlaybackGuard {
            gate: self.clone(),
            session_id: session.session_id,
            media_bytes: session.media_bytes.clone(),
        };
        streams.open.insert(session.session_id, session);
        guard
    }

    /// Stops the streams of films that were deleted.
    pub fn stop(&self, deleted: impl Fn(&ActiveSession) -> bool) {
        let mut stops = Vec::new();
        {
            let mut streams = self.streams();
            let streams = &mut *streams;
            for s in streams.open.values_mut().filter(|s| deleted(s)) {
                s.stopped = true;
                stops.extend(streams.stops.remove(&s.session_id));
            }
        }
        for stop in stops {
            stop();
        }
    }

    pub fn is_playing(&self) -> bool {
        self.streams().playing()
    }

    /// Whether background work should stand aside: something plays, or did until just now.
    pub fn should_yield_background(&self) -> bool {
        let streams = self.streams();
        let just_ended = |at: Instant| at.elapsed() < self.cooldown;
        streams.playing() || streams.quiet_since.is_some_and(just_ended)
    }

    /// `should_yield_background` for code that takes a closure.
    pub fn yield_check(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let gate = self.clone();
        move || gate.should_yield_background()
    }

    /// What is being watched, oldest first, one per device and film: a player may hold a few
    /// connections to the same one.
    pub fn active_sessions(&self) -> Vec<ActiveSession> {
        let mut out: Vec<ActiveSession> = Vec::new();
        for s in self.streams().open.values().filter(|s| !s.resting) {
            let same = |o: &ActiveSession| o.device == s.device && o.file_key == s.file_key;
            if !out.iter().any(same) {
                out.push(s.clone());
            }
        }
        out
    }

    /// Every stream open now, resting ones too, oldest first.
    pub fn all_sessions(&self) -> Vec<ActiveSession> {
        self.streams().open.values().cloned().collect()
    }
}

/// A registered stream; dropping it takes it off the list.
#[must_use = "the stream counts as playing only while the guard lives"]
pub struct PlaybackGuard {
    gate: ActivityGate,
    session_id: u64,
    /// The stream adds each packet's own bytes to this.
    pub media_bytes: Arc<AtomicU64>,
}

impl PlaybackGuard {
    /// A head start is ready and waits for its player, or the player has come.
    pub(crate) fn rest(&self, resting: bool) {
        let mut streams = self.gate.streams();
        if let Some(s) = streams.open.get_mut(&self.session_id) {
            let was = std::mem::replace(&mut s.resting, resting);
            if resting && !was {
                streams.one_stopped();
            }
        }
    }

    /// Has `stop` called once the film is deleted, at once if it was already.
    pub(crate) fn when_deleted(&self, stop: impl Fn() + Send + 'static) {
        let mut streams = self.gate.streams();
        if streams
            .open
            .get(&self.session_id)
            .is_some_and(|s| s.stopped)
        {
            drop(streams);
            stop();
        } else {
            streams.stops.insert(self.session_id, Box::new(stop));
        }
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Where the viewer is, in film time (ms) and in the file. `None` leaves that one as it was.
    pub fn update_position(&self, play_pos_ms: Option<i64>, play_byte_offset: Option<u64>) {
        if let Some(s) = self.gate.streams().open.get_mut(&self.session_id) {
            s.play_pos_ms = play_pos_ms.or(s.play_pos_ms);
            s.play_byte_offset = play_byte_offset.or(s.play_byte_offset);
        }
    }
}

impl Drop for PlaybackGuard {
    fn drop(&mut self) {
        let mut streams = self.gate.streams();
        streams.stops.remove(&self.session_id);
        let gone = streams.open.remove(&self.session_id);
        if gone.is_some_and(|s| !s.resting) {
            streams.one_stopped();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resting_head_starts_leave_other_viewers_active_and_keep_their_identity() {
        let gate = ActivityGate::default();
        let warm = gate.register(Over::Protocol, true, "film", "A", None);
        warm.update_position(Some(0), Some(1));
        let viewer = gate.register(Over::Protocol, true, "film", "A", None);
        viewer.update_position(Some(5000), Some(999));
        warm.rest(true);
        warm.rest(true);
        assert_eq!(gate.active_sessions()[0].session_id, viewer.session_id());
        assert!(gate.is_playing());
        drop(viewer);
        assert!(!gate.is_playing());
        assert_eq!(gate.all_sessions().len(), 1);
        warm.rest(false);
        warm.rest(false);
        assert_eq!(gate.active_sessions()[0].session_id, warm.session_id());
        warm.rest(true);
        drop(warm);
        assert!(!gate.is_playing());
        assert!(gate.all_sessions().is_empty());
    }

    #[test]
    fn the_cooldown_holds_background_work_back_a_little_longer() {
        let gate = ActivityGate::with_cooldown(Duration::from_millis(150));
        // Nothing ever played: no reason to wait.
        assert!(!gate.should_yield_background());
        let g = gate.register(Over::Protocol, false, "a.mkv", "a", None);
        let check = gate.yield_check();
        assert!(check());
        drop(g);
        assert!(!gate.is_playing());
        assert!(gate.should_yield_background(), "inside the cooldown");
        assert!(check());
        std::thread::sleep(Duration::from_millis(200));
        assert!(!gate.should_yield_background(), "after the cooldown");
        assert!(!check());
    }

    #[test]
    fn sessions_list_oldest_first_one_per_device_and_file() {
        let gate = ActivityGate::default();
        let tv = Some("tv-1".to_string());
        let phone = Some("phone-1".to_string());
        let a = gate.register(Over::Protocol, false, "f1", "Film One", tv.clone());
        std::thread::sleep(Duration::from_millis(2));
        // The same TV opens a second connection to the same film: listed once.
        let a2 = gate.register(Over::Protocol, false, "f1", "Film One", tv.clone());
        let b = gate.register(Over::Protocol, true, "f2", "Film Two", phone.clone());
        let c = gate.register(Over::Http, false, "f1", "Film One", phone.clone());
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
    fn a_partial_position_update_keeps_the_other_field() {
        let gate = ActivityGate::default();
        let phone = gate.register(Over::Protocol, true, "f1", "F", Some("phone".into()));
        phone.update_position(Some(60_000), Some(80_000_000));
        phone.update_position(Some(61_000), None);
        let s = &gate.all_sessions()[0];
        assert_eq!(
            (s.play_pos_ms, s.play_byte_offset),
            (Some(61_000), Some(80_000_000))
        );
    }

    #[test]
    fn a_panicking_stream_still_unregisters() {
        let gate = ActivityGate::default();
        let g2 = gate.clone();
        let res = std::thread::spawn(move || {
            let _guard = g2.register(Over::Protocol, true, "f1", "F", None);
            assert!(g2.is_playing());
            panic!("the connection thread died");
        })
        .join();
        assert!(res.is_err());
        assert!(!gate.is_playing());
        assert!(gate.active_sessions().is_empty());

        // Also when the panic happens while the session lock is poisoned by someone else.
        let keep = gate.register(Over::Protocol, false, "f2", "G", None);
        let g3 = gate.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = g3.streams();
            panic!("poison the lock");
        }));
        drop(keep);
        assert!(!gate.is_playing());
        let again = gate.register(Over::Http, false, "f3", "H", None);
        assert!(gate.is_playing());
        drop(again);
        assert!(!gate.is_playing());
    }
}
