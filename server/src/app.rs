//! What the `core://` server and the apps' API share: the library's catalog, watch progress,
//! who may come in, and the server's name.
//!
//! What the server saves is in `<state>/v2/`: the library's database (`library.db`), the scrub
//! strips (`thumbs/`) and the cloud cache (`cache/`, unless `MEDIA_CORE_CACHE_DIR` says
//! elsewhere). Older files beside that folder are read, never written.

use crate::doors::auth::Auth;
use crate::doors::pairing::Pairing;
use crate::library::folder::{signature, Catalog};
use crate::library::media_info::AspectPass;
use crate::library::profiles::{Profiles, DEFAULT_ID};
use crate::library::tmdb::Tmdb;
use crate::library::Library;
use crate::pictures::markers::{Markers, Pass};
use crate::pictures::worker::ScrubPictures;
use crate::playing::activity::ActivityGate;
use crate::records::events::Events;
use crate::saving::jobs::{Job, Jobs};
use crate::system::{Cpu, Updates};
use crate::torbox::TorBox;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use streaming::{Streamer, StreamerConfig};

/// How often a request may look for changes in the library (a handful of folder stats).
const LOOK_EVERY: Duration = Duration::from_secs(10);
/// How often the TorBox account is brought into the library database (as its listing is cached).
const TORBOX_SYNC_EVERY: Duration = Duration::from_secs(30);
const GIB: u64 = 1 << 30;

/// The cloud cache's settings: on unless `MEDIA_CORE_CACHE` is `0`, `false` or `off`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheSettings {
    pub enabled: bool,
    /// `MEDIA_CORE_CACHE_DIR`; default `<state>/v2/cache` (none without a state folder).
    pub dir: Option<PathBuf>,
    /// `MEDIA_CORE_CACHE_MAX_GB` (GiB), default 40.
    pub max_bytes: u64,
    /// `MEDIA_CORE_CACHE_MIN_FREE_GB` (GiB), default 20.
    pub min_free_bytes: u64,
}

impl Default for CacheSettings {
    fn default() -> CacheSettings {
        CacheSettings {
            enabled: true,
            dir: None,
            max_bytes: 40 * GIB,
            min_free_bytes: 20 * GIB,
        }
    }
}

impl CacheSettings {
    /// From the environment (`MEDIA_CORE_CACHE`, `_DIR`, `_MAX_GB`, `_MIN_FREE_GB`).
    pub fn from_env() -> CacheSettings {
        CacheSettings::from_lookup(|k| std::env::var(k).ok())
    }

