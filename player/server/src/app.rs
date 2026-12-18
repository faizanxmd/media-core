//! What the `core://` server and the apps' API share: the library's catalog, watch progress,
//! who may come in, and the server's name.

use crate::aria2::Aria2;
use crate::auth::Auth;
use crate::catalog::{signature, Catalog};
use crate::events::Events;
use crate::ingest::Ingest;
use crate::markers::{Markers, Pass};
use crate::mediainfo::AspectPass;
use crate::pair::Pairing;
use crate::profiles::Profiles;
use crate::system::{Cpu, Updates};
use crate::thumbs::Thumbs;
use crate::tmdb::Tmdb;
use crate::torbox::TorBox;
use crate::watch::Watch;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// How often a request may look for changes in the library (a handful of folder stats).
const LOOK_EVERY: Duration = Duration::from_secs(10);

/// RAII guard for an active HTTP `/api/v1/stream` video response so background workers
/// (aspect detection, scrub thumbs, intro/credits markers) yield while video is streaming
/// over HTTP as well as `core://`.
pub struct StreamGuard(Arc<AtomicUsize>);

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CatalogState {
    root: PathBuf,
    state: Option<PathBuf>,
    catalog: RwLock<Arc<Catalog>>,
    /// The library's signature at the last scan, and when it was last looked at.
    looked: Mutex<(u64, Instant)>,
    /// Serialises library rescans so concurrent refreshes never race on `mediainfo.json`
    /// or overwrite a newer catalog with an older scan.
    scan_mu: Mutex<()>,
    /// Prevents spawning duplicate background refresh threads when `catalog()` sees a stale stamp.
    refreshing: AtomicBool,
}

impl CatalogState {
    fn refresh_with_guard(&self, always: bool) {
        let sig = signature(&self.root, self.state.as_deref());
        {
            let mut l = self.looked.lock().unwrap_or_else(|p| p.into_inner());
            l.1 = Instant::now();
            if !always && sig == l.0 {
                return;
            }
            l.0 = sig;
        }
        let fresh = Arc::new(Catalog::scan(&self.root, self.state.as_deref()));
        *self.catalog.write().unwrap_or_else(|p| p.into_inner()) = fresh;
    }

    fn refresh_sync(&self, always: bool) {
        let _scan = self.scan_mu.lock().unwrap_or_else(|p| p.into_inner());
        self.refresh_with_guard(always);
    }

    fn try_refresh(&self, always: bool) -> bool {
        let Ok(_scan) = self.scan_mu.try_lock() else {
            return false;
        };
        self.refresh_with_guard(always);
        true
    }

    fn kick_background_refresh(self: &Arc<Self>) {
        if self
            .refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let cat = self.clone();
        let spawned = std::thread::Builder::new()
            .name("core-engine-scan".into())
            .spawn(move || {
                struct Reset(Arc<CatalogState>);
                impl Drop for Reset {
                    fn drop(&mut self) {
                        self.0.refreshing.store(false, Ordering::Release);
                    }
                }
                let _reset = Reset(cat.clone());
                let _ = cat.try_refresh(false);
            });
        if spawned.is_err() {
            self.refreshing.store(false, Ordering::Release);
        }
    }
}

pub struct App {
    /// The library, as given (state files name paths under it this way).
    pub root: PathBuf,
    pub state: Option<PathBuf>,
    pub name: String,
    pub auth: Auth,
    pub pairing: Pairing,
    pub tmdb: Option<Arc<Tmdb>>,
    pub torbox: Option<Arc<TorBox>>,
    pub ingest: Ingest,
    pub watch: Arc<Watch>,
    pub profiles: Profiles,
    pub thumbs: Thumbs,
    /// Intros and credits found by listening.
    pub markers: Markers,
    /// Recent problems, for the admin page.
    pub events: Arc<Events>,
    /// How busy the processors are (`/api/system`).
    pub cpu: Cpu,
    /// The newest release, looked up now and then (no URL: never).
    pub updates: Arc<Updates>,
    /// When the server started.
    pub started: Instant,
    /// Tailscale devices may use the management site and API (never the video).
    pub tailnet_admin: bool,
    cat: Arc<CatalogState>,
    http_streams: Arc<AtomicUsize>,
    aspect_lock: Mutex<()>,
}

