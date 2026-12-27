//! What the `core://` server and the apps' API share: the library, watch progress,
//! who may come in, and the server's name.
//!
//! What the server saves is in `<state>/v2/`: the library's database (`library.db`), the scrub
//! strips (`thumbs/`) and the cloud cache (`cache/`, unless `MEDIA_CORE_CACHE_DIR` says
//! elsewhere). Older files beside that folder are read, never written.

use crate::ai::Ai;
use crate::choosing::index::Index;
use crate::choosing::preferences::Store;
use crate::choosing::Choosing;
use crate::doors::auth::Auth;
use crate::doors::packing::Kept;
use crate::doors::pairing::Pairing;
use crate::journal::{problems::Problems, Journal};
use crate::library::folder::{signature, Folder};
use crate::library::markers::{Markers, Pass};
use crate::library::media_info::AspectPass;
use crate::library::profiles::{Profiles, DEFAULT_ID};
use crate::library::tmdb::Tmdb;
use crate::library::{Library, LocalTitle, OldFiles};
use crate::pictures::worker::ScrubPictures;
use crate::playing::activity::ActivityGate;
use crate::saving::jobs::{Job, Jobs};
use crate::system::{Cpu, Updates};
use crate::torbox::{TorBox, Torrent};
use crate::wake::Wake;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use streaming::{Streamer, StreamerConfig};

/// How often a request may look for changes in the library (a handful of folder stats).
const LOOK_EVERY: Duration = Duration::from_secs(10);
/// How often the TorBox account is brought into the library database (as its listing is cached).
const TORBOX_SYNC_EVERY: Duration = Duration::from_secs(30);
/// What is stored of a film that TorBox no longer lists goes after this long: a listing may be
/// wrong for a moment, and a film just added isn't in the library yet.
const GONE_FOR: Duration = Duration::from_secs(600);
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

/// Keeps the library database up to date with the library folder.
struct FolderWatch {
    root: PathBuf,
    /// The folder's signature when it was last read, and when it was last looked at.
    looked: Mutex<(u64, Instant)>,
    /// One reading at a time, so an older one never overwrites a newer.
    reading: Mutex<()>,
    /// A look in the background is under way.
    refreshing: AtomicBool,
    library: Arc<Library>,
    problems: Arc<Problems>,
    markers: Arc<Markers>,
}

impl FolderWatch {
    fn refresh_now(&self, always: bool) {
        let sig = signature(&self.root);
        {
            let mut l = self.looked.lock().unwrap_or_else(|p| p.into_inner());
            l.1 = Instant::now();
            if !always && sig == l.0 {
                return;
            }
            l.0 = sig;
        }
        self.read(&OldFiles::default());
    }

    /// Brings what is in the folder now into the database.
    fn read(&self, old: &OldFiles) {
        match self.library.sync_folder(&Folder::read(&self.root), old) {
            Ok(report) => wake_for_new_files(&self.markers, &report),
            Err(e) => self.problems.add(
                "library",
                format!("Couldn't update the library database: {e}"),
            ),
        }
    }

    fn refresh(&self, always: bool) {
        let _one_at_a_time = self.reading.lock().unwrap_or_else(|p| p.into_inner());
        self.refresh_now(always);
    }

    /// Looks for changes, unless the folder is being read right now.
    fn try_refresh(&self) -> bool {
        let Ok(_one_at_a_time) = self.reading.try_lock() else {
            return false;
        };
        self.refresh_now(false);
        true
    }

    fn refresh_in_background(self: &Arc<Self>) {
        if self
            .refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let watch = self.clone();
        let spawned = std::thread::Builder::new()
            .name("core-engine-scan".into())
            .spawn(move || {
                struct Reset(Arc<FolderWatch>);
                impl Drop for Reset {
                    fn drop(&mut self) {
                        self.0.refreshing.store(false, Ordering::Release);
                    }
                }
                let _reset = Reset(watch.clone());
                watch.try_refresh();
            });
        if spawned.is_err() {
            self.refreshing.store(false, Ordering::Release);
        }
    }
}

