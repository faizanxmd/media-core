//! The server: what it is started with, its open connections, and a handle to use and stop it.

use crate::ai::Ai;
use crate::app::{App, CacheSettings};
use crate::choosing::index::Index;
use crate::doors::auth::Auth;
use crate::library::tmdb;
use crate::playing::activity::ActivityGate;
use crate::playing::connection::connection;
use crate::playing::films::Place;
use crate::playing::media::Manifest;
use crate::playing::pace;
use crate::playing::shelf::{Key, Shelf};
use crate::saving::keeping::Keeper;
use crate::torbox::account::Account;
use crate::torbox::TorBox;
use crate::{system, unix_now, web};
use shared::bytes::Who;
use shared::media::TrackId;
use shared::Result;
use std::collections::{HashMap, HashSet};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;
use streaming::Router;

/// Cap on simultaneous `core://` streaming connections.
const MAX_CORE_CONNS: usize = 64;

#[derive(Clone, Debug)]
pub struct Config {
    /// The library: every path a player asks for is inside it.
    pub root: PathBuf,
    /// A secret a player may send as `Bearer <token>`.
    pub token: Option<String>,
    /// The state folder: the library database, and everything else the server remembers.
    /// Without one, it all lives in memory.
    pub state: Option<PathBuf>,
    /// The paired devices' keys (default: `devices.json` in the state folder).
    pub devices: Option<PathBuf>,
    /// Loopback may come in without a key (development and tests).
    pub open: bool,
    /// The server's name, as the apps list it.
    pub name: String,
    /// Films whose manifest is kept warm.
    pub cache_films: usize,
    /// Bounds on how much each connection keeps in flight.
    pub window: pace::Window,
    /// Optional TMDB API key (v3 key or v4 Bearer token). Falls back to `<state>/tmdb.key`.
    pub tmdb_key: Option<String>,
    /// Optional TMDB base URL overrides (for offline tests).
    pub tmdb_api_base: Option<String>,
    pub tmdb_img_base: Option<String>,
    /// Optional TorBox API key. Falls back to `<state>/torbox.key`.
    pub torbox_key: Option<String>,
    /// Optional DeepSeek API key, for reading written release preferences. Falls back to `<state>/deepseek.key`.
    pub deepseek_key: Option<String>,
    /// Where to look for the newest release (`system::RELEASES`); `None` never looks.
    pub releases_url: Option<String>,
    /// Tailscale devices (100.64.0.0/10, fd7a:115c:a1e0::/48) may use the management site
    /// and API. Video (`/api/v1/stream`, subtitles, core://) stays home network only.
    pub tailnet_admin: bool,
    /// Optional TorBox API base URL override (for offline tests).
    pub torbox_api_base: Option<String>,
    /// Optional release index (Torrentio-style) and DeepSeek chat URL overrides (for offline tests).
    pub torrentio_base: Option<String>,
    pub deepseek_url: Option<String>,
    /// After the last stream ends, background work waits this long (2 s in production).
    pub activity_cooldown: Duration,
    /// The cloud disk cache (`MEDIA_CORE_CACHE*`, read by `CacheSettings::from_env`).
    pub cache: CacheSettings,
    /// Where to ask what the others at home use of the internet line.
    pub router: Router,
}

impl Config {
    pub fn new(root: impl Into<PathBuf>) -> Config {
        Config {
            root: root.into(),
            token: None,
            state: None,
            devices: None,
            open: false,
            name: "Media Core".into(),
            cache_films: 64,
            window: pace::Window::default(),
            tmdb_key: None,
            tmdb_api_base: None,
            tmdb_img_base: None,
            torbox_key: None,
            deepseek_key: None,
            releases_url: None,
            tailnet_admin: false,
            torbox_api_base: None,
            torrentio_base: None,
            deepseek_url: None,
            activity_cooldown: Duration::ZERO,
            cache: CacheSettings::default(),
            router: Router::Off,
        }
    }
}