impl App {
    /// Reads the library and the state folder.
    pub fn new(
        root: &Path,
        state: Option<PathBuf>,
        auth: Auth,
        name: String,
        tmdb: Option<Arc<Tmdb>>,
        aria: Option<Aria2>,
        torbox: Option<Arc<TorBox>>,
    ) -> App {
        let sig = signature(root, state.as_deref());
        let catalog = Catalog::scan(root, state.as_deref());
        let watch = Arc::new(match &state {
            Some(s) => Watch::load(&s.join("watch.json")),
            None => Watch::memory(),
        });
        let profiles = Profiles::load(state.as_deref(), watch.clone());
        let thumbs = Thumbs::new(state.as_deref());
        let markers = Markers::new(state.as_deref());
        let setup_path = state.as_ref().map(|s| s.join("setup.code"));
        let events = Arc::new(Events::load(state.as_deref()));
        let ingest = Ingest::new(root.to_path_buf(), state.as_deref(), aria, events.clone());
        App {
            root: root.to_path_buf(),
            state: state.clone(),
            name,
            auth,
            pairing: Pairing::new(setup_path),
            tmdb,
            torbox,
            ingest,
            watch,
            profiles,
            thumbs,
            markers,
            events,
            cpu: Cpu::default(),
            updates: Arc::new(Updates::new("")),
            started: Instant::now(),
            tailnet_admin: false,
            cat: Arc::new(CatalogState {
                root: root.to_path_buf(),
                state,
                catalog: RwLock::new(Arc::new(catalog)),
                looked: Mutex::new((sig, Instant::now())),
                scan_mu: Mutex::new(()),
                refreshing: AtomicBool::new(false),
            }),
            http_streams: Arc::new(AtomicUsize::new(0)),
            aspect_lock: Mutex::new(()),
        }
    }

    /// Polls `aria2` once; if any download finished placing into the library, refreshes
    /// the catalog and triggers TMDB sync immediately.
    pub fn poll_ingest(&self) -> bool {
        if self.ingest.poll_with_refresh(|| self.refresh(true)) {
            self.markers.nudge();
            self.sync_tmdb();
            return true;
        }
        false
    }

    /// Fetches missing TMDB metadata for the current catalog and refreshes it when updated.
    pub fn sync_tmdb(&self) -> usize {
        let Some(tmdb) = &self.tmdb else {
            return 0;
        };
        let cat = self.catalog();
        let n = tmdb.sync_catalog(&cat);
        if n > 0 {
            self.refresh(true);
        }
        let failed = tmdb.take_failures();
        if failed > 0 {
            self.events.add(
                "tmdb",
                format!(
                    "TMDB didn't answer {failed} lookups; some titles may lack posters and details"
                ),
            );
        }
        n
    }