/// The same worker prepares thumbnails, aspect ratios and episode markers.
/// Wake only after import commits. Reading the folder again must not keep it busy.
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
    pub ai: Option<Arc<Ai>>,
    /// The films being saved into the library.
    pub jobs: Jobs,
    pub profiles: Profiles,
    /// Intros and credits found by listening.
    pub markers: Arc<Markers>,
    pub scrub: ScrubPictures,
    /// Recent problems, for the admin page.
    pub journal: Journal,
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
    /// The disk cache cloud files are read through; `None` with `MEDIA_CORE_CACHE=0`.
    pub cache: Option<Streamer>,
    /// Which releases there are, which the owner likes, and what is in them.
    pub choosing: Choosing,
    /// Answers for the apps, as long as nothing in the library changes.
    pub kept: Kept,
    folder: Arc<FolderWatch>,
    aspect_lock: Mutex<()>,
    torbox_synced: Mutex<Option<Instant>>,
    /// Wakes whoever looks titles up at TMDB.
    pub titles_wanted: Wake,
    /// The seasons they were last woken for.
    seasons_wanted: Mutex<HashSet<String>>,
}

impl App {
    /// Reads the library and the state folder.
    pub fn new(root: &Path, state: Option<PathBuf>, auth: Auth, name: String) -> App {
        let markers = Arc::new(Markers::new(
            state.as_ref().map(|s| s.join("v2")).as_deref(),
        ));
        let setup_path = state.as_ref().map(|s| s.join("setup.code"));
        let journal = Journal::open(state.as_deref());
        let problems = journal.problems.clone();
        let library = Arc::new(open_library(state.as_deref(), &problems));
        if let Some(Err(e)) = state.as_ref().map(|s| library.bring_in_old_tmdb(s)) {
            problems.add(
                "library",
                format!("Couldn't bring in TMDB's old answers: {e}"),
            );
        }
        let folder = FolderWatch {
            root: root.to_path_buf(),
            looked: Mutex::new((signature(root), Instant::now())),
            reading: Mutex::default(),
            refreshing: AtomicBool::new(false),
            library: library.clone(),
            problems: problems.clone(),
            markers: markers.clone(),
        };
        folder.read(&state.as_deref().map(OldFiles::read).unwrap_or_default());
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
                problems.add(
                    "library",
                    format!("Couldn't bring in {who}'s old progress: {e}"),
                );
            }
        }
        let jobs = Jobs::new(root.to_path_buf(), state.as_deref(), problems.clone());
        App {
            root: root.to_path_buf(),
            state: state.clone(),
            name,
            auth,
            pairing: Pairing::new(setup_path),
            tmdb: None,
            torbox: None,
            ai: None,
            jobs,
            profiles,
            markers: markers.clone(),
            scrub: ScrubPictures::new(state.as_ref().map(|s| s.join("v2")), &library),
            journal,
            cpu: Cpu::default(),
            kept: Kept::default(),
            updates: Arc::new(Updates::new("")),
            started: Instant::now(),
            tailnet_admin: false,
            library: library.clone(),
            activity: ActivityGate::default(),
            cache: None,
            choosing: Choosing {
                index: Index::new(None),
                preferences: Arc::new(Store::open(
                    state.as_ref().map(|s| s.join("v2/release-prefs.json")),
                )),
                looks: Arc::new(crate::choosing::looking::Looks::open(
                    state
                        .as_ref()
                        .map(|s| s.join("v2/release-measurements.json")),
                )),
                readings: Default::default(),
            },
            folder: Arc::new(folder),
            aspect_lock: Mutex::new(()),
            torbox_synced: Mutex::new(None),
            titles_wanted: Wake::default(),
            seasons_wanted: Mutex::default(),
        }
    }

    /// The AI, as long as the owner lets it read what people write.
    pub fn ai_that_may_read(&self) -> Option<&Ai> {
        let allowed = self.choosing.preferences.ai_allowed();
        self.ai.as_deref().filter(|_| allowed)
    }

    /// Inspect cache maps outside the library lock. A stream's close-time
    /// snapshot can predate both the last writes and subsequent eviction.
    pub(crate) fn title_for_manager(
        &self,
        id: &str,
        profile: Option<&str>,
    ) -> crate::library::Result<shared::json::Value> {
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

    /// Brings the TorBox account's videos into the library database, as
    /// `torbox:<infohash>:<file id>:<size>` files with TMDB's match where it is known.
    pub fn sync_torbox_library(&self) -> Option<crate::library::SyncReport> {
        let tb = self.torbox.as_ref()?;
        let mut torrents = self.torbox_torrents()?;
        let hints = tb.title_hints();
        // Held until they are in, so that none of these is deleted meanwhile.
        let leaving = tb.leaving.now();
        torrents.retain(|t| !leaving.contains(&t.hash.to_ascii_lowercase()));
        match self.library.sync_torbox_torrents(&torrents, &hints) {
            Ok(r) => {
                wake_for_new_files(&self.markers, &r);
                self.want_new_seasons();
                *self.torbox_synced.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(Instant::now());
                Some(r)
            }
            Err(e) => {
                self.journal.problems.add(
                    "torbox",
                    format!("Couldn't bring TorBox files into the library: {e}"),
                );
                None
            }
        }
    }

    /// What is in the TorBox account to stay.
    fn torbox_torrents(&self) -> Option<Vec<Torrent>> {
        let mut torrents = self.torbox.as_ref()?.account.torrents().ok()?;
        torrents.retain(|t| !self.choosing.looks.borrows(&t.hash));
        Some(torrents)
    }

    /// Has new seasons looked up at once. One TMDB didn't answer about wakes nobody again.
    fn want_new_seasons(&self) {
        if self.tmdb.is_none() {
            return;
        }
        let now = self.library.seasons_to_look_up().unwrap_or_default();
        let mut before = self
            .seasons_wanted
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if now.difference(&before).next().is_some() {
            self.titles_wanted.nudge();
        }
        *before = now;
    }

    /// Whether TMDB still has to tell about a season.
    pub fn seasons_unknown(&self) -> bool {
        let unknown = self.library.seasons_to_look_up().unwrap_or_default();
        self.tmdb.is_some() && !unknown.is_empty()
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
        if due && self.sync_torbox_library().is_some() {
            self.clear_deleted_films();
            self.clear_torbox();
        }
    }

    /// Has TorBox delete what the owner deleted. Nobody waits for it: until it has, this is
    /// done again with each `sync_torbox_if_due`.
    pub fn clear_torbox(&self) {
        let Some(tb) = self.torbox.clone() else {
            return;
        };
        if tb.leaving.now().is_empty() {
            return;
        }
        let problems = self.journal.problems.clone();
        let ask = move || {
            if let Err(e) = tb.leaving.ask(&tb.account) {
                let what = "TorBox hasn't deleted a title yet; it is asked again";
                problems.add("torbox", format!("{what}: {e}"));
            }
        };
        let thread = std::thread::Builder::new().name("torbox-delete".into());
        let _ = thread.spawn(ask);
    }

    /// Deletes what is stored of films that are gone from TorBox, however they went: deleted
    /// on its own site, or here just before the server stopped.
    fn clear_deleted_films(&self) {
        let since = crate::unix_now() - GONE_FOR.as_secs() as i64;
        // Without a sure answer nothing goes.
        if let (Some(cache), Ok(there)) = (&self.cache, self.library.at_torbox_since(since)) {
            let there = there.iter().filter_map(|i| crate::torbox::cache_key(i));
            cache.delete_others(&there.collect::<Vec<_>>(), GONE_FOR);
        }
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

    /// Fetches missing TMDB metadata for the library folder and the shows at TorBox, and shows
    /// it.
    pub fn sync_tmdb(&self) -> usize {
        let Some(tmdb) = &self.tmdb else {
            return 0;
        };
        let n = tmdb.sync(&self.activity.yield_check());
        let n = self.or_say(n);
        if n > 0 {
            self.refresh(true);
        }
        let of_torbox = self.or_say(tmdb.sync_torbox());
        if n + of_torbox > 0 {
            self.or_say(self.library.describe_episodes());
        }
        let failed = tmdb.take_failures();
        if failed > 0 {
            self.journal.problems.add(
                "tmdb",
                format!(
                    "TMDB didn't answer {failed} lookups; some titles may lack posters and details"
                ),
            );
        }
        n + of_torbox
    }

    /// Background work the database wouldn't take is on the list of problems, and done later.
    fn or_say<T: Default>(&self, done: crate::library::Result<T>) -> T {
        done.unwrap_or_else(|e| {
            self.journal.problems.add("library", e.to_string());
            T::default()
        })
    }

    /// Looks for changes in the library folder in the background, if that is due
    /// (`LOOK_EVERY`). Whoever asks for a film or the library never waits for the disk.
    pub fn look_for_changes(&self) {
        let due = {
            let mut l = self.folder.looked.lock().unwrap_or_else(|p| p.into_inner());
            let due = l.1.elapsed() >= LOOK_EVERY;
            if due {
                l.1 = Instant::now();
            }
            due
        };
        if due {
            self.folder.refresh_in_background();
        }
    }

    /// Looks for changes at once, for a film that isn't in the library: perhaps it was only
    /// just added. False when the folder is being read already.
    pub fn look_again(&self) -> bool {
        self.folder.try_refresh()
    }

    /// How many films, shows, seasons and episodes are in the library folder.
    pub fn library_items(&self) -> usize {
        let titles = self.library.local_titles().unwrap_or_default();
        titles.iter().map(LocalTitle::items).sum()
    }

    /// Reads the library folder again if anything changed there (or `always`).
    pub fn refresh(&self, always: bool) {
        self.folder.refresh(always);
    }

    /// Reads files again whose details are old, and measures the active aspect ratio of films
    /// (never of episodes), yielding immediately whenever `busy()` reports active playback.
    pub fn detect_aspects(&self, busy: &dyn Fn() -> bool) -> AspectPass {
        let _g = self.aspect_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.or_say(crate::library::media_info::fill_missing(
            &self.library,
            busy,
        ))
    }

    /// Measures the same of films at TorBox.
    pub fn measure_torbox_shapes(&self, busy: &dyn Fn() -> bool) -> AspectPass {
        let Some((tb, torrents)) = self.torbox.as_ref().zip(self.torbox_torrents()) else {
            return AspectPass::default();
        };
        let pass = tb.measure_shapes(&torrents, busy);
        if pass.done > 0 {
            self.sync_torbox_library();
        }
        pass
    }

    /// Looks for intros and credits in files not looked at yet (for up to `budget`, never
    /// while `busy()`).
    pub fn detect_markers(&self, busy: &dyn Fn() -> bool, budget: Duration) -> Pass {
        self.or_say(self.markers.detect_missing(&self.library, busy, budget))
    }
}

/// `<state>/v2/library.db`, or one in memory without a state folder (or when the file can't
/// be opened: the server still runs, and says so).
fn open_library(state: Option<&Path>, problems: &Problems) -> Library {
    if let Some(s) = state {
        match Library::open(&s.join("v2")) {
            Ok(l) => return l,
            Err(e) => {
                eprintln!("core-engine: library database: {e}; keeping it in memory");
                problems.add(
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
    fn nobody_waits_for_the_folder_to_be_read() {
        let dir = std::env::temp_dir().join(format!("app-folder-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib");
        let add = |rel: &str| {
            let film = root.join(rel);
            std::fs::create_dir_all(film.parent().unwrap()).unwrap();
            std::fs::write(&film, [0u8; 64]).unwrap();
        };
        add("Movies/First Film (2024)/First Film (2024).mkv");
        let app = App::new(&root, None, Auth::new(None, None, true), "Test".into());
        let films = || app.library.local_titles().unwrap().len();
        let long_ago = || {
            let then = Instant::now() - LOOK_EVERY - Duration::from_secs(1);
            app.folder.looked.lock().unwrap().1 = then;
        };
        assert_eq!(films(), 1);

        // While the folder is being read, looking for changes returns at once.
        let reading = app.folder.reading.lock().unwrap();
        long_ago();
        let t0 = Instant::now();
        app.look_for_changes();
        assert!(!app.look_again());
        assert!(t0.elapsed() < Duration::from_millis(200), "it waited");
        assert_eq!(films(), 1);
        drop(reading);
        let wait = Instant::now();
        while app.folder.refreshing.load(Ordering::Acquire) && wait.elapsed().as_secs() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }

        // A new film is found in the background.
        add("Movies/Second Film (2025)/Second Film (2025).mkv");
        long_ago();
        app.look_for_changes();
        let deadline = Instant::now() + Duration::from_secs(3);
        while films() < 2 {
            assert!(Instant::now() < deadline, "the new film was never found");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_files_wake_preparation_once_even_if_the_library_is_read_again() {
        let dir = std::env::temp_dir().join(format!("app-prep-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = App::new(&dir, None, Auth::new(None, None, true), "Test".into());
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