/// Counts for tests, benchmarks and logs.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub connections: u64,
    pub bytes_out: u64,
    pub packets_out: u64,
    /// Packets and bytes sent, by track.
    pub by_track: HashMap<TrackId, (u64, u64)>,
    /// Opens served by forking a film already parsed (nothing read for its header).
    pub opens_forked: u64,
    pub opens_cold: u64,
    pub refused: u64,
    /// Seeks and scrubs served.
    pub seeks: u64,
    pub scrubs: u64,
    /// Pictures left out after exact seeks (before the target, nothing refers to them), and
    /// their bytes.
    pub thinned: u64,
    pub thinned_bytes: u64,
    /// Times a connection stopped sending to wait for the player's ACK.
    pub window_waits: u64,
    /// The most any connection has had written and not acknowledged.
    pub max_in_flight: u64,
    /// Tracks changed for a player (`ClientMsg::Transform`).
    pub transforms: u64,
    /// Dolby Vision RPUs rewritten as 8.1, and enhancement layer units left out.
    pub dovi_rpus: u64,
    pub dovi_el_dropped: u64,
    /// Sound decoders started (one per track and seek), and PCM packets sent.
    pub pcm_decoders: u64,
    pub pcm_packets: u64,
}

impl Stats {
    /// Another connection's counts, on top of these.
    fn add(&mut self, other: &Stats) {
        // Named one by one, so that a new count can't be forgotten here.
        let Stats {
            connections,
            bytes_out,
            packets_out,
            by_track,
            opens_forked,
            opens_cold,
            refused,
            seeks,
            scrubs,
            thinned,
            thinned_bytes,
            window_waits,
            max_in_flight,
            transforms,
            dovi_rpus,
            dovi_el_dropped,
            pcm_decoders,
            pcm_packets,
        } = other;
        self.connections += connections;
        self.bytes_out += bytes_out;
        self.packets_out += packets_out;
        for (track, (packets, bytes)) in by_track {
            let sum = self.by_track.entry(*track).or_default();
            sum.0 += packets;
            sum.1 += bytes;
        }
        self.opens_forked += opens_forked;
        self.opens_cold += opens_cold;
        self.refused += refused;
        self.seeks += seeks;
        self.scrubs += scrubs;
        self.thinned += thinned;
        self.thinned_bytes += thinned_bytes;
        self.window_waits += window_waits;
        self.max_in_flight = self.max_in_flight.max(*max_in_flight);
        self.transforms += transforms;
        self.dovi_rpus += dovi_rpus;
        self.dovi_el_dropped += dovi_el_dropped;
        self.pcm_decoders += pcm_decoders;
        self.pcm_packets += pcm_packets;
    }
}

/// One connection's own counts: it adds to them with every packet, and never waits for
/// another connection to do so.
#[derive(Clone, Default)]
pub(crate) struct Counts(Arc<Mutex<Stats>>);

impl Counts {
    pub fn lock(&self) -> MutexGuard<'_, Stats> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub(crate) struct Shared {
    pub app: Arc<App>,
    /// Films as parsed, to fork for each open.
    pub shelf: Shelf,
    /// Films being parsed ahead right now.
    pub warming: Mutex<HashSet<Place>>,
    pub window: pace::Window,
    /// The counts of connections that have ended.
    pub ended: Mutex<Stats>,
    /// Open connections, to cut them off and to show what's playing.
    pub conns: Mutex<HashMap<u64, Conn>>,
    pub next: AtomicU64,
    pub stop: AtomicBool,
    pub log: bool,
}

/// One open `core://` connection: whose, which film, since when.
pub(crate) struct Conn {
    pub device: Option<String>,
    /// The film's file, or what was asked for while that isn't known.
    pub film: String,
    pub sock: TcpStream,
    pub counts: Counts,
}