    /// From any lookup of those names (tests pass their own).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> CacheSettings {
        let mut s = CacheSettings::default();
        if let Some(v) = get("MEDIA_CORE_CACHE") {
            let v = v.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "0" | "false" | "off" | "no") {
                s.enabled = false;
            }
        }
        if let Some(d) = get("MEDIA_CORE_CACHE_DIR").filter(|d| !d.trim().is_empty()) {
            s.dir = Some(PathBuf::from(d.trim()));
        }
        let gib = |k: &str| {
            get(k)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|g| g.is_finite() && *g >= 0.0)
                .map(|g| (g * GIB as f64) as u64)
        };
        if let Some(b) = gib("MEDIA_CORE_CACHE_MAX_GB") {
            s.max_bytes = b;
        }
        if let Some(b) = gib("MEDIA_CORE_CACHE_MIN_FREE_GB") {
            s.min_free_bytes = b;
        }
        s
    }

    /// Where films from TorBox are kept: nowhere when off, or without a folder for it.
    pub fn streamer(&self, state: Option<&Path>) -> Option<Streamer> {
        if !self.enabled {
            return None;
        }
        let dir = self
            .dir
            .as_ref()
            .map(|d| d.join("media-core-v2"))
            .or_else(|| state.map(|s| s.join("v2").join("cache")))?;
        Some(Streamer::new(StreamerConfig {
            max_bytes: self.max_bytes,
            min_free_bytes: self.min_free_bytes,
            ..StreamerConfig::new(dir)
        }))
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
    /// The library database, brought up to date after every scan.
    library: Arc<Library>,
    events: Arc<Events>,
    markers: Arc<Markers>,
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
        *self.catalog.write().unwrap_or_else(|p| p.into_inner()) = fresh.clone();
        sync_local(&self.library, &fresh, &self.events, &self.markers);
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

/// Brings the library folder's catalog into the library database.
fn sync_local(library: &Library, catalog: &Catalog, events: &Events, markers: &Markers) {
    match library.sync_local_catalog(catalog) {
        Ok(report) => wake_for_new_files(markers, &report),
        Err(e) => {
            events.add(
                "library",
                format!("Couldn't update the library database: {e}"),
            );
        }
    }
}

/// The same worker prepares thumbnails, aspect ratios and episode markers.
/// Wake only after import commits. Repeated catalog reads must not keep it busy.
fn wake_for_new_files(markers: &Markers, report: &crate::library::SyncReport) {
    if report.files_created > 0 {
        markers.nudge();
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
    /// The films being saved into the library.
    pub jobs: Jobs,
    pub profiles: Profiles,
    /// Intros and credits found by listening.
    pub markers: Arc<Markers>,
    pub scrub: ScrubPictures,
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
    /// The library database (`<state>/v2/library.db`): every title, file and storage location,
    /// and every profile's watch progress.
    pub library: Arc<Library>,
    /// Every stream (local and cloud `core://`, HTTP) registers here; background work
    /// stands aside while anything plays.
    pub activity: ActivityGate,
    /// Live and recent playback diagnostics (`/api/v2/diag`).
    pub diag: Arc<crate::records::diag::Diag>,
    /// Playback health and opt-in viewing history, in `<state>/v2/telemetry.db`.
    pub telemetry: Arc<crate::records::telemetry::Telemetry>,
    /// The disk cache cloud files are read through; `None` with `MEDIA_CORE_CACHE=0`.
    pub cache: Option<Streamer>,
    /// Release defaults and per-title overrides (`<state>/v2/release-prefs.json`).
    pub release_prefs: crate::torbox::releases::Store,
    /// Releases already read for the release finder, by info-hash.
    pub probes: crate::torbox::releases::Probes,
    cat: Arc<CatalogState>,
    aspect_lock: Mutex<()>,
    torbox_synced: Mutex<Option<Instant>>,
}

impl App {
    /// Reads the library and the state folder.
    pub fn new(
        root: &Path,
        state: Option<PathBuf>,
        auth: Auth,
        name: String,
        tmdb: Option<Arc<Tmdb>>,
        torbox: Option<Arc<TorBox>>,
    ) -> App {
        if let Some(st) = &state {
            for name in ["markers.json", "mediainfo.json"] {
                let target = st.join("v2").join(name);
                if !target.exists() {
                    if let Ok(data) = std::fs::read(st.join(name)) {
                        let _ = crate::disk::save_whole(&target, &data);
                    }
                }
            }
        }
        let sig = signature(root, state.as_deref());
        let catalog = Catalog::scan(root, state.as_deref());
        let markers = Arc::new(Markers::new(
            state.as_ref().map(|s| s.join("v2")).as_deref(),
        ));
        let setup_path = state.as_ref().map(|s| s.join("setup.code"));
        let events = Arc::new(Events::load(state.as_deref()));
        let library = Arc::new(open_library(state.as_deref(), &events));
        // Beside the library (whose opening made the folder); off without a state folder.
        let telemetry = Arc::new(
            state
                .as_deref()
                .map(|s| crate::records::telemetry::Telemetry::open(&s.join("v2")))
                .unwrap_or_default(),
        );
        sync_local(&library, &catalog, &events, &markers);
        let profiles = Profiles::load(state.as_deref(), library.clone());
        for (dir, profile) in state
            .iter()
            .flat_map(|s| profiles.list().into_iter().map(move |p| (s, p)))
        {
            let file = match profile.id.as_str() {
                DEFAULT_ID => "watch.json".to_string(),
                id => format!("watch-{id}.json"),
            };
            let file = dir.join(file);
            if let Err(e) = library.bring_in_old_progress(&profile.id, &file) {
                let who = &profile.name;
                events.add(
                    "library",
                    format!("Couldn't bring in {who}'s old progress: {e}"),
                );
            }
        }
        let jobs = Jobs::new(root.to_path_buf(), state.as_deref(), events.clone());
        App {
            root: root.to_path_buf(),
            state: state.clone(),
            name,
            auth,
            pairing: Pairing::new(setup_path),
            tmdb,
            torbox,
            jobs,
            profiles,
            markers: markers.clone(),
            scrub: ScrubPictures::new(state.as_ref().map(|s| s.join("v2")), &library),
            events: events.clone(),
            cpu: Cpu::default(),
            updates: Arc::new(Updates::new("")),
            started: Instant::now(),
            tailnet_admin: false,
            library: library.clone(),
            activity: ActivityGate::new(),
            diag: Arc::new(crate::records::diag::Diag::with_history(telemetry.clone())),
            telemetry,
            cache: None,
            release_prefs: crate::torbox::releases::Store::open(
                state
                    .as_ref()
                    .map(|s| s.join("v2").join("release-prefs.json")),
            ),
            probes: Default::default(),
            cat: Arc::new(CatalogState {
                root: root.to_path_buf(),
                state,
                catalog: RwLock::new(Arc::new(catalog)),
                looked: Mutex::new((sig, Instant::now())),
                scan_mu: Mutex::new(()),
                refreshing: AtomicBool::new(false),
                library,
                markers,
                events: events.clone(),
            }),
            aspect_lock: Mutex::new(()),
            torbox_synced: Mutex::new(None),
        }
    }

    /// Background work keeps waiting `cooldown` after the last stream ends (2 s in
    /// production; none by default, for tests).
    pub fn with_activity_cooldown(mut self, cooldown: Duration) -> App {
        self.activity = ActivityGate::with_cooldown(cooldown);
        self
    }

    /// Reads cloud files through `cache` (`None`: straight from TorBox).
    pub fn with_cache(mut self, cache: Option<Streamer>) -> App {
        self.cache = cache;
        self
    }

    /// Inspect cache maps outside the library lock. A stream's close-time
    /// snapshot can predate both the last writes and subsequent eviction.
    pub(crate) fn title_for_manager(
        &self,
        id: &str,
        profile: Option<&str>,
    ) -> crate::library::Result<crate::json::Value> {
        let mut coverage = HashMap::new();
        for edition in self.library.editions(id)? {
            for file in self.library.files(&edition.id)? {
                let Some(key) = crate::torbox::cache_key(&file.identity_key) else {
                    continue;
                };
                let bytes = self
                    .cache
                    .as_ref()
                    .map_or(0, |cache| cache.cached_bytes(&key));
                coverage.insert(file.id, bytes as i64);
            }
        }
        self.library.title_for_manager(id, profile, &coverage)
    }

    /// `<state>/v2`, where all state lives now.
    pub fn v2_dir(&self) -> Option<PathBuf> {
        self.state.as_ref().map(|s| s.join("v2"))
    }

    /// Brings the library folder's current catalog into the library database now.
    pub fn sync_library(&self) {
        let cat = self
            .cat
            .catalog
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        sync_local(&self.library, &cat, &self.events, &self.markers);
    }

    /// Brings the TorBox account's videos into the library database, as
    /// `torbox:<infohash>:<file id>:<size>` files with TMDB's match where it is known.
    pub fn sync_torbox_library(&self) -> Option<crate::library::SyncReport> {
        let tb = self.torbox.as_ref()?;
        let torrents: Vec<_> = tb
            .try_list_cached()
            .ok()?
            .into_iter()
            .filter(|t| !tb.is_probing(&t.hash))
            .collect();
        let hints = tb.title_hints();
        match self.library.sync_torbox_torrents(&torrents, &hints) {
            Ok(r) => {
                wake_for_new_files(&self.markers, &r);
                *self.torbox_synced.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(Instant::now());
                Some(r)
            }
            Err(e) => {
                self.events.add(
                    "torbox",
                    format!("Couldn't bring TorBox files into the library: {e}"),
                );
                None
            }
        }
    }

    /// `sync_torbox_library` unless it ran in the last half minute.
    pub fn sync_torbox_if_due(&self) {
        if self.torbox.is_none() {
            return;
        }
        let due = self
            .torbox_synced
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none_or(|t| t.elapsed() >= TORBOX_SYNC_EVERY);
        if due {
            self.sync_torbox_library();
        }
    }

    /// Hands attempts that went quiet without a final report to the records; true if any.
    pub fn record_unfinished(&self) -> bool {
        let rows = self.diag.sweep_unfinished();
        let any = !rows.is_empty();
        rows.into_iter().for_each(|row| self.telemetry.attempt(row));
        any
    }

    pub fn storage_failed(&self) -> bool {
        self.state.is_some() && self.library.path().is_none()
    }

    /// The profile a request names (none: the default), if it still exists.
    pub fn profile_id(&self, asked: Option<&str>) -> Option<String> {
        self.profiles.resolve_id(asked)
    }

    /// A film from TorBox that now is a file in the library stays the same film: where people
    /// are in it and its scrub pictures carry over.
    fn same_film(&self, job: &Job) {
        let cloud = |(torrent, file)| self.library.cloud_file(torrent, file).ok().flatten();
        let known = job.film.and_then(cloud);
        let file = known.and_then(|c| self.library.get_file(&c.file_id).ok().flatten());
        if let Some(f) = file.filter(|f| f.size_bytes == job.total as i64) {
            let path = self.root.join(&job.placed);
            let path = path.to_string_lossy();
            let _ = self
                .library
                .promote_file_to_local_permanent(&f.id, &path, &job.placed);
        }
    }
}

impl App {
    /// Carries on what is being saved. A film that got into the library shows there at once,
    /// and TMDB is asked about it. True when there was one.
    pub fn carry_on_saving(&self) -> bool {
        let placed = |job: &Job| {
            self.same_film(job);
            self.refresh(true);
        };
        if self.jobs.carry_on(placed) {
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
        let n = tmdb.sync_catalog_unless(&cat, &self.activity.yield_check());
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

    /// Upgrades legacy mediainfo entries and computes active aspect ratios for movies
    /// (never TV episodes), yielding immediately whenever `busy()` reports active playback.
    pub fn detect_aspects(&self, busy: &dyn Fn() -> bool) -> AspectPass {
        let Some(state) = self.v2_dir() else {
            return AspectPass::default();
        };
        let _g = self.aspect_lock.lock().unwrap_or_else(|p| p.into_inner());
        crate::library::media_info::fill_missing(&state, &self.catalog(), busy, &|| {
            self.refresh(true)
        })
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

/// `<state>/v2/library.db`, or one in memory without a state folder (or when the file can't
/// be opened: the server still runs, and says so).
fn open_library(state: Option<&Path>, events: &Events) -> Library {
    if let Some(s) = state {
        match Library::open(&s.join("v2")) {
            Ok(l) => return l,
            Err(e) => {
                eprintln!("core-engine: library database: {e}; keeping it in memory");
                events.add(
                    "library",
                    format!("The library database could not be opened ({e}). Progress saves are disabled until storage recovers and the server restarts."),
                );
            }
        }
    }
    Library::open_in_memory().expect("an in-memory database")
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
    fn new_files_wake_preparation_once_even_if_the_library_is_read_again() {
        let dir = std::env::temp_dir().join(format!("app-prep-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = App::new(
            &dir,
            None,
            Auth::new(None, None, true),
            "Test".into(),
            None,
            None,
        );
        assert!(!app.markers.wait(Duration::ZERO));
        let movie = dir.join("Movies/First Film (2024)/First Film (2024).mkv");
        std::fs::create_dir_all(movie.parent().unwrap()).unwrap();
        std::fs::write(&movie, [0u8; 64]).unwrap();
        app.refresh(true);
        assert!(app.markers.wait(Duration::ZERO));
        app.refresh(true);
        assert!(!app.markers.wait(Duration::ZERO));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_settings_from_the_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let d = CacheSettings::from_lookup(env(&[]));
        assert_eq!(d, CacheSettings::default());
        assert!(d.enabled);
        assert_eq!((d.max_bytes, d.min_free_bytes), (40 * GIB, 20 * GIB));
        for off in ["0", "false", "OFF", " off "] {
            let s = CacheSettings::from_lookup(move |k: &str| {
                (k == "MEDIA_CORE_CACHE").then(|| off.to_string())
            });
            assert!(!s.enabled, "{off}");
            assert!(s.streamer(Some(Path::new("/srv/state"))).is_none());
        }
        let s = CacheSettings::from_lookup(env(&[
            ("MEDIA_CORE_CACHE", "1"),
            ("MEDIA_CORE_CACHE_DIR", "/srv/cache"),
            ("MEDIA_CORE_CACHE_MAX_GB", "1.5"),
            ("MEDIA_CORE_CACHE_MIN_FREE_GB", "nope"),
        ]));
        assert!(s.enabled);
        assert_eq!(s.dir, Some(PathBuf::from("/srv/cache")));
        assert_eq!(s.max_bytes, GIB + GIB / 2);
        assert_eq!(s.min_free_bytes, 20 * GIB);
        // No state folder and no folder named: nowhere to cache.
        assert!(CacheSettings::default().streamer(None).is_none());
    }
}
