//! What the `core://` server and the apps' API share: the library's catalog, watch progress,
//! who may come in, and the server's name.
//!
//! v2 state lives only under `<state>/v2/`: the library database (`library.db`, which holds
//! every profile's watch progress), scrub strips (`thumbs/`) and the cloud cache (`cache/`,
//! unless `MEDIA_CORE_CACHE_DIR` says elsewhere). The v1 files (`watch.json`,
//! `watch-<id>.json`, `thumbs/`) are read once at start to bring their progress in and are
//! never written again, so going back to a v1 build finds them as they were.

use crate::activity::{ActivityGate, PlaybackGuard, StreamKind};
use crate::aria2::Aria2;
use crate::auth::Auth;
use crate::catalog::{signature, Catalog};
use crate::events::Events;
use crate::ingest::Ingest;
use crate::library::Library;
use crate::markers::{Markers, Pass};
use crate::mediainfo::AspectPass;
use crate::pair::Pairing;
use crate::profiles::Profiles;
use crate::system::{Cpu, Updates};
use crate::thumbs::Thumbs;
use crate::tmdb::Tmdb;
use crate::torbox::TorBox;
use crate::watch::{WState, Watch};
use coreplayer::io::{
    ByteSource, CacheConfig, CacheManager, CachedFile, FileSource, ReadTier, Source,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// How often a request may look for changes in the library (a handful of folder stats).
const LOOK_EVERY: Duration = Duration::from_secs(10);
/// How often the TorBox account is brought into the v2 library (as its listing is cached).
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

    /// The cache manager these settings ask for: none when off, or with nowhere to put it.
    pub fn manager(&self, state: Option<&Path>) -> Option<Arc<CacheManager>> {
        if !self.enabled {
            return None;
        }
        let dir = self
            .dir
            .as_ref()
            .map(|d| d.join("media-core-v2"))
            .or_else(|| state.map(|s| s.join("v2").join("cache")))?;
        let mut cfg = CacheConfig::new(dir);
        cfg.max_bytes = self.max_bytes;
        cfg.min_free_bytes = self.min_free_bytes;
        Some(Arc::new(CacheManager::new(cfg)))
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
    /// The v2 library, brought up to date after every scan.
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
        let fresh = Arc::new(Catalog::scan_v2(&self.root, self.state.as_deref()));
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

/// Brings the library folder's catalog into the v2 library.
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
    pub ingest: Ingest,
    pub watch: Arc<Watch>,
    pub profiles: Profiles,
    pub thumbs: Thumbs,
    /// Intros and credits found by listening.
    pub markers: Arc<Markers>,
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
    /// The v2 library (`<state>/v2/library.db`): every title, file and storage location,
    /// and every profile's watch progress.
    pub library: Arc<Library>,
    /// Every stream (local and cloud `core://`, HTTP) registers here; background work
    /// stands aside while anything plays.
    pub activity: ActivityGate,
    /// Live and recent playback diagnostics (`/api/v2/diag`).
    pub diag: Arc<crate::diag::Diag>,
    /// Playback health and opt-in viewing history, in `<state>/v2/telemetry.db`.
    pub telemetry: Arc<crate::telemetry::Telemetry>,
    /// The disk cache cloud files are read through; `None` with `MEDIA_CORE_CACHE=0`.
    pub cache: Option<Arc<CacheManager>>,
    /// Release defaults and per-title overrides (`<state>/v2/release-prefs.json`).
    pub release_prefs: crate::releases::Store,
    /// Releases already read for the release finder, by info-hash.
    pub probes: crate::releases::Probes,
    cat: Arc<CatalogState>,
    aspect_lock: Mutex<()>,
    thumbs_v2_lock: Mutex<()>,
    /// Files whose v2 strip can't (or needn't) be made, so a pass doesn't try them again.
    thumbs_v2_skip: Mutex<HashMap<String, Instant>>,
    /// Cloud files recently warmed or temporarily skipped, keyed by file_id -> (resume_ms, until).
    cloud_warm_skip: Mutex<HashMap<String, (i64, Instant)>>,
    /// Bounded diagnostic state for background thumbnail jobs.
    thumbs_v2_diag: Mutex<HashMap<String, ThumbJobDiag>>,
    /// Scrub pictures saved from the keyframes cloud playback already reads.
    pub thumb_capture: crate::thumbs_capture::Capture,
    torbox_synced: Mutex<Option<Instant>>,
}

/// Diagnostic record for one background thumbnail job.
#[derive(Clone, Debug)]
struct ThumbJobDiag {
    source: &'static str,
    state: &'static str,
    done: usize,
    total: usize,
    frames: usize,
    yields: u32,
    last_progress_unix: Option<i64>,
    last_yield_unix: Option<i64>,
    last_error: Option<String>,
    retry_at_unix: Option<i64>,
    updated_unix: i64,
}

/// A v2 scrub thumbnail response: either a completed strip file or a partial strip built
/// on the fly from a resumable checkpoint.
pub enum ThumbPayload {
    Complete(PathBuf),
    Partial(Vec<u8>),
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
        if let Some(st) = &state {
            for name in ["markers.json", "mediainfo.json"] {
                let target = st.join("v2").join(name);
                if !target.exists() {
                    if let Ok(data) = std::fs::read(st.join(name)) {
                        let _ = crate::catalog::write_atomic_private(&target, &data);
                    }
                }
            }
        }
        let sig = signature(root, state.as_deref());
        let catalog = Catalog::scan_v2(root, state.as_deref());
        // Read once, to bring v1 progress into the library; never written by v2.
        let watch = Arc::new(match &state {
            Some(s) => Watch::load(&s.join("watch.json")),
            None => Watch::memory(),
        });
        let profiles = Profiles::load(state.as_deref(), watch.clone());
        let thumbs = Thumbs::new(state.as_deref());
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
                .map(|s| crate::telemetry::Telemetry::open(&s.join("v2")))
                .unwrap_or_default(),
        );
        sync_local(&library, &catalog, &events, &markers);
        profiles.attach_library(library.clone());
        let thumb_capture = thumb_capture(state.as_deref(), &library);
        for (profile, w) in profiles.v1_watches() {
            if let Err(e) = library.import_v1_watch(&profile, &w) {
                events.add(
                    "library",
                    format!("Couldn't bring v1 watch progress in for profile {profile}: {e}"),
                );
            }
        }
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
            markers: markers.clone(),
            events: events.clone(),
            cpu: Cpu::default(),
            updates: Arc::new(Updates::new("")),
            started: Instant::now(),
            tailnet_admin: false,
            library: library.clone(),
            activity: ActivityGate::new(),
            diag: Arc::new(crate::diag::Diag::with_history(telemetry.clone())),
            telemetry,
            cache: None,
            release_prefs: crate::releases::Store::open(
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
            thumbs_v2_lock: Mutex::new(()),
            thumbs_v2_skip: Mutex::new(HashMap::new()),
            cloud_warm_skip: Mutex::new(HashMap::new()),
            thumbs_v2_diag: Mutex::new(HashMap::new()),
            thumb_capture,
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
    pub fn with_cache(mut self, cache: Option<Arc<CacheManager>>) -> App {
        self.cache = cache;
        self
    }

    /// Inspect cache maps outside the library lock. A stream's close-time
    /// snapshot can predate both the last writes and subsequent eviction.
    pub(crate) fn title_v2_json(
        &self,
        id: &str,
        profile: Option<&str>,
    ) -> crate::library::Result<crate::json::Value> {
        let mut coverage = HashMap::new();
        for edition in self.library.editions(id)? {
            for file in self.library.files(&edition.id)? {
                let Some(identity) = file.identity_key.strip_prefix("torbox:") else {
                    continue;
                };
                let mut parts = identity.split(':');
                let (Some(hash), Some(fid), Some(size)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                let Ok(size) = size.parse() else { continue };
                let key = coreplayer::io::CacheKey::new(format!("tb_{hash}_{fid}"), size);
                let bytes = self
                    .cache
                    .as_ref()
                    .map_or(0, |cache| cache.cached_bytes(&key));
                coverage.insert(file.id, bytes as i64);
            }
        }
        self.library.title_with_coverage(id, profile, &coverage)
    }

    /// `<state>/v2`, where all v2 state lives.
    pub fn v2_dir(&self) -> Option<PathBuf> {
        self.state.as_ref().map(|s| s.join("v2"))
    }

    /// Brings the library folder's current catalog into the v2 library now.
    pub fn sync_library(&self) {
        let cat = self
            .cat
            .catalog
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        sync_local(&self.library, &cat, &self.events, &self.markers);
    }

    /// Brings the TorBox account's videos into the v2 library, as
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

    pub fn storage_failed(&self) -> bool {
        self.state.is_some() && self.library.path().is_none()
    }

    /// The profile a request names (none: the default), if it still exists.
    pub fn profile_id(&self, asked: Option<&str>) -> Option<String> {
        self.profiles.resolve_id(asked)
    }

    /// A profile's v2 progress as a v1 `Watch` keyed by v1 id (read only): what the v1
    /// listing code reads. An unknown profile reads as the default one.
    pub fn watch_view(&self, profile: Option<&str>) -> Arc<Watch> {
        self.profiles.watch_for(profile)
    }

    /// The most recent progress any profile has for a v1 id (admin Now Playing).
    pub fn latest_watch(&self, v1_id: &str) -> Option<WState> {
        self.profiles
            .list()
            .iter()
            .filter_map(|p| {
                self.library
                    .v1_watch_states(&p.id)
                    .ok()?
                    .into_iter()
                    .find(|(id, _)| id == v1_id)
                    .map(|(_, s)| s)
            })
            .max_by(|a, b| a.at.total_cmp(&b.at))
    }

    pub(crate) fn legacy_strip(&self, id: &str) -> Option<PathBuf> {
        let path = self.thumbs.file_of(id)?;
        let r = self.library.resolve_v1_id(id).ok()??;
        let file = r.file?;
        (file.identity_key.starts_with("local:") && r.locations.iter().any(|l| l.available))
            .then_some(path)
    }

    pub(crate) fn legacy_thumb_count(&self, id: &str) -> usize {
        let n = self.thumbs.count(id);
        if n > 0 && self.legacy_strip(id).is_some() {
            n
        } else {
            0
        }
    }

    /// The v2 scrub strip for a v1 id, when one has been made.
    pub fn thumb_strip_v2(&self, v1_id: &str) -> Option<PathBuf> {
        let v2 = self.v2_dir()?;
        let file = self.library.resolve_v1_id(v1_id).ok()??.file?;
        let p = crate::thumbs_v2::strip_path(&v2, &file.id);
        if p.is_file() {
            return Some(p);
        }
        if file.thumb_count > 0 {
            let _ = self.library.set_thumb_count(&file.id, 0);
        }
        None
    }

    /// The v2 scrub strip for a v1 id, falling back to a partial strip assembled from an
    /// in-progress `MCK2` checkpoint when no complete strip exists yet.
    pub fn thumb_strip_v2_or_partial(&self, v1_id: &str) -> Option<ThumbPayload> {
        if let Some(p) = self.thumb_strip_v2(v1_id) {
            return Some(ThumbPayload::Complete(p));
        }
        let v2 = self.v2_dir()?;
        let file = self.library.resolve_v1_id(v1_id).ok()??.file?;
        let part = crate::thumbs_v2::part_path(&v2, &file.id);
        crate::thumbs_v2::partial_strip(&part, &file.id).map(|(bin, _)| ThumbPayload::Partial(bin))
    }

    /// Number of decoded frames available in an in-progress checkpoint for `v1_id` (0 if none).
    pub fn partial_thumb_count_v1(&self, v1_id: &str) -> usize {
        let Some(v2) = self.v2_dir() else {
            return 0;
        };
        let Some(file) = self
            .library
            .resolve_v1_id(v1_id)
            .ok()
            .flatten()
            .and_then(|r| r.file)
        else {
            return 0;
        };
        let part = crate::thumbs_v2::part_path(&v2, &file.id);
        crate::thumbs_v2::checkpoint_info(&part, Some(&file.id)).map_or(0, |(_, info)| info.frames)
    }

    /// Diagnostic summary of background thumbnail generation jobs (in-memory state plus any
    /// `.part` checkpoints on disk so paused/interrupted jobs stay visible across restarts).
    pub fn thumb_diagnostics(&self) -> crate::json::Value {
        use crate::json::Value;
        let now_unix = crate::unix_now();
        let mut by_id: HashMap<String, Value> = HashMap::new();
        let mut checkpoints: HashMap<String, crate::thumbs_v2::CheckpointInfo> = HashMap::new();
        if let Some(v2) = self.v2_dir() {
            if let Ok(entries) = std::fs::read_dir(v2.join("thumbs")) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("part") {
                        if let Some((fid, info)) = crate::thumbs_v2::checkpoint_info(&p, None) {
                            checkpoints.insert(fid, info);
                        }
                    }
                }
            }
        }
        let skips: HashMap<String, i64> = {
            let now = Instant::now();
            self.skipped_thumbs()
                .iter()
                .filter_map(|(k, until)| {
                    until
                        .checked_duration_since(now)
                        .map(|left| (k.clone(), now_unix + left.as_secs() as i64))
                })
                .collect()
        };
        let mem: Vec<(String, ThumbJobDiag)> = self
            .thumbs_v2_diag
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (fid, d) in mem {
            let cp = checkpoints.remove(&fid);
            let mut o = Value::obj();
            o.push("file_id", fid.as_str());
            o.push("source", d.source);
            o.push("state", d.state);
            let done = cp.as_ref().map_or(d.done, |c| c.done.max(d.done));
            let total = cp.as_ref().map_or(d.total, |c| c.total.max(d.total));
            let frames = cp.as_ref().map_or(d.frames, |c| c.frames.max(d.frames));
            o.push("done", done as i64);
            o.push("total", total as i64);
            o.push("frames", frames as i64);
            o.push(
                "partial_available",
                cp.as_ref().is_some_and(|c| c.frames > 0),
            );
            if let Some(ms) = cp.as_ref().and_then(|c| c.last_pts_ms) {
                o.push("last_pts_ms", ms);
            }
            if d.yields > 0 {
                o.push("yields", d.yields as i64);
            }
            if let Some(ts) = cp
                .as_ref()
                .and_then(|c| c.modified_unix)
                .or(d.last_progress_unix)
            {
                o.push("last_progress_at", ts);
            }
            if let Some(ts) = d.last_yield_unix {
                o.push("last_yield_at", ts);
            }
            if let Some(err) = &d.last_error {
                o.push("last_error", err.as_str());
            }
            if let Some(ts) = skips.get(&fid).copied().or(d.retry_at_unix) {
                if ts > now_unix {
                    o.push("retry_at", ts);
                }
            }
            o.push("updated_at", d.updated_unix);
            by_id.insert(fid, o);
        }
        // Any checkpoint on disk not yet in memory (e.g. after a restart).
        for (fid, cp) in checkpoints {
            let mut o = Value::obj();
            o.push("file_id", fid.as_str());
            o.push("source", "unknown");
            o.push("state", "checkpointed");
            o.push("done", cp.done as i64);
            o.push("total", cp.total as i64);
            o.push("frames", cp.frames as i64);
            o.push("partial_available", cp.frames > 0);
            if let Some(ms) = cp.last_pts_ms {
                o.push("last_pts_ms", ms);
            }
            if let Some(ts) = cp.modified_unix {
                o.push("last_progress_at", ts);
                o.push("updated_at", ts);
            }
            if let Some(&ts) = skips.get(&fid) {
                if ts > now_unix {
                    o.push("retry_at", ts);
                }
            }
            by_id.insert(fid, o);
        }
        let mut jobs: Vec<Value> = by_id.into_values().collect();
        jobs.sort_by(|a, b| b.n("updated_at").total_cmp(&a.n("updated_at")));
        jobs.truncate(32);
        let mut out = Value::obj();
        out.push("jobs", jobs);
        let c = self.thumb_capture.stats();
        let mut cap = Value::obj();
        cap.push("queued", c.queued as i64);
        cap.push("dropped", c.dropped as i64);
        cap.push("saved", c.saved as i64);
        cap.push("undecoded", c.undecoded as i64);
        cap.push("finished", c.finished as i64);
        cap.push("skipped", c.skipped as i64);
        out.push("playback_capture", cap);
        out
    }

    fn note_thumb_job(
        &self,
        file_id: &str,
        source: &'static str,
        f: impl FnOnce(&mut ThumbJobDiag),
    ) {
        let now = crate::unix_now();
        let mut map = self
            .thumbs_v2_diag
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if map.len() >= 64 && !map.contains_key(file_id) {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.updated_unix)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        let entry = map.entry(file_id.to_string()).or_insert(ThumbJobDiag {
            source,
            state: "running",
            done: 0,
            total: 0,
            frames: 0,
            yields: 0,
            last_progress_unix: None,
            last_yield_unix: None,
            last_error: None,
            retry_at_unix: None,
            updated_unix: now,
        });
        entry.source = source;
        entry.updated_unix = now;
        f(entry);
    }

    /// Makes missing v2 scrub strips (`<state>/v2/thumbs/<file id>.bin`), one file at a
    /// time, stopping the moment `busy()` says something plays. Library files are read from
    /// disk; cloud files only through the cache, and only when their container has a keyframe
    /// index (never a whole film over the internet to find keyframes). A library file that
    /// already has a v1 strip is served from that one. Returns the strips made.
    pub fn generate_thumbs_v2(&self, busy: &dyn Fn() -> bool) -> usize {
        let Some(v2) = self.v2_dir() else {
            return 0;
        };
        let _g = self
            .thumbs_v2_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.skipped_thumbs()
            .retain(|_, until| *until > Instant::now());
        let skip_len = self.skipped_thumbs().len();
        let jobs = match self.library.files_needing_thumbs(skip_len + 32) {
            Ok(j) => j,
            Err(_) => return 0,
        };
        let mut made = 0;
        for job in jobs {
            if busy() {
                break;
            }
            if self.skipped_thumbs().contains_key(&job.file_id) {
                continue;
            }
            let path = crate::thumbs_v2::strip_path(&v2, &job.file_id);
            if let Some(h) = crate::thumbs_v2::read_mct2_header(&path) {
                let _ = self.library.set_thumb_count(&job.file_id, h.frames as i64);
                continue;
            }
            if job.local_path.is_some()
                && job.v1_ids.iter().any(|id| self.legacy_thumb_count(id) > 0)
            {
                self.skip_thumbs(&job.file_id);
                continue;
            }
            let source_kind = if job.local_path.is_some() {
                "local"
            } else {
                "cloud"
            };
            let part = crate::thumbs_v2::part_path(&v2, &job.file_id);
            let pre_cp =
                crate::thumbs_v2::checkpoint_info(&part, Some(&job.file_id)).map(|(_, i)| i);
            self.note_thumb_job(&job.file_id, source_kind, |d| {
                d.state = "running";
                d.retry_at_unix = None;
                if let Some(cp) = &pre_cp {
                    d.done = cp.done;
                    d.total = cp.total;
                    d.frames = cp.frames;
                    d.last_progress_unix = cp.modified_unix;
                }
            });
            // The cached file stays open while its strip is made.
            let mut _held = None;
            let mut opts = crate::thumbs_v2::Options::default();
            let src: Source = if let Some(p) = &job.local_path {
                match FileSource::open(p) {
                    Ok(f) => Arc::new(f),
                    Err(e) => {
                        let reason = safe_thumb_reason(&format!("open failed: {}", e.kind()));
                        let retry_at = self.skip_thumbs(&job.file_id);
                        self.note_thumb_job(&job.file_id, source_kind, |d| {
                            d.state = "failed";
                            d.last_error = Some(reason);
                            d.retry_at_unix = Some(retry_at);
                        });
                        continue;
                    }
                }
            } else {
                opts.require_index = true;
                match self.cloud_thumb_source(job.torbox) {
                    Ok((src, cf)) => {
                        _held = Some(cf);
                        src
                    }
                    Err((reason, transient)) => {
                        let retry_at = if transient {
                            self.skip_thumbs_for(&job.file_id, 120)
                        } else {
                            self.skip_thumbs(&job.file_id)
                        };
                        self.note_thumb_job(&job.file_id, source_kind, |d| {
                            d.state = "failed";
                            d.last_error = Some(safe_thumb_reason(&reason));
                            d.retry_at_unix = Some(retry_at);
                        });
                        continue;
                    }
                }
            };
            match crate::thumbs_v2::generate(src, &job.file_id, &v2, &opts, busy) {
                crate::thumbs_v2::GenOutcome::Done { frames } => {
                    let _ = self.library.set_thumb_count(&job.file_id, frames as i64);
                    let now = crate::unix_now();
                    self.note_thumb_job(&job.file_id, source_kind, |d| {
                        d.state = "done";
                        d.done = frames;
                        d.total = frames;
                        d.frames = frames;
                        d.last_progress_unix = Some(now);
                        d.last_error = None;
                        d.retry_at_unix = None;
                    });
                    made += 1;
                }
                crate::thumbs_v2::GenOutcome::Yielded { done, total } => {
                    let cp = crate::thumbs_v2::checkpoint_info(&part, Some(&job.file_id))
                        .map(|(_, i)| i);
                    let now = crate::unix_now();
                    self.note_thumb_job(&job.file_id, source_kind, |d| {
                        d.state = "yielded";
                        d.done = cp.as_ref().map_or(done, |c| c.done);
                        d.total = cp.as_ref().map_or(total, |c| c.total);
                        d.frames = cp.as_ref().map_or(done, |c| c.frames);
                        d.yields += 1;
                        d.last_yield_unix = Some(now);
                        if let Some(ts) = cp.and_then(|c| c.modified_unix) {
                            d.last_progress_unix = Some(ts);
                        }
                    });
                    break;
                }
                crate::thumbs_v2::GenOutcome::TransientFailed(reason) => {
                    let safe = safe_thumb_reason(&reason);
                    let retry_at = self.skip_thumbs_for(&job.file_id, 120);
                    let cp = crate::thumbs_v2::checkpoint_info(&part, Some(&job.file_id))
                        .map(|(_, i)| i);
                    eprintln!(
                        "core-engine: thumbs paused (retry in 2m) for {}: {safe}",
                        job.file_id
                    );
                    self.note_thumb_job(&job.file_id, source_kind, |d| {
                        d.state = "failed";
                        d.last_error = Some(safe);
                        d.retry_at_unix = Some(retry_at);
                        if let Some(c) = cp {
                            d.done = c.done;
                            d.total = c.total;
                            d.frames = c.frames;
                            d.last_progress_unix = c.modified_unix;
                        }
                    });
                }
                crate::thumbs_v2::GenOutcome::Failed(reason) => {
                    let safe = safe_thumb_reason(&reason);
                    let retry_at = self.skip_thumbs(&job.file_id);
                    let cp = crate::thumbs_v2::checkpoint_info(&part, Some(&job.file_id))
                        .map(|(_, i)| i);
                    eprintln!("core-engine: thumbs failed for {}: {safe}", job.file_id);
                    self.note_thumb_job(&job.file_id, source_kind, |d| {
                        d.state = "failed";
                        d.last_error = Some(safe);
                        d.retry_at_unix = Some(retry_at);
                        if let Some(c) = cp {
                            d.done = c.done;
                            d.total = c.total;
                            d.frames = c.frames;
                            d.last_progress_unix = c.modified_unix;
                        }
                    });
                }
            }
        }
        made
    }

    /// A TorBox file opened through the cache for thumbnails. Keyframe-index enforcement is
    /// handled once inside `thumbs_v2::generate` (`Options::require_index`) so the container
    /// is never parsed twice. Returns `Err((reason, transient))`.
    fn cloud_thumb_source(
        &self,
        torbox: Option<(u64, u64)>,
    ) -> Result<(Source, Arc<coreplayer::io::CachedFile>), (String, bool)> {
        let (tid, fid) = torbox.ok_or_else(|| ("missing cloud reference".to_string(), false))?;
        let tb = self
            .torbox
            .as_ref()
            .ok_or_else(|| ("TorBox not configured".to_string(), false))?;
        let cache = self
            .cache
            .as_ref()
            .ok_or_else(|| ("cloud cache disabled".to_string(), false))?;
        let (hash, size, _) = tb
            .file_identity(tid, fid)
            .ok_or_else(|| ("cloud file identity unavailable".to_string(), true))?;
        if hash.is_empty() || size == 0 {
            return Err(("empty cloud file identity".into(), false));
        }
        let (src, cf, _) = tb
            .open_cached_or_direct_source(Some(cache), tid, fid, ReadTier::ProbeOrThumb)
            .map_err(|e| {
                (
                    format!("opening cloud source: {}", e.kind()),
                    e.is_transient(),
                )
            })?;
        let cf = cf.ok_or_else(|| ("cloud source not cached".to_string(), false))?;
        Ok((src, cf))
    }

    fn skipped_thumbs(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.thumbs_v2_skip
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn skip_thumbs(&self, file_id: &str) -> i64 {
        self.skip_thumbs_for(file_id, 3600)
    }

    fn skip_thumbs_for(&self, file_id: &str, secs: u64) -> i64 {
        self.skipped_thumbs().insert(
            file_id.to_string(),
            Instant::now() + Duration::from_secs(secs),
        );
        crate::unix_now() + secs as i64
    }

    /// Quietly warms the opening or saved resume window (128 MiB) of up to 6 in-progress or
    /// recently added cloud-only files into the disk cache while idle. Yields immediately when
    /// `busy()` flips, skips files already warm on disk, and stops before pushing out watched
    /// cache entries. Returns how many files received fresh warm bytes.
    pub fn warm_cloud_heads(&self, busy: &dyn Fn() -> bool) -> usize {
        const IDLE_WARM_FILES: usize = 6;
        const IDLE_WARM_BYTES: u64 = 128 << 20;
        const WARM_RETRY_SECS: u64 = 600;
        const WARM_DONE_RECHECK_SECS: u64 = 1800;

        let (Some(tb), Some(cache)) = (&self.torbox, &self.cache) else {
            return 0;
        };
        if !cache.disk_ok() || busy() {
            return 0;
        }
        let max_bytes = cache.config().max_bytes;
        if max_bytes == 0 {
            return 0;
        }
        let jobs = match self.library.cloud_warm_targets(IDLE_WARM_FILES) {
            Ok(j) => j,
            Err(_) => return 0,
        };
        let now = Instant::now();
        {
            let mut skips = self
                .cloud_warm_skip
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            skips.retain(|_, (_, until)| *until > now);
        }
        let mut warmed = 0usize;
        for job in jobs {
            if busy() {
                break;
            }
            {
                let skips = self
                    .cloud_warm_skip
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if skips
                    .get(&job.file_id)
                    .is_some_and(|&(ms, until)| ms == job.resume_ms && until > Instant::now())
                {
                    continue;
                }
            }
            // Never push watched movies out of the cache just to speculatively warm.
            let ceiling = if job.resume_ms > 0 {
                max_bytes * 7 / 8
            } else {
                max_bytes * 3 / 4
            };
            if cache.disk_usage().saturating_add(IDLE_WARM_BYTES) > ceiling {
                continue;
            }
            let (tid, fid) = job.torbox;
            let (probe_src, Some(cf), cache_key) = (match tb.open_cached_or_direct_source(
                Some(cache),
                tid,
                fid,
                ReadTier::ProbeOrThumb,
            ) {
                Ok(v) => v,
                Err(_) => {
                    self.cloud_warm_skip
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(
                            job.file_id.clone(),
                            (
                                job.resume_ms,
                                Instant::now() + Duration::from_secs(WARM_RETRY_SECS),
                            ),
                        );
                    continue;
                }
            }) else {
                continue;
            };
            // Parse once on ProbeOrThumb so headers and seek index land on disk too.
            let start_offset = if job.resume_ms > 0 {
                match resolve_resume_offset(probe_src, job.resume_ms) {
                    Ok(Some(off)) => {
                        cf.set_resume_pos(Some(off));
                        off
                    }
                    Ok(None) => {
                        self.cloud_warm_skip
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(
                                job.file_id.clone(),
                                (
                                    job.resume_ms,
                                    Instant::now() + Duration::from_secs(WARM_DONE_RECHECK_SECS),
                                ),
                            );
                        continue;
                    }
                    Err(_) => {
                        self.cloud_warm_skip
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(
                                job.file_id.clone(),
                                (
                                    job.resume_ms,
                                    Instant::now() + Duration::from_secs(WARM_RETRY_SECS),
                                ),
                            );
                        continue;
                    }
                }
            } else {
                if cf.missing_bytes_in(0, 4 << 20) > 0 {
                    let _ = coreplayer::container::open_with_chunk(
                        probe_src,
                        crate::thumbs_v2::OPEN_CHUNK,
                    );
                }
                0
            };
            if busy() {
                break;
            }
            match warm_cached_window(&cf, start_offset, IDLE_WARM_BYTES, busy) {
                Ok(did_work) => {
                    if did_work {
                        warmed += 1;
                        if let Some(ck) = &cache_key {
                            let held = cf.coverage().cached_bytes as i64;
                            let _ = self.library.upsert_sparse_cache(&job.file_id, ck, held);
                        }
                    }
                    if !busy() {
                        self.cloud_warm_skip
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(
                                job.file_id.clone(),
                                (
                                    job.resume_ms,
                                    Instant::now() + Duration::from_secs(WARM_DONE_RECHECK_SECS),
                                ),
                            );
                    }
                }
                Err(_) => {
                    self.cloud_warm_skip
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(
                            job.file_id.clone(),
                            (
                                job.resume_ms,
                                Instant::now() + Duration::from_secs(WARM_RETRY_SECS),
                            ),
                        );
                }
            }
        }
        warmed
    }
}

/// Finds the byte offset of the keyframe at `resume_ms` using the container's index.
/// Returns `Ok(None)` if the container lacks a keyframe index.
fn resolve_resume_offset(src: Source, resume_ms: i64) -> coreplayer::Result<Option<u64>> {
    let mut demux = coreplayer::container::open_with_chunk(src, crate::thumbs_v2::OPEN_CHUNK)?;
    if demux.keyframes().is_empty() {
        return Ok(None);
    }
    demux.seek(coreplayer::Us::from_ms(resume_ms))?;
    match demux.read() {
        Ok(p) => Ok(Some(p.pos)),
        Err(coreplayer::Error::Eof) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Sequentially warms `[start_offset, start_offset + bytes)` of `cf` onto disk at low
/// `ReadAhead` priority, yielding immediately if `busy()` flips. Returns `Ok(true)` if fresh
/// bytes were fetched and flushed, `Ok(false)` if already warm or preempted.
fn warm_cached_window(
    cf: &Arc<CachedFile>,
    start_offset: u64,
    bytes: u64,
    busy: &dyn Fn() -> bool,
) -> coreplayer::Result<bool> {
    let end = start_offset.saturating_add(bytes).min(cf.len());
    if start_offset >= end || cf.coverage().disk_degraded {
        return Ok(false);
    }
    let window = end - start_offset;
    if cf.missing_bytes_in(start_offset, window) <= window / 10 {
        return Ok(false);
    }
    let warm = cf.open_source(ReadTier::ReadAhead);
    warm.will_read(start_offset);
    let mut pos = start_offset;
    let mut buf = vec![0u8; 256 << 10];
    let mut fetched = false;
    while pos < end {
        if busy() || cf.coverage().disk_degraded {
            warm.cancel();
            return Ok(false);
        }
        let want = (end - pos).min(buf.len() as u64) as usize;
        let n = warm.read_at(pos, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        fetched = true;
        pos += n as u64;
    }
    drop(warm);
    if fetched {
        let _ = cf.flush(Duration::from_secs(10));
    }
    Ok(fetched)
}

/// Playback's thumbnail capture, writing beside the idle run's strips; it records the strips
/// it finishes in the library, and starts no checkpoint for a file the library dropped.
fn thumb_capture(state: Option<&Path>, library: &Arc<Library>) -> crate::thumbs_capture::Capture {
    let capture = crate::thumbs_capture::Capture::new(
        state.map(|s| s.join("v2")),
        crate::thumbs_capture::CaptureOptions::default(),
    );
    let (known, finished) = (library.clone(), library.clone());
    capture.set_hooks(
        Arc::new(move |id: &str| known.get_file(id).ok().flatten().is_some()),
        Arc::new(move |id: &str, frames: usize| {
            let _ = finished.set_thumb_count(id, frames as i64);
        }),
    );
    capture
}

/// Redacts paths, URLs, and query strings from a thumbnail failure reason.
fn safe_thumb_reason(msg: &str) -> String {
    let mut out = String::new();
    for (i, w) in msg.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if w.contains("://") || w.contains('/') || w.contains('\\') || w.contains('?') {
            out.push_str("[redacted]");
        } else {
            out.push_str(w);
        }
    }
    out.chars().take(140).collect()
}

impl App {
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

    /// Registers an HTTP `/api/v1/stream` response of an unnamed file until the guard drops
    /// (`activity.register_with` names the file).
    pub fn track_http_stream(&self) -> PlaybackGuard {
        self.activity
            .register(StreamKind::HttpStream, "", "HTTP stream", None)
    }

    /// Active HTTP video stream responses right now.
    pub fn http_streams(&self) -> usize {
        self.activity
            .all_sessions()
            .iter()
            .filter(|s| s.kind == StreamKind::HttpStream)
            .count()
    }

    /// Upgrades legacy mediainfo entries and computes active aspect ratios for movies
    /// (never TV episodes), yielding immediately whenever `busy()` reports active playback.
    pub fn detect_aspects(&self, busy: &dyn Fn() -> bool) -> AspectPass {
        let Some(state) = self.v2_dir() else {
            return AspectPass::default();
        };
        let _g = self.aspect_lock.lock().unwrap_or_else(|p| p.into_inner());
        crate::mediainfo::fill_missing(&state, &self.catalog(), busy, &|| self.refresh(true))
    }

    /// Watch progress for the requested profile id (defaulting to the primary profile), read
    /// from the v2 library (`watch_view`).
    pub fn watch_for(&self, profile: Option<&str>) -> Arc<Watch> {
        self.watch_view(profile)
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
        assert!(!app.activity.is_playing());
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
            assert!(s.manager(Some(Path::new("/srv/state"))).is_none());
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
        assert!(CacheSettings::default().manager(None).is_none());
    }

    #[test]
    fn warm_cached_window_warms_bounded_range_skips_warm_and_yields_on_busy() {
        use coreplayer::io::CacheKey;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let data: Arc<Vec<u8>> = Arc::new((0..(4 << 20)).map(|i| (i % 251) as u8).collect());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/film.mkv", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let (d2, h2) = (data.clone(), hits.clone());
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let (d, h) = (d2.clone(), h2.clone());
                std::thread::spawn(move || {
                    let mut r = BufReader::new(s.try_clone().unwrap());
                    let mut w = s;
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let (mut from, mut to) = (0usize, None);
                        loop {
                            let mut hdr = String::new();
                            if r.read_line(&mut hdr).unwrap_or(0) == 0 {
                                return;
                            }
                            let low = hdr.trim_end().to_ascii_lowercase();
                            if low.is_empty() {
                                break;
                            }
                            if let Some(v) = low.strip_prefix("range: bytes=") {
                                let (a, b) = v.split_once('-').unwrap();
                                from = a.parse().unwrap();
                                to = b.parse().ok();
                            }
                        }
                        h.fetch_add(1, Ordering::SeqCst);
                        let end = to.unwrap_or(d.len() - 1).min(d.len() - 1);
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{end}/{}\r\nAccept-Ranges: bytes\r\n\r\n",
                            end - from + 1,
                            d.len()
                        );
                        if w.write_all(head.as_bytes()).is_err()
                            || w.write_all(&d[from..=end]).is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("app-warm-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = CacheConfig::new(&dir);
        cfg.chunk_size = 16 << 10;
        cfg.min_free_bytes = 0;
        cfg.read_ahead_bytes = 2 << 20;
        let mgr = CacheManager::new(cfg);
        let cf = mgr
            .open(CacheKey::new("warm-film", data.len() as u64), &url)
            .unwrap();

        // Warm 512 KiB starting at 512 KiB: lands on disk and does not overshoot the whole file.
        assert!(warm_cached_window(&cf, 512 << 10, 512 << 10, &|| false).unwrap());
        assert_eq!(cf.missing_bytes_in(512 << 10, 512 << 10), 0);
        assert!(
            cf.coverage().cached_bytes <= (1 << 20),
            "background warming overshot: {:?}",
            cf.coverage()
        );

        // Already warm: zero extra HTTP requests.
        let before = hits.load(Ordering::SeqCst);
        assert!(!warm_cached_window(&cf, 512 << 10, 512 << 10, &|| false).unwrap());
        assert_eq!(hits.load(Ordering::SeqCst), before);

        // Busy immediately yields without fetching a cold region.
        assert!(!warm_cached_window(&cf, 2 << 20, 512 << 10, &|| true).unwrap());
        assert_eq!(hits.load(Ordering::SeqCst), before);
        assert_eq!(cf.missing_bytes_in(2 << 20, 512 << 10), 512 << 10);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