/// A film being streamed right now (`Handle::playing`).
#[derive(Clone, Debug, PartialEq)]
pub struct Playing {
    /// The paired device's id; `None` for the token or this computer.
    pub device: Option<String>,
    /// A library film's path inside the library, `/`-separated; a cloud film's v2 file id.
    pub rel: String,
    /// Unix seconds the stream opened.
    pub since: i64,
    /// The bytes come from the cloud.
    pub cloud: bool,
    /// A name a person can read (a title, or the file's name).
    pub label: String,
    /// Where the viewer is (ms), when the stream knows.
    pub pos_ms: Option<i64>,
}

impl Shared {
    fn ended(&self) -> MutexGuard<'_, Stats> {
        self.ended.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Every connection's counts together, ended or not.
    pub fn stats(&self) -> Stats {
        let conns = self.conns();
        let mut all = self.ended().clone();
        conns.values().for_each(|c| all.add(&c.counts.lock()));
        all
    }

    /// Takes a connection that has ended off the list. Its counts stay. Returns its film.
    pub fn connection_ended(&self, id: u64) -> String {
        let mut conns = self.conns();
        let Some(conn) = conns.remove(&id) else {
            return String::new();
        };
        self.ended().add(&conn.counts.lock());
        conn.film
    }
    pub fn conns(&self) -> MutexGuard<'_, HashMap<u64, Conn>> {
        self.conns.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub struct Server {
    listener: TcpListener,
    router: Router,
    shared: Arc<Shared>,
}

/// A running server: its address, stats, and a way to stop it.
#[derive(Clone)]
pub struct Handle {
    addr: SocketAddr,
    shared: Arc<Shared>,
}

impl Server {
    pub fn bind(addr: impl ToSocketAddrs, cfg: Config) -> std::io::Result<Server> {
        let root = cfg.root.canonicalize()?;
        if !root.is_dir() {
            return Err(std::io::Error::other(format!(
                "{} is not a folder",
                root.display()
            )));
        }
        let listener = TcpListener::bind(addr)?;
        let devices = cfg
            .devices
            .or_else(|| cfg.state.as_ref().map(|s| s.join("devices.json")));
        let auth = Auth::new(cfg.token, devices, cfg.open);
        let state = cfg.state.as_deref();
        let other_address = |a: Option<String>| a.filter(|a| !a.trim().is_empty());
        let ai = web::key_from(cfg.deepseek_key, state, "deepseek.key")
            .map(|key| Arc::new(Ai::new(key, other_address(cfg.deepseek_url))));
        let store = cfg.cache.streamer(state);
        let activity = ActivityGate::with_cooldown(cfg.activity_cooldown);
        let mut app = App::new(&cfg.root, cfg.state.clone(), auth, cfg.name);
        let key = web::key_from(cfg.tmdb_key, state, "tmdb.key");
        let tmdb = state.zip(key).map(|(state, key)| {
            let tmdb = tmdb::Tmdb::new(state, key, app.library.clone());
            Arc::new(match (cfg.tmdb_api_base, cfg.tmdb_img_base) {
                (Some(api), Some(img)) => tmdb.with_bases(api, img),
                _ => tmdb,
            })
        });
        app.tmdb = tmdb.clone();
        let torbox = web::key_from(cfg.torbox_key, state, "torbox.key").map(|key| {
            let account = Account::new(key, other_address(cfg.torbox_api_base));
            let (tmdb, ai) = (tmdb.clone(), ai.clone());
            let (store, activity) = (store.clone(), activity.clone());
            let preferences = app.choosing.preferences.clone();
            Arc::new(TorBox::new(
                account,
                state,
                tmdb,
                ai,
                preferences,
                store,
                activity,
            ))
        });
        app.choosing.index = Index::new(other_address(cfg.torrentio_base));
        app.activity = activity;
        app.tailnet_admin = cfg.tailnet_admin;
        if let Some(address) = other_address(cfg.releases_url) {
            app.updates = Arc::new(system::Updates::new(address));
        }
        if let (Some(torbox), Some(store)) = (&torbox, &store) {
            let keeper = Keeper::new(torbox.clone(), store.clone());
            app.jobs.keep_with(keeper);
        }
        (app.torbox, app.ai, app.cache) = (torbox, ai, store);
        let app = Arc::new(app);
        Ok(Server {
            listener,
            router: cfg.router,
            shared: Arc::new(Shared {
                app,
                shelf: Shelf::new(cfg.cache_films),
                warming: Mutex::default(),
                window: cfg.window.sane(),
                ended: Mutex::default(),
                conns: Mutex::default(),
                next: AtomicU64::new(0),
                stop: AtomicBool::new(false),
                log: false,
            }),
        })
    }