    /// The current cached catalog. Never blocks incoming HTTP or `core://` playback requests
    /// on a library scan: when the last check is stale (`LOOK_EVERY`), kicks a background
    /// refresh if none is running and returns the cached snapshot immediately.
    pub fn catalog(&self) -> Arc<Catalog> {
        let due = {
            let mut l = self.cat.looked.lock().unwrap_or_else(|p| p.into_inner());
            let due = l.1.elapsed() >= LOOK_EVERY;
            if due {
                l.1 = Instant::now();
            }
            due
        };
        if due {
            self.cat.kick_background_refresh();
        }
        self.cat
            .catalog
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Scans the library again if anything changed (or `always`).
    pub fn refresh(&self, always: bool) {
        self.cat.refresh_sync(always);
    }

    /// Marks an active HTTP `/api/v1/stream` video response until the returned guard drops.
    pub fn track_http_stream(&self) -> StreamGuard {
        self.http_streams.fetch_add(1, Ordering::AcqRel);
        StreamGuard(self.http_streams.clone())
    }

    /// Active HTTP video stream responses right now.
    pub fn http_streams(&self) -> usize {
        self.http_streams.load(Ordering::Acquire)
    }

    /// Upgrades legacy mediainfo entries and computes active aspect ratios for movies
    /// (never TV episodes), yielding immediately whenever `busy()` reports active playback.
    pub fn detect_aspects(&self, busy: &dyn Fn() -> bool) -> AspectPass {
        let Some(state) = self.state.as_deref() else {
            return AspectPass::default();
        };
        let _g = self.aspect_lock.lock().unwrap_or_else(|p| p.into_inner());
        crate::mediainfo::fill_missing(state, &self.catalog(), busy, &|| self.refresh(true))
    }

    /// Watch progress store for the requested profile id (defaulting to the primary profile).
    pub fn watch_for(&self, profile: Option<&str>) -> Arc<Watch> {
        self.profiles.watch_for(profile)
    }

    /// Generates missing scrub thumbnail strips for the current catalog.
    pub fn generate_thumbs(&self) -> usize {
        self.generate_thumbs_unless(&|| false)
    }

    /// Generates missing scrub thumbnail strips for the current catalog, yielding
    /// immediately whenever `busy()` reports active playback.
    pub fn generate_thumbs_unless(&self, busy: &dyn Fn() -> bool) -> usize {
        self.thumbs.generate_missing(&self.catalog(), busy)
    }

    /// Looks for intros and credits in files not looked at yet (for up to `budget`, never
    /// while `busy()`), and shows what it found in the catalog.
    pub fn detect_markers(&self, busy: &dyn Fn() -> bool, budget: Duration) -> Pass {
        let pass = self.markers.detect_missing(&self.catalog(), busy, budget);
        if pass.done > 0 {
            self.refresh(true);
        }
        pass
    }

    /// The video an item id names (films and episodes).
    pub fn file_of(&self, id: &str) -> Option<PathBuf> {
        let lookup = |c: &Catalog| c.get(id).and_then(|it| it.file.clone());
        lookup(&self.catalog()).or_else(|| {
            // Perhaps it was only just added: look once more without blocking behind an active scan.
            if !is_item_id(id) {
                return None;
            }
            if self.cat.try_refresh(false) {
                lookup(&self.cat.catalog.read().unwrap_or_else(|p| p.into_inner()))
            } else {
                None
            }
        })
    }
}

/// An item id: 12 lower-case hex digits.
pub fn is_item_id(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_never_blocks_on_scan_mu_and_refreshes_in_background() {
        let dir = std::env::temp_dir().join(format!("app-catalog-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib");
        let movie1 = root.join("Movies/First Film (2024)/First Film (2024).mkv");
        std::fs::create_dir_all(movie1.parent().unwrap()).unwrap();
        std::fs::write(&movie1, [0u8; 64]).unwrap();

        let app = App::new(
            &root,
            None,
            Auth::new(None, None, true),
            "Test".into(),
            None,
            None,
            None,
        );
        assert_eq!(app.catalog().movies.len(), 1);

        // Hold scan_mu and age `looked` past LOOK_EVERY: catalog() must return immediately!
        let guard = app.cat.scan_mu.lock().unwrap();
        app.cat.looked.lock().unwrap().1 = Instant::now() - LOOK_EVERY - Duration::from_secs(1);
        let t0 = Instant::now();
        let snap = app.catalog();
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "catalog() blocked!"
        );
        assert_eq!(snap.movies.len(), 1);
        drop(guard);

        // Wait for any background thread launched while locked to finish.
        let wait = Instant::now();
        while app.cat.refreshing.load(Ordering::Acquire) && wait.elapsed() < Duration::from_secs(2)
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Add a second film, age `looked`, and ensure catalog() returns cached immediately
        // while kicking a background refresh that picks up the new film.
        let movie2 = root.join("Movies/Second Film (2025)/Second Film (2025).mkv");
        std::fs::create_dir_all(movie2.parent().unwrap()).unwrap();
        std::fs::write(&movie2, [0u8; 64]).unwrap();
        app.cat.looked.lock().unwrap().1 = Instant::now() - LOOK_EVERY - Duration::from_secs(1);
        let _ = app.catalog();
        let deadline = Instant::now() + Duration::from_secs(3);
        while app.catalog().movies.len() < 2 {
            assert!(
                Instant::now() < deadline,
                "background refresh never picked up movie2"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_stream_guard_tracks_active_streams() {
        let dir = std::env::temp_dir().join(format!("app-stream-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = App::new(
            &dir,
            None,
            Auth::new(None, None, true),
            "Test".into(),
            None,
            None,
            None,
        );
        assert_eq!(app.http_streams(), 0);
        {
            let _g1 = app.track_http_stream();
            assert_eq!(app.http_streams(), 1);
            {
                let _g2 = app.track_http_stream();
                assert_eq!(app.http_streams(), 2);
            }
            assert_eq!(app.http_streams(), 1);
        }
        assert_eq!(app.http_streams(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
