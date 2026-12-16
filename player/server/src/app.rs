//! What the `core://` server and the apps' API share: the library's catalog, watch progress,
//! who may come in, and the server's name.

use crate::aria2::Aria2;
use crate::auth::Auth;
use crate::catalog::{signature, Catalog};
use crate::events::Events;
use crate::ingest::Ingest;
use crate::markers::{Markers, Pass};
use crate::pair::Pairing;
use crate::profiles::Profiles;
use crate::system::{Cpu, Updates};
use crate::thumbs::Thumbs;
use crate::tmdb::Tmdb;
use crate::watch::Watch;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// How often a request may look for changes in the library (a handful of folder stats).
const LOOK_EVERY: Duration = Duration::from_secs(10);

pub struct App {
    /// The library, as given (state files name paths under it this way).
    pub root: PathBuf,
    pub state: Option<PathBuf>,
    pub name: String,
    pub auth: Auth,
    pub pairing: Pairing,
    pub tmdb: Option<Tmdb>,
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
    catalog: RwLock<Arc<Catalog>>,
    /// The library's signature at the last scan, and when it was last looked at.
    looked: Mutex<(u64, Instant)>,
    /// Serialises library rescans so concurrent refreshes never race on `mediainfo.json`
    /// or overwrite a newer catalog with an older scan.
    scan_mu: Mutex<()>,
}

impl App {
    /// Reads the library and the state folder.
    pub fn new(
        root: &Path,
        state: Option<PathBuf>,
        auth: Auth,
        name: String,
        tmdb: Option<Tmdb>,
        aria: Option<Aria2>,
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
            state,
            name,
            auth,
            pairing: Pairing::new(setup_path),
            tmdb,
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
            catalog: RwLock::new(Arc::new(catalog)),
            looked: Mutex::new((sig, Instant::now())),
            scan_mu: Mutex::new(()),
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

    /// The catalog, scanned again first when the library changed (checked now and then).
    pub fn catalog(&self) -> Arc<Catalog> {
        let due = {
            let mut l = self.looked.lock().unwrap_or_else(|p| p.into_inner());
            let due = l.1.elapsed() >= LOOK_EVERY;
            if due {
                l.1 = Instant::now();
            }
            due
        };
        if due {
            self.refresh(false);
        }
        self.catalog
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Scans the library again if anything changed (or `always`).
    pub fn refresh(&self, always: bool) {
        let _scan = self.scan_mu.lock().unwrap_or_else(|p| p.into_inner());
        let sig = signature(&self.root, self.state.as_deref());
        {
            let mut l = self.looked.lock().unwrap_or_else(|p| p.into_inner());
            if !always && sig == l.0 {
                return;
            }
            l.0 = sig;
        }
        let fresh = Arc::new(Catalog::scan(&self.root, self.state.as_deref()));
        *self.catalog.write().unwrap_or_else(|p| p.into_inner()) = fresh;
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
            // Perhaps it was only just added: look once more, now.
            if !is_item_id(id) {
                return None;
            }
            self.refresh(false);
            lookup(&self.catalog.read().unwrap_or_else(|p| p.into_inner()))
        })
    }
}

/// An item id: 12 lower-case hex digits.
pub fn is_item_id(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