    /// Logs each connection to stderr (the command-line server does).
    pub fn logging(mut self) -> Server {
        if let Some(s) = Arc::get_mut(&mut self.shared) {
            s.log = true;
        }
        self
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr().expect("a bound listener")
    }

    pub fn handle(&self) -> Handle {
        Handle {
            addr: self.local_addr(),
            shared: self.shared.clone(),
        }
    }

    /// Serves until `Handle::shutdown`.
    pub fn run(self) {
        saver(Arc::downgrade(&self.shared));
        if let Some(streamer) = self.shared.app.cache.clone() {
            let server = Arc::downgrade(&self.shared);
            let over = move || {
                let server = server.upgrade();
                server.is_none_or(|s| s.stop.load(Ordering::Acquire))
            };
            streaming::router::watch(self.router.clone(), streamer, over);
        }
        for s in self.listener.incoming() {
            if self.shared.stop.load(Ordering::Acquire) {
                break;
            }
            let Ok(s) = s else { continue };
            if self.shared.conns().len() >= MAX_CORE_CONNS {
                let _ = s.shutdown(Shutdown::Both);
                continue;
            }
            let shared = self.shared.clone();
            let _ = std::thread::Builder::new()
                .name("core-engine-conn".into())
                .spawn(move || connection(shared, s));
        }
    }

    /// Serves on a thread of its own.
    pub fn spawn(self) -> Handle {
        let h = self.handle();
        std::thread::Builder::new()
            .name("core-engine-accept".into())
            .spawn(move || self.run())
            .expect("a thread");
        h
    }
}

impl Handle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The `core://` address of a file under the root (`path` relative, `/`-separated).
    pub fn url(&self, path: &str) -> String {
        let mut out = format!("core://{}/", self.addr);
        for b in path.trim_start_matches('/').bytes() {
            if b.is_ascii_alphanumeric() || b"/-_.~()".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    pub fn stats(&self) -> Stats {
        self.shared.stats()
    }

    /// Connections open now.
    pub fn open_connections(&self) -> usize {
        self.shared.conns().len()
    }

    /// Films parsed and ready to fork.
    pub fn cached_films(&self) -> usize {
        self.shared.shelf.len()
    }

    /// The library, progress and keys this server shares with its HTTP API.
    pub fn app(&self) -> &Arc<App> {
        &self.shared.app
    }

    /// Parses the film `what` names (its id, or a path inside the library) now, so the
    /// player's open of it finds it ready: for a title the player is about to start (its page
    /// is open, or it's next in a series).
    pub fn warm(&self, what: &str) -> Result<()> {
        self.shared.warm(&self.shared.app.place(what)?)
    }

    /// `warm` on a thread of its own, once at a time per film; returns at once. Two TorBox
    /// films at most at a time: each costs a header and an index read over the internet.
    pub fn make_ready(&self, what: &str) {
        let Ok(place) = self.shared.app.place(what) else {
            return;
        };
        {
            let mut w = self.shared.warming();
            let from_torbox = w.iter().filter(|p| p.is_torbox()).count();
            if place.is_torbox() && from_torbox >= 2 || !w.insert(place.clone()) {
                return;
            }
        }
        let (shared, film) = (self.shared.clone(), place.clone());
        let spawned = std::thread::Builder::new()
            .name("core-engine-warm".into())
            .spawn(move || {
                if let Err(e) = shared.warm(&film) {
                    if shared.log {
                        eprintln!("core-engine: warming {film:?}: {e}");
                    }
                }
                shared.warming().remove(&film);
            });
        if spawned.is_err() {
            self.shared.warming().remove(&place);
        }
    }

    /// Films being parsed ahead right now.
    pub fn warming(&self) -> usize {
        self.shared.warming().len()
    }

    /// Whether `what`'s film is parsed and ready.
    pub fn is_warm(&self, what: &str) -> bool {
        self.manifest(what).is_some()
    }

    /// The details of `what`'s film, when it's parsed already (nothing is read for it).
    pub fn manifest(&self, what: &str) -> Option<Arc<Manifest>> {
        let key = Key::of(&self.shared.app.place(what).ok()?).ok()?;
        self.shared.shelf.manifest(&key)
    }

    /// Cuts every open connection, as a network outage would.
    pub fn drop_connections(&self) {
        for c in self.shared.conns().values() {
            let _ = c.sock.shutdown(Shutdown::Both);
        }
    }

    /// Cuts any active `core://` connections belonging to `device_id` (on revoke).
    pub fn disconnect_device(&self, device_id: &str) {
        for c in self.shared.conns().values() {
            if c.device.as_deref() == Some(device_id) {
                let _ = c.sock.shutdown(Shutdown::Both);
            }
        }
    }

    /// Films streaming now, local and cloud, over `core://` and HTTP: one per device and
    /// film (a player may hold a few connections to the same film), oldest first. Read from
    /// the playback gate every stream registers with.
    pub fn playing(&self) -> Vec<Playing> {
        let now = unix_now();
        let mut out: Vec<Playing> = self
            .shared
            .app
            .activity
            .active_sessions()
            .into_iter()
            .filter(|s| !s.file_key.is_empty())
            .map(|s| Playing {
                device: s.device,
                rel: s.file_key,
                since: now - s.started_at.elapsed().as_secs() as i64,
                cloud: s.cloud,
                label: s.label,
                pos_ms: s.play_pos_ms,
            })
            .collect();
        out.sort_by(|a, b| a.since.cmp(&b.since).then_with(|| a.rel.cmp(&b.rel)));
        out
    }

    /// Stops accepting and cuts every connection; progress not saved yet is saved.
    pub fn shutdown(&self) {
        let stopped = self.shared.stop.swap(true, Ordering::AcqRel);
        self.drop_connections();
        if stopped {
            return; // Its port may be somebody else's by now.
        }
        // Wake the accept loop.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }
}

impl Shared {
    pub fn film_is(&self, conn: u64, name: String) {
        if let Some(c) = self.conns().get_mut(&conn) {
            c.film = name;
        }
    }

    fn warming(&self) -> MutexGuard<'_, HashSet<Place>> {
        self.warming.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn warm(&self, place: &Place) -> Result<()> {
        let key = Key::of(place)?;
        if self.shelf.has(&key) {
            return Ok(());
        }
        // Only a look: a TorBox film's header and index land on this disk for Play, and
        // nothing after them.
        let bytes = self.app.open(place, Who::Looking)?;
        let parsed = self.shelf.take(key, bytes.src.clone());
        bytes.src.cancel();
        parsed.map(|_| ())
    }
}

/// Brings the TorBox account into the v2 library now and then, while the server is there.
/// (Watch progress is written straight to the v2 library; the v1 files are never saved.)
fn saver(shared: Weak<Shared>) {
    let _ = std::thread::Builder::new()
        .name("core-engine-save".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let Some(s) = shared.upgrade() else { return };
            if s.stop.load(Ordering::Acquire) {
                return;
            }
            s.app.journal.plays.checkpoint();
            s.app.sync_torbox_if_due();
        });
}
