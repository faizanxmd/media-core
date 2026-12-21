//! core-engine: Media Core's packet streaming server (`core://`, protocol in
//! `coreplayer::stream::proto`).
//!
//! It opens library files with Core Player's own demuxers and sends the player only the
//! packets of the tracks it plays, in order, each stamped with the seek it belongs to. Per
//! connection, one thread reads the player's requests and another sends: a seek is seen
//! between any two packets, so it never waits behind the rest of a stream.
//!
//! Only a small window of packets is ever in flight (`flow`): the player acknowledges what it
//! receives, and the server sends ahead of that by about the path's bandwidth-delay product,
//! so a seek never queues behind megabytes of stale packets in TCP's buffers.
//!
//! Films stay warm in a small cache (`media::Cache`): a parsed film is forked for each new
//! connection, so opening one again reads nothing from disk, and `Handle::warm` parses a film
//! ahead of the player asking for it.
//! A player may ask for a track changed as it is sent (`ClientMsg::Transform`): Dolby
//! Vision 7 as 8.1 (`coreplayer::codec::dovi`, done here packet by packet), or sound it
//! can't play decoded to PCM by an `ffmpeg` child (`audio_decode`).
//! Sound tracks in files beside a film (`Film.mc.en.stereo.m4a`) are offered as more tracks
//! of the film and merged into its stream in time order.

//!
//! Phase 2 makes it the whole player server in one process: the library's catalog
//! (`catalog`), watch progress (`watch`), the home-network gate and device keys (`auth`), the
//! apps' HTTP API (`http`, `api`) and UDP discovery (`discover`). A `core://` address names an
//! item by its id (`core://host:8791/<id>`), or a file by its path inside the library; opening
//! an item's page over HTTP parses its file ahead (`Handle::prewarm`), so Play finds it ready.

/// This build's version: the release's, or the crate's for a local build.
pub const VERSION: &str = match option_env!("CORE_ENGINE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

pub mod activity;
pub mod api;
pub mod app;
pub mod aria2;
pub mod audio_decode;
pub mod auth;
pub mod catalog;
pub mod diag;
pub mod discover;
pub mod events;
pub mod flow;
pub mod hash;
pub mod http;
pub mod ingest;
pub mod json;
pub mod library;
pub mod markers;
pub mod media;
pub mod mediainfo;
pub mod names;
pub mod pair;
pub mod probe;
pub mod profiles;
pub mod releases;
pub mod shadow;
pub mod system;
pub mod telemetry;
pub mod thumbs;
pub mod thumbs_capture;
pub mod thumbs_v2;
pub mod tmdb;
pub mod torbox;
pub mod watch;

pub use app::{App, CacheSettings};
pub use auth::same_secret;

use activity::{PlaybackGuard, StreamKind};
use audio_decode::{PcmDecoder, Wake};
use auth::{home_addr, Auth};
use coreplayer::codec::dovi::P7ToP81;
use coreplayer::codec::{nal, RefCheck, Transform};
use coreplayer::io::{CachedFile, ReadTier, Source};
use coreplayer::media::{Packet, Track, TrackId};
use coreplayer::stream::proto::{self, ClientMsg, ErrCode, ServerMsg};
use coreplayer::{Error, Result, Us};
use media::{Cache, Media, Remote, Warmth};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

/// How long a new connection may take to say hello and name its file.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Small packets (sound, subtitles) are gathered up to this before going to the socket; a
/// picture is usually bigger and goes straight through. Whatever is gathered goes out before
/// the sender waits for anything.
const WRITE_BUFFER: usize = 64 << 10;
/// Cap on simultaneous `core://` streaming connections.
const MAX_CORE_CONNS: usize = 64;

#[derive(Clone, Debug)]
pub struct Config {
    /// The library: every path a player asks for is inside it.
    pub root: PathBuf,
    /// A secret a player may send as `Bearer <token>`.
    pub token: Option<String>,
    /// The state folder: `watch.json`, and what the Go engine saved about the library
    /// (`mediainfo.json`, `tmdb/`). Without one, progress lives in memory.
    pub state: Option<PathBuf>,
    /// The paired devices' keys (default: `devices.json` in the state folder).
    pub devices: Option<PathBuf>,
    /// Loopback may come in without a key (development and tests).
    pub open: bool,
    /// The server's name, as the apps list it.
    pub name: String,
    /// Films whose manifest is kept warm.
    pub cache_films: usize,
    /// Opened copies of each film kept ready for the next connection.
    pub idle_per_film: usize,
    /// Bounds on how much each connection keeps in flight.
    pub window: flow::Window,
    /// Optional TMDB API key (v3 key or v4 Bearer token). Falls back to `<state>/tmdb.key`.
    pub tmdb_key: Option<String>,
    /// Optional TMDB base URL overrides (for offline tests).
    pub tmdb_api_base: Option<String>,
    pub tmdb_img_base: Option<String>,
    /// Optional TorBox API key. Falls back to `<state>/torbox.key`.
    pub torbox_key: Option<String>,
    /// Optional DeepSeek API key, for reading written release preferences. Falls back to `<state>/deepseek.key`.
    pub deepseek_key: Option<String>,
    /// Optional `aria2c` JSON-RPC endpoint and secret (e.g. `http://127.0.0.1:6800/jsonrpc`).
    pub aria2_url: Option<String>,
    pub aria2_secret: Option<String>,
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
            idle_per_film: 2,
            window: flow::Window::default(),
            tmdb_key: None,
            tmdb_api_base: None,
            tmdb_img_base: None,
            torbox_key: None,
            deepseek_key: None,
            aria2_url: None,
            aria2_secret: None,
            releases_url: None,
            tailnet_admin: false,
            torbox_api_base: None,
            torrentio_base: None,
            deepseek_url: None,
            activity_cooldown: Duration::ZERO,
            cache: CacheSettings::default(),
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
    pub opens_hot: u64,
    /// Opens served by forking a film already parsed (no disk reads for its header).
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

struct Shared {
    /// The library, resolved (every file served is inside it).
    root: PathBuf,
    app: Arc<App>,
    cache: Cache,
    /// TorBox films as parsed, to fork for each open.
    remote: Remote,
    /// Films being parsed ahead right now.
    warming: Mutex<HashSet<PathBuf>>,
    window: flow::Window,
    stats: Mutex<Stats>,
    /// Open connections, to cut them off and to show what's playing.
    conns: Mutex<HashMap<u64, Conn>>,
    next: AtomicU64,
    stop: AtomicBool,
    log: bool,
}

/// One open `core://` connection: whose, which film, since when.
struct Conn {
    device: Option<String>,
    /// What the player asked for, and the film it turned out to be.
    asked: String,
    film: Option<PathBuf>,
    sock: TcpStream,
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
    fn stats(&self) -> MutexGuard<'_, Stats> {
        self.stats.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn conns(&self) -> MutexGuard<'_, HashMap<u64, Conn>> {
        self.conns.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub struct Server {
    listener: TcpListener,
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
        let tmdb = cfg.state.as_ref().and_then(|st| {
            let key = cfg
                .tmdb_key
                .filter(|k| !k.trim().is_empty())
                .or_else(|| tmdb::Tmdb::load_key(st))?;
            let mut t = tmdb::Tmdb::new(st, key);
            if let (Some(api), Some(img)) = (cfg.tmdb_api_base, cfg.tmdb_img_base) {
                t = t.with_bases(api, img);
            }
            Some(Arc::new(t))
        });
        let aria = cfg
            .aria2_url
            .filter(|u| !u.trim().is_empty())
            .map(|u| aria2::Aria2::new(u, cfg.aria2_secret.unwrap_or_default()))
            .or_else(|| {
                cfg.state
                    .as_ref()
                    .and_then(|s| aria2::Aria2::from_conf(&s.join("aria2.conf")))
            });
        let torbox = torbox::TorBox::load_with_upstreams(
            cfg.torbox_key,
            cfg.state.as_deref(),
            cfg.torbox_api_base,
            cfg.torrentio_base,
            cfg.deepseek_url,
        );
        if let Some(ref tb) = torbox {
            if let Some(ref t) = tmdb {
                tb.attach_tmdb(Arc::clone(t));
            }
            tb.attach_deepseek(cfg.deepseek_key, cfg.state.as_deref());
        }
        let cache = cfg.cache.manager(cfg.state.as_deref());
        let mut app = App::new(&cfg.root, cfg.state, auth, cfg.name, tmdb, aria, torbox)
            .with_activity_cooldown(cfg.activity_cooldown)
            .with_cache(cache);
        if let Some(u) = cfg.releases_url.filter(|u| !u.trim().is_empty()) {
            app.updates = Arc::new(system::Updates::new(u));
        }
        app.tailnet_admin = cfg.tailnet_admin;
        if let Some(tb) = &app.torbox {
            tb.attach_playback(app.activity.clone(), app.cache.clone());
        }
        let app = Arc::new(app);
        Ok(Server {
            listener,
            shared: Arc::new(Shared {
                root,
                app,
                cache: Cache::new(cfg.cache_films, cfg.idle_per_film),
                remote: Remote::new(cfg.cache_films),
                warming: Mutex::default(),
                window: cfg.window.sane(),
                stats: Mutex::default(),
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
        self.shared.stats().clone()
    }

    /// Connections open now.
    pub fn open_connections(&self) -> usize {
        self.shared.conns().len()
    }

    /// Films in the warm cache.
    pub fn cached_films(&self) -> usize {
        self.shared.cache.len()
    }

    /// Evicts cached films whose files were deleted or replaced on disk so their open file
    /// descriptors are released.
    pub fn prune_cache(&self) -> usize {
        self.shared.cache.prune_missing()
    }

    /// The catalog, progress and keys this server shares with its HTTP API.
    pub fn app(&self) -> &Arc<App> {
        &self.shared.app
    }

    /// Parses an item's film (`what`: its id, or a path inside the library) now, so the
    /// player's open of it finds it ready: for a title the player is about to start (its page
    /// is open, or it's next in a series).
    pub fn warm(&self, what: &str) -> Result<()> {
        let film = self.shared.film(what)?;
        self.shared.cache.warm(&film)
    }

    /// `warm` on a thread of its own, once at a time per film; returns at once.
    pub fn prewarm(&self, what: &str) {
        if let Ok(Target::Cloud(tid, fid)) = self.shared.target(what) {
            return self.prewarm_remote(tid, fid);
        }
        let Ok(film) = self.shared.film(what) else {
            return;
        };
        if !self.shared.warming().insert(film.clone()) {
            return;
        }
        let shared = self.shared.clone();
        let spawned = std::thread::Builder::new()
            .name("core-engine-warm".into())
            .spawn({
                let film = film.clone();
                move || {
                    if let Err(e) = shared.cache.warm(&film) {
                        if shared.log {
                            eprintln!("core-engine: warming {}: {e}", film.display());
                        }
                    }
                    shared.warming().remove(&film);
                }
            });
        if spawned.is_err() {
            self.shared.warming().remove(&film);
        }
    }

    /// A TorBox film parsed ahead, over a connection of its own closed once done: two at
    /// most at a time, each costing a header and an index read over the internet.
    fn prewarm_remote(&self, tid: u64, fid: u64) {
        let Some(tb) = self.shared.app.torbox.clone() else {
            return;
        };
        let key = torbox::stream_key(tid, fid);
        let mark = PathBuf::from(&key);
        {
            let mut w = self.shared.warming();
            let remote_now = w.iter().filter(|p| p.starts_with("torbox")).count();
            if self.shared.remote.has(&key) || remote_now >= 2 || !w.insert(mark.clone()) {
                return;
            }
        }
        let shared = self.shared.clone();
        let spawned = std::thread::Builder::new()
            .name("core-engine-warm".into())
            .spawn({
                let mark = mark.clone();
                move || {
                    // Through the cache at the lowest tier: the header and index land on
                    // disk for Play, and nothing reads on ahead.
                    let cache = shared.app.cache.clone();
                    match tb.open_cached_or_direct_source(
                        cache.as_ref(),
                        tid,
                        fid,
                        ReadTier::ProbeOrThumb,
                    ) {
                        Ok((src, _cf, _)) => {
                            if let Err(e) = shared.remote.take(&key, src.clone()) {
                                if shared.log {
                                    eprintln!("core-engine: warming {key}: {e}");
                                }
                            }
                            src.cancel();
                        }
                        Err(e) if shared.log => eprintln!("core-engine: warming {key}: {e}"),
                        Err(_) => {}
                    }
                    shared.warming().remove(&mark);
                }
            });
        if spawned.is_err() {
            self.shared.warming().remove(&mark);
        }
    }

    /// Films being parsed ahead right now.
    pub fn warming(&self) -> usize {
        self.shared.warming().len()
    }

    /// Whether `what`'s film is parsed and cached.
    pub fn is_warm(&self, what: &str) -> bool {
        self.shared
            .film(what)
            .is_ok_and(|f| self.shared.cache.has(&f))
    }

    /// The details of `what`'s film, when it's cached (nothing is read for it).
    pub fn manifest(&self, what: &str) -> Option<Arc<media::Manifest>> {
        let film = self.shared.film(what).ok()?;
        self.shared.cache.manifest(&film)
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
        self.shared.stop.store(true, Ordering::Release);
        self.drop_connections();
        // Wake the accept loop.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }
}

impl Shared {
    fn warming(&self) -> MutexGuard<'_, HashSet<PathBuf>> {
        self.warming.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What `what` names: a TorBox file (`torbox/<torrent>/<file>`, `tb_<torrent>_<file>`,
    /// or a v2 `cloud_…` id with no library copy), or a library film (`film`). A `cloud_…` id
    /// of a file that also has a library copy plays the copy.
    fn target(&self, what: &str) -> Result<Target> {
        if let Some((tid, fid)) = torbox::parse_stream_path(what) {
            return Ok(Target::Cloud(tid, fid));
        }
        let id = what.trim_start_matches('/');
        if id.starts_with("cloud_") {
            let refuse = || Error::Refused("no such file".into());
            let r = self
                .app
                .library
                .resolve_v1_id(id)
                .ok()
                .flatten()
                .ok_or_else(refuse)?;
            let avail = || r.locations.iter().filter(|l| l.available);
            if let Some(rel) = avail()
                .filter(|l| l.kind == library::StorageKind::LocalPermanent)
                .find_map(|l| l.rel_path.clone())
            {
                return resolve(&self.root, &rel).map(Target::Local);
            }
            return avail()
                .filter(|l| l.kind == library::StorageKind::TorBoxRemote)
                .find_map(|l| Some((l.torbox_torrent_id?, l.torbox_file_id?)))
                .map(|(t, f)| Target::Cloud(t as u64, f as u64))
                .ok_or_else(refuse);
        }
        self.film(what).map(Target::Local)
    }

    /// The file `what` names: an item id from the catalog, or a path inside the library.
    fn film(&self, what: &str) -> Result<PathBuf> {
        let id = what.trim_start_matches('/');
        if app::is_item_id(id) {
            if let Some(f) = self.app.file_of(id) {
                return f
                    .canonicalize()
                    .ok()
                    .filter(|r| r.starts_with(&self.root) && r.is_file())
                    .ok_or_else(|| Error::Refused("no such file".into()));
            }
        }
        resolve(&self.root, what)
    }
}

/// Where a `core://` OPEN's film is.
enum Target {
    Local(PathBuf),
    /// TorBox's `(torrent id, file id)`.
    Cloud(u64, u64),
}

/// A stream's registration with the playback gate, and where its viewer is: kept up to date
/// from the packets sent, and passed to the cloud cache so it keeps the window around them.
struct Tracker {
    guard: PlaybackGuard,
    activity: activity::ActivityGate,
    /// The key the stream registered under (a cloud file's v2 file id).
    key: String,
    cached: Option<Arc<CachedFile>>,
    // First packet at the prepared start, before the sender reads ahead.
    start_offset: Option<u64>,
    last: Option<Instant>,
    /// Picked keyframes for the scrub strip, kept as they pass (cloud files).
    thumbs: Option<thumbs_capture::Session>,
    /// This connection's own measure of the film's byte rate, for the cache's read-ahead.
    film: coreplayer::io::FilmRateMeter,
    /// The one track `film` is fed (`Media::film_rate_track`): None measures nothing.
    film_track: Option<TrackId>,
}

/// How often a stream tells the gate (and the cache) where its viewer is.
const TRACK_EVERY: Duration = Duration::from_millis(500);

impl Tracker {
    fn packet(&mut self, p: &Packet) {
        if let Some(t) = &mut self.thumbs {
            t.packet(p);
        }
        if let Some(cf) = self
            .cached
            .as_ref()
            .filter(|_| self.film_track == Some(p.track))
        {
            // Bytes over media time, from this viewer's packets alone.
            if let Some(rate) = self.film.packet(p.track, p.pos, p.pts.0, Instant::now()) {
                cf.note_film_rate(rate);
            }
        }
        if self.last.is_some_and(|t| t.elapsed() < TRACK_EVERY) {
            return;
        }
        self.start_offset.get_or_insert(p.pos);
        self.last = Some(Instant::now());
        self.guard
            .update_position(Some(p.pts.0 / 1000), Some(p.pos));
        if let Some(cf) = &self.cached {
            // The earliest viewer of this file anchors what the cache keeps.
            let at = self
                .activity
                .min_play_offset_for_file(&self.key)
                .unwrap_or(p.pos);
            cf.set_play_pos(at);
        }
    }

    /// The film's byte rate is timed on `track` from now on (a new selection).
    fn time_film_on(&mut self, track: Option<TrackId>) {
        if track != self.film_track {
            self.film_track = track;
            self.film.reset();
        }
    }

    /// After a seek the next packet is reported at once.
    fn seeked(&mut self) {
        if let Some(t) = &mut self.thumbs {
            t.seeked();
        }
        self.film.reset();
        self.start_offset = None;
        self.last = None;
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// What this server takes beyond the first protocol version: exact seeks and Dolby Vision
/// 8.1 always, decoding sound when ffmpeg is there.
pub fn features() -> u32 {
    let mut f = proto::FEATURE_SEEK_EXACT
        | proto::FEATURE_DV_P81
        | proto::FEATURE_REREAD
        | proto::FEATURE_PREWARM_IDLE
        | proto::FEATURE_SCRUB_HINT;
    if audio_decode::available() {
        f |= proto::FEATURE_AUDIO_PCM | proto::FEATURE_PCM_CHANNELS;
    }
    f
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
            s.app.diag.checkpoint();
            s.app.sync_torbox_if_due();
        });
}

/// The file `asked` names under `root`, refusing anything that would leave it: `..`, an
/// absolute path, or a link pointing outside.
pub fn resolve(root: &Path, asked: &str) -> Result<PathBuf> {
    let refuse = || Error::Refused("no such file".into());
    if asked.contains('\0') || asked.contains('\\') {
        return Err(refuse());
    }
    let mut p = root.to_path_buf();
    for c in Path::new(asked.trim_start_matches('/')).components() {
        match c {
            Component::Normal(n) => p.push(n),
            Component::CurDir => {}
            _ => return Err(refuse()),
        }
    }
    let real = p.canonicalize().map_err(|_| refuse())?;
    if !real.starts_with(root) || !real.is_file() {
        return Err(refuse());
    }
    Ok(real)
}

/// What a seek request asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    Seek,
    Scrub,
    /// A seek whose pictures before the target nothing refers to may be left out.
    Exact,
}

/// Leaving out, after an exact seek, the pictures before its target that nothing refers to:
/// the player decodes them only to throw them away. Keyframes, reference pictures, sound and
/// subtitles all go, so the picture at the target comes out the same.
struct Thin {
    track: TrackId,
    check: RefCheck,
    /// NAL length size of the track's packets (0: start codes).
    length_size: usize,
    until: Us,
}

impl Thin {
    /// For an exact seek to `until` on `media` as it is selected now; None when its picture
    /// can't be thinned (no picture, or a codec whose pictures can't be told apart).
    fn new(media: &Media, until: Us) -> Option<Thin> {
        let track = media.video_track()?;
        let t = media.manifest.info.track(track)?;
        let (check, length_size) = RefCheck::for_track(t)?;
        Some(Thin {
            track,
            check,
            length_size,
            until,
        })
    }

    /// Whether `p` is left out. `done` turns true once nothing more can be: a packet decoded
    /// at or after the target (every later one shows at or after it too).
    fn skips(&self, p: &Packet, done: &mut bool) -> bool {
        if p.track != self.track {
            return false;
        }
        if p.dts.unwrap_or(p.pts) >= self.until || p.pts >= self.until + Us::from_secs(5) {
            *done = true;
            return false;
        }
        !p.key && p.pts < self.until && self.check.droppable_packet(&p.data, self.length_size)
    }
}

/// After a REREAD: only these tracks are sent until the read position passes `after`.
struct Reread {
    only: Vec<TrackId>,
    after: u64,
}

impl Reread {
    /// Whether `p` (as read from the film, before any change) is left out; `done` turns true
    /// at the first packet past `after`, from which everything selected goes again.
    fn skips(&self, p: &Packet, done: &mut bool) -> bool {
        if p.pos > self.after {
            *done = true;
            return false;
        }
        !self.only.contains(&p.track)
    }
}

/// What the request reader hands the sender.
#[derive(Default)]
struct Requests {
    prewarm_idle: bool,
    /// Only the latest seek or scrub matters.
    seek: Option<(u64, Us, Ask)>,
    /// What the latest seek re-reads, when it was a REREAD.
    reread: Option<Reread>,
    select: Option<Vec<TrackId>>,
    /// The player's latest ACK, and when it came in.
    ack: Option<(u64, Instant)>,
    /// Tracks to change from now on, in the order asked.
    transforms: Vec<(TrackId, Transform)>,
    /// A sound decoder has PCM ready.
    pcm_ready: bool,
    closed: bool,
    /// Where scrubs and hints settle is fetched ahead into the cache (a cached film only).
    /// The request reader drives it; the sender never waits for it.
    ahead: Option<media::ScrubAhead>,
}

impl Requests {
    fn asked(&self) -> bool {
        self.prewarm_idle
            || self.seek.is_some()
            || self.select.is_some()
            || !self.transforms.is_empty()
            || self.pcm_ready
            || self.closed
    }
}

struct Inbox {
    m: Mutex<Requests>,
    cv: Condvar,
}

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, Requests> {
        self.m.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn connection(shared: Arc<Shared>, sock: TcpStream) {
    let id = shared.next.fetch_add(1, Ordering::Relaxed);
    if let Ok(c) = sock.try_clone() {
        shared.conns().insert(
            id,
            Conn {
                device: None,
                asked: String::new(),
                film: None,
                sock: c,
            },
        );
    }
    shared.stats().connections += 1;
    let peer = sock.peer_addr().ok();
    let res = serve(&shared, id, &sock);
    shared
        .app
        .diag
        .engine_closed(id, res.as_ref().map(|_| ()).map_err(|e| e.to_string()));
    if shared.log {
        match &res {
            Ok(()) => eprintln!("core-engine: {peer:?} done"),
            Err(e) => eprintln!("core-engine: {peer:?} {e}"),
        }
    }
    let gone = shared.conns().remove(&id);
    if let Err(e) = &res {
        // A player that left, or a stranger refused at the door, isn't a problem worth listing.
        let worth = !matches!(e, Error::Io(_) | Error::Cancelled | Error::Eof)
            && !e.to_string().contains("not allowed")
            && !e.to_string().contains("not a core-stream client");
        if worth {
            let what = gone
                .map(|c| match c.film {
                    Some(f) => f.to_string_lossy().into_owned(),
                    // Apps ask by item id: name the title's file instead.
                    None => shared
                        .app
                        .catalog()
                        .get(c.asked.trim_start_matches('/'))
                        .map_or(c.asked, |it| it.rel.clone()),
                })
                .and_then(|p| {
                    let name = p.rsplit('/').next().unwrap_or("").to_string();
                    (!name.is_empty()).then_some(name)
                })
                .unwrap_or_else(|| "A stream".into());
            shared.app.events.add("stream", format!("{what}: {e}"));
        }
    }
    let _ = sock.shutdown(Shutdown::Both);
}

fn serve(shared: &Arc<Shared>, conn_id: u64, sock: &TcpStream) -> Result<()> {
    sock.set_nodelay(true)?;
    sock.set_read_timeout(Some(HELLO_TIMEOUT))?;
    let mut r = BufReader::new(sock.try_clone()?);
    let mut w = BufWriter::with_capacity(WRITE_BUFFER, sock.try_clone()?);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != proto::MAGIC {
        return Err(Error::malformed("not a core-stream client"));
    }
    w.write_all(proto::MAGIC)?;
    let (path, auth, attempt) = match proto::read_client(&mut r)? {
        ClientMsg::Open {
            path,
            auth,
            attempt,
        } => (path, auth, attempt),
        _ => return Err(Error::malformed("expected OPEN")),
    };
    if let Some(entry) = shared.conns().get_mut(&conn_id) {
        entry.asked = path.clone();
    }
    let asked_at = Instant::now();
    shared.app.diag.engine_open_attempt(
        conn_id,
        None,
        &path,
        (!attempt.is_empty()).then_some(attempt),
    );
    let refuse = |w: &mut BufWriter<TcpStream>, e: Error| -> Result<()> {
        shared.stats().refused += 1;
        proto::write_server(
            w,
            &ServerMsg::Error {
                gen: 0,
                code: ErrCode::from_error(&e),
                message: e.to_string(),
            },
        )?;
        w.flush()?;
        Err(e)
    };
    let peer = sock.peer_addr()?.ip();
    if !home_addr(peer) {
        return refuse(&mut w, Error::Refused("not allowed".into()));
    }
    let Some(who) = shared.app.auth.check(&auth, peer) else {
        return refuse(&mut w, Error::Refused("not allowed".into()));
    };
    let device = match who {
        auth::Who::Device(d) => Some(d.id),
        _ => None,
    };
    if let Some(entry) = shared.conns().get_mut(&conn_id) {
        entry.device = device.clone();
    }
    shared.app.diag.engine_device(conn_id, device.clone());
    let target = match shared.target(&path) {
        Ok(t) => t,
        Err(e) => return refuse(&mut w, e),
    };
    let app = &shared.app;
    // A stream counts as playing while loading or playing, except at a ready prewarm boundary.
    let (mut media, remote_src, mut tracker, cache_note, mut start) = match target {
        Target::Cloud(tid, fid) => {
            let Some(tb) = app.torbox.as_ref() else {
                return refuse(&mut w, Error::Refused("TorBox is not configured".into()));
            };
            let known = app.library.cloud_file(tid, fid).ok().flatten();
            let (key, label) = match &known {
                Some(f) => (f.file_id.clone(), f.label.clone()),
                None => {
                    let name = tb
                        .file_identity(tid, fid)
                        .map(|(_, _, n)| n)
                        .unwrap_or_default();
                    (torbox::stream_key(tid, fid), name)
                }
            };
            let guard = app
                .activity
                .register(StreamKind::CloudCore, key.clone(), label, device);
            let source_at = Instant::now();
            let (src, cf, cache_key) = match tb.open_cached_or_direct_source(
                app.cache.as_ref(),
                tid,
                fid,
                ReadTier::Playback,
            ) {
                Ok(s) => s,
                Err(e) => return refuse(&mut w, e),
            };
            let mut start = diag::Start {
                kind: "cloud_core",
                session: guard.session_id(),
                media_bytes: Some(guard.media_bytes()),
                cached: Some(cf.is_some()),
                upstream: diag::Upstream::of(&src),
                cache_before: cf.as_ref().map(|c| c.coverage()),
                ..Default::default()
            };
            let note = match (&known, &cf, cache_key) {
                (Some(f), Some(cf), Some(ck)) => Some((f.file_id.clone(), ck, cf.clone())),
                _ => None,
            };
            let tracker = Tracker {
                guard,
                activity: app.activity.clone(),
                key,
                cached: cf,
                start_offset: None,
                last: None,
                thumbs: None,
                film: Default::default(),
                film_track: None,
            };
            match shared
                .remote
                .take(&torbox::stream_key(tid, fid), src.clone())
            {
                Ok((m, warmth)) => {
                    match warmth {
                        Warmth::Forked => shared.stats().opens_forked += 1,
                        _ => shared.stats().opens_cold += 1,
                    }
                    start.warmth = warmth.name();
                    start.source_ms = Some(source_at.elapsed().as_millis() as u64);
                    // The keyframes playback reads also make the scrub strip.
                    let thumbs = note.as_ref().and_then(|(file_id, _, _)| {
                        let man = &m.manifest;
                        let len = src.len().unwrap_or(0);
                        app.thumb_capture
                            .session(file_id, &man.info, &man.keyframes, len)
                    });
                    let tracker = Tracker { thumbs, ..tracker };
                    (m, Some(src), tracker, note, start)
                }
                Err(e) => {
                    src.cancel();
                    return refuse(&mut w, e);
                }
            }
        }
        Target::Local(film) => {
            if let Some(entry) = shared.conns().get_mut(&conn_id) {
                entry.film = Some(film.clone());
            }
            let rel = film
                .strip_prefix(&shared.root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let label = rel.rsplit('/').next().unwrap_or("").to_string();
            let guard = app
                .activity
                .register(StreamKind::LocalCore, rel.clone(), label, device);
            let (media, warmth) = match shared.cache.take(&film) {
                Ok(m) => m,
                Err(e) => return refuse(&mut w, e),
            };
            match warmth {
                Warmth::Hot => shared.stats().opens_hot += 1,
                Warmth::Forked => shared.stats().opens_forked += 1,
                Warmth::Cold => shared.stats().opens_cold += 1,
            }
            let start = diag::Start {
                kind: "local_core",
                session: guard.session_id(),
                media_bytes: Some(guard.media_bytes()),
                warmth: warmth.name(),
                ..Default::default()
            };
            let tracker = Tracker {
                guard,
                activity: app.activity.clone(),
                key: rel,
                cached: None,
                start_offset: None,
                last: None,
                thumbs: None,
                film: Default::default(),
                film_track: None,
            };
            (media, None, tracker, None, start)
        }
    };
    let manifest = media.manifest.clone();
    let n = proto::write_server(
        &mut w,
        &ServerMsg::Manifest {
            info: manifest.info.clone(),
            keyframes: manifest.keyframes.clone(),
            features: features(),
        },
    )?;
    w.flush()?;
    shared.stats().bytes_out += n as u64 + 4;
    start.open_ms = asked_at.elapsed().as_millis() as u64;
    shared.app.diag.engine_started(conn_id, start);
    sock.set_read_timeout(None)?;

    // A cached film warms where scrubbing settles, in the background at prefetch priority.
    let ahead = tracker.cached.clone().map(|cf| {
        let app = shared.app.clone();
        let len = cf.coverage().total_bytes;
        let gone = cf.clone();
        media::ScrubAhead::new(
            manifest.clone(),
            len,
            move |to, landing| {
                cf.prefetch_landing(&landing.ranges);
                app.diag
                    .engine_event(conn_id, "scrub_ahead", landing.detail(to));
            },
            move || gone.cancel_landing(),
        )
    });
    let inbox = Arc::new(Inbox {
        m: Mutex::new(Requests {
            ahead,
            ..Requests::default()
        }),
        cv: Condvar::new(),
    });
    let reader = {
        let inbox = inbox.clone();
        let remote_for_req = remote_src.clone();
        std::thread::Builder::new()
            .name("core-engine-requests".into())
            .spawn(move || requests(r, &inbox, remote_for_req))
            .map_err(Error::Io)?
    };
    let res = send(
        shared,
        conn_id,
        &mut w,
        &mut media,
        &inbox,
        &mut tracker,
        remote_src.as_ref(),
    );
    // Any sound decoders went with `send`: their children are reaped by now.
    // The request reader ends with the socket.
    if let Some(src) = &remote_src {
        shared.app.diag.engine_upstream(conn_id, src.stats());
        src.cancel();
    }
    // What the cache now holds of the film, for `/api/v2/title` and diagnostics.
    if let Some((file_id, cache_key, cf)) = cache_note {
        let cov = cf.coverage();
        shared.app.diag.engine_cache_after(conn_id, cov);
        let held = cov.cached_bytes as i64;
        let _ = app.library.upsert_sparse_cache(&file_id, &cache_key, held);
    } else if let Some(cf) = &tracker.cached {
        shared.app.diag.engine_cache_after(conn_id, cf.coverage());
    }
    let _ = sock.shutdown(Shutdown::Both);
    let _ = reader.join();
    // `send` fails only on the socket (the player left mid-write); the film itself is fine.
    // A film that can't go back to its start is dropped by `give_back`.
    if remote_src.is_none() {
        shared.cache.give_back(media);
    }
    res
}

/// Reads the player's requests until it closes or the connection breaks.
fn requests(mut r: BufReader<TcpStream>, inbox: &Inbox, remote: Option<Source>) {
    loop {
        let msg = proto::read_client(&mut r);
        let mut interrupt_remote = false;
        let mut cancel_remote = false;
        {
            let mut q = inbox.lock();
            match msg {
                Ok(ClientMsg::Seek { gen, to }) => {
                    q.seek = Some((gen, to, Ask::Seek));
                    q.reread = None;
                    if let Some(a) = &q.ahead {
                        a.cancel();
                    }
                    interrupt_remote = true;
                }
                Ok(ClientMsg::Scrub { gen, to }) => {
                    q.seek = Some((gen, to, Ask::Scrub));
                    q.reread = None;
                    if let Some(a) = &q.ahead {
                        a.hint(to);
                    }
                    interrupt_remote = true;
                }
                Ok(ClientMsg::SeekExact { gen, to }) => {
                    q.seek = Some((gen, to, Ask::Exact));
                    q.reread = None;
                    if let Some(a) = &q.ahead {
                        a.cancel();
                    }
                    interrupt_remote = true;
                }
                // Advice only: no answer, no generation, the stream untouched.
                Ok(ClientMsg::ScrubHint { to }) => {
                    if let Some(a) = &q.ahead {
                        a.hint(to);
                    }
                    continue;
                }
                Ok(ClientMsg::Reread {
                    gen,
                    to,
                    only,
                    after,
                }) => {
                    q.seek = Some((gen, to, Ask::Seek));
                    q.reread = Some(Reread { only, after });
                    if let Some(a) = &q.ahead {
                        a.cancel();
                    }
                    interrupt_remote = true;
                }
                Ok(ClientMsg::PrewarmIdle(idle)) => q.prewarm_idle = idle,
                Ok(ClientMsg::Select { tracks }) => q.select = Some(tracks),
                Ok(ClientMsg::Transform { track, kind }) => q.transforms.push((track, kind)),
                Ok(ClientMsg::Ack { received }) => {
                    let newer = q.ack.is_none_or(|(r, _)| received > r);
                    if newer {
                        q.ack = Some((received, Instant::now()));
                    }
                }
                Ok(ClientMsg::Open { .. }) | Ok(ClientMsg::Close) | Err(_) => {
                    q.closed = true;
                    q.ahead = None;
                    cancel_remote = true;
                }
            }
        }
        if cancel_remote {
            if let Some(ref src) = remote {
                coreplayer::io::ByteSource::cancel(src.as_ref());
            }
            inbox.cv.notify_all();
            return;
        }
        if interrupt_remote {
            if let Some(ref src) = remote {
                coreplayer::io::ByteSource::interrupt(src.as_ref());
            }
        }
        inbox.cv.notify_all();
    }
}

/// Streams packets, looking at the inbox between every two, and only while the window has
/// room (`flow`).
fn send(
    shared: &Shared,
    conn_id: u64,
    w: &mut BufWriter<TcpStream>,
    media: &mut Media,
    inbox: &Arc<Inbox>,
    tracker: &mut Tracker,
    remote_src: Option<&Source>,
) -> Result<()> {
    let mut gen = 0u64;
    tracker.time_film_on(media.film_rate_track());
    let mut changes = Changes::new({
        let inbox = Arc::downgrade(inbox);
        Arc::new(move || {
            if let Some(inbox) = inbox.upgrade() {
                inbox.lock().pcm_ready = true;
                inbox.cv.notify_all();
            }
        })
    });
    // This session's media payload bytes, for `/api/v2/cache`: one relaxed add a packet.
    let media_bytes = tracker.guard.media_bytes();
    let mut streaming = false;
    // After an exact seek: the pictures still to leave out.
    let mut thin: Option<Thin> = None;
    // After a REREAD: the tracks sent until it has caught up.
    let mut reread: Option<Reread> = None;
    // The furthest file position read in the current stream: a REREAD carries it on past
    // there, the player having kept everything up to it.
    let mut read_upto = 0u64;
    let mut flow = flow::Flow::new(shared.window, Instant::now());
    // Counted locally, added to the shared stats now and then.
    let mut local = Stats::default();
    let flush_stats = |local: &mut Stats| {
        shared
            .app
            .diag
            .engine_progress(conn_id, local.seeks, local.scrubs);
        let mut s = shared.stats();
        s.bytes_out += local.bytes_out;
        s.packets_out += local.packets_out;
        s.window_waits += local.window_waits;
        s.seeks += local.seeks;
        s.scrubs += local.scrubs;
        s.thinned += local.thinned;
        s.thinned_bytes += local.thinned_bytes;
        s.transforms += local.transforms;
        s.dovi_rpus += local.dovi_rpus;
        s.dovi_el_dropped += local.dovi_el_dropped;
        s.pcm_decoders += local.pcm_decoders;
        s.pcm_packets += local.pcm_packets;
        s.max_in_flight = s.max_in_flight.max(local.max_in_flight);
        for (t, (p, b)) in local.by_track.drain() {
            let e = s.by_track.entry(t).or_default();
            e.0 += p;
            e.1 += b;
        }
        local.bytes_out = 0;
        local.packets_out = 0;
        local.window_waits = 0;
        local.seeks = 0;
        local.scrubs = 0;
        local.thinned = 0;
        local.thinned_bytes = 0;
        local.transforms = 0;
        local.dovi_rpus = 0;
        local.dovi_el_dropped = 0;
        local.pcm_decoders = 0;
        local.pcm_packets = 0;
    };
    let res = (|| -> Result<()> {
        loop {
            let (seek, select, transforms, pcm_ready, rereads) = {
                let mut q = inbox.lock();
                if let Some((n, at)) = q.ack.take() {
                    flow.ack(n, at);
                }
                let blocked = streaming && !flow.open();
                if !q.asked() && (!streaming || blocked) {
                    // Nothing to send, or no room: what is gathered goes out (the player
                    // can't acknowledge bytes still here), then wait for a request or an ACK.
                    drop(q);
                    w.flush()?;
                    if blocked {
                        local.window_waits += 1;
                    }
                    flush_stats(&mut local);
                    q = inbox.lock();
                    while !q.asked() && (!blocked || q.ack.is_none()) {
                        q = inbox.cv.wait(q).unwrap_or_else(|p| p.into_inner());
                    }
                    if !q.asked() {
                        continue; // an ACK: room again, perhaps
                    }
                }
                if q.closed {
                    drop(q);
                    w.flush()?;
                    return Ok(());
                }
                if q.prewarm_idle {
                    // Flush before releasing the playback gate. Keep the demuxer,
                    // transforms and flow window intact, including any pending ACK.
                    drop(q);
                    w.flush()?;
                    flush_stats(&mut local);
                    q = inbox.lock();
                    if q.prewarm_idle && !q.closed {
                        if let Some(src) = remote_src {
                            src.yield_read_ahead();
                        }
                        if let (Some(cf), Some(offset)) = (&tracker.cached, tracker.start_offset) {
                            // This is a cache hint only. Never infer watch progress from sent bytes.
                            cf.set_resume_pos(Some(offset));
                        }
                        tracker.guard.prewarm_idle(true);
                        shared
                            .app
                            .diag
                            .engine_event(conn_id, "prewarm_idle", String::new());
                        while q.prewarm_idle && !q.closed {
                            q = inbox.cv.wait(q).unwrap_or_else(|p| p.into_inner());
                        }
                        if !q.closed {
                            tracker.guard.prewarm_idle(false);
                            shared.app.diag.engine_event(
                                conn_id,
                                "prewarm_takeover",
                                String::new(),
                            );
                            tracker.last = None;
                        }
                    }
                    continue;
                }
                let pcm_ready = std::mem::take(&mut q.pcm_ready);
                (
                    q.seek.take(),
                    q.select.take(),
                    std::mem::take(&mut q.transforms),
                    pcm_ready,
                    q.reread.take(),
                )
            };
            for (track, kind) in transforms {
                match changes.add(media, track, kind) {
                    Ok(()) => local.transforms += 1,
                    Err(e) => error(w, gen, &e, &mut local, &mut flow)?,
                }
            }
            if let Some(tracks) = select {
                media.select(&tracks);
                tracker.time_film_on(media.film_rate_track());
                changes.keep_only(&tracks);
            }
            if seek.is_some() {
                tracker.seeked();
                thin = None;
                // A REREAD re-reads at least to where this stream got (the player keeps what
                // it was sent of it, in flight too).
                reread = rereads.map(|mut r| {
                    r.after = r.after.max(read_upto);
                    r
                });
                read_upto = reread.as_ref().map_or(0, |r| r.after);
                // What the decoders still hold belongs before the seek.
                changes.restart();
            }
            if pcm_ready && streaming && seek.is_none() {
                // Sound decoded since: it goes now, whatever the window says (it is what
                // was read within it, coming out a little later).
                for p in changes.ready(&mut local) {
                    put(w, gen, &p, &mut flow, &mut local, &media_bytes)?;
                }
            }
            if let Some((g, to, Ask::Scrub)) = seek {
                gen = g;
                local.scrubs += 1;
                // The answer and its one picture go at once, whatever the window says, and
                // then nothing: the player is still dragging, or will seek when it lets go.
                streaming = false;
                let before_stats = remote_src.map(|s| s.stats());
                let t0 = Instant::now();
                match media.scrub(to) {
                    Ok((kf, frame)) => {
                        let wait_ms = t0.elapsed().as_millis() as u64;
                        let (msg, detail) = seek_response(
                            gen,
                            to,
                            kf,
                            wait_ms,
                            before_stats,
                            remote_src.map(|s| s.stats()),
                            tracker.cached.as_ref().map(|cf| cf.coverage()),
                        );
                        shared.app.diag.engine_event(conn_id, "scrub", detail);
                        let mut n = proto::write_server(w, &msg)? as u64;
                        match frame {
                            Some(mut p) => {
                                changes.video(&mut p, &mut local);
                                let m = proto::write_packet(w, gen, &p)? as u64;
                                media_bytes.fetch_add(p.data.len() as u64, Ordering::Relaxed);
                                local.packets_out += 1;
                                let e = local.by_track.entry(p.track).or_default();
                                e.0 += 1;
                                e.1 += m;
                                n += m;
                            }
                            None => n += proto::write_server(w, &ServerMsg::Eof { gen })? as u64,
                        }
                        w.flush()?;
                        flow.sent_bytes(n, Instant::now());
                        local.max_in_flight = local.max_in_flight.max(flow.in_flight());
                        local.bytes_out += n;
                    }
                    Err(e) => error(w, gen, &e, &mut local, &mut flow)?,
                }
                flush_stats(&mut local);
                continue;
            }
            if let Some((g, to, ask)) = seek {
                gen = g;
                local.seeks += 1;
                let before_stats = remote_src.map(|s| s.stats());
                let t0 = Instant::now();
                match media.seek(to) {
                    Ok(kf) => {
                        let wait_ms = t0.elapsed().as_millis() as u64;
                        let (msg, detail) = seek_response(
                            gen,
                            to,
                            kf,
                            wait_ms,
                            before_stats,
                            remote_src.map(|s| s.stats()),
                            tracker.cached.as_ref().map(|cf| cf.coverage()),
                        );
                        shared.app.diag.engine_event(conn_id, "seek", detail);
                        if ask == Ask::Exact && to > kf {
                            thin = Thin::new(media, to);
                        }
                        // The answer never waits for the window, and goes out at once.
                        let n = proto::write_server(w, &msg)? as u64;
                        w.flush()?;
                        flow.sent_bytes(n, Instant::now());
                        local.bytes_out += n;
                        streaming = true;
                    }
                    Err(Error::Cancelled) => {
                        let q = inbox.lock();
                        if q.seek.is_some() || q.closed {
                            continue;
                        }
                        drop(q);
                        error(w, gen, &Error::Cancelled, &mut local, &mut flow)?;
                        streaming = false;
                    }
                    Err(e) => {
                        error(w, gen, &e, &mut local, &mut flow)?;
                        streaming = false;
                    }
                }
                // Seeks are rare: counted where everyone sees them at once.
                flush_stats(&mut local);
                continue;
            }
            if !streaming || !flow.open() {
                continue;
            }
            match media.read() {
                Ok(p) => {
                    read_upto = read_upto.max(p.pos);
                    tracker.packet(&p);
                    if let Some(r) = &reread {
                        let mut done = false;
                        let skip = r.skips(&p, &mut done);
                        if done {
                            reread = None;
                        }
                        if skip {
                            continue;
                        }
                    }
                    if let Some(t) = &thin {
                        let mut done = false;
                        let skip = t.skips(&p, &mut done);
                        if done {
                            thin = None;
                        }
                        if skip {
                            local.thinned += 1;
                            local.thinned_bytes += p.data.len() as u64;
                            continue;
                        }
                    }
                    for p in changes.pass(p, &mut local) {
                        put(w, gen, &p, &mut flow, &mut local, &media_bytes)?;
                    }
                    if local.packets_out >= 256 {
                        flush_stats(&mut local);
                    }
                }
                Err(Error::Eof) => {
                    // The decoders' last sound first.
                    for p in changes.finish(&mut local) {
                        put(w, gen, &p, &mut flow, &mut local, &media_bytes)?;
                    }
                    let n = proto::write_server(w, &ServerMsg::Eof { gen })? as u64;
                    flow.sent_bytes(n, Instant::now());
                    local.bytes_out += n;
                    streaming = false;
                }
                Err(Error::Cancelled) => {
                    let q = inbox.lock();
                    if q.seek.is_some() || q.closed {
                        continue;
                    }
                    drop(q);
                    error(w, gen, &Error::Cancelled, &mut local, &mut flow)?;
                    streaming = false;
                }
                Err(e) => {
                    error(w, gen, &e, &mut local, &mut flow)?;
                    streaming = false;
                }
            }
        }
    })();
    flush_stats(&mut local);
    res
}

/// Give diagnostics and the player the same per-reader cache result. Shared
/// upstream traffic from another viewer cannot turn a hit into a miss.
fn seek_response(
    gen: u64,
    to: Us,
    kf: Us,
    wait_ms: u64,
    before: Option<coreplayer::io::SourceStats>,
    after: Option<coreplayer::io::SourceStats>,
    cached: Option<coreplayer::io::CacheCoverage>,
) -> (ServerMsg, String) {
    let cache_miss = cached.is_some()
        && before
            .zip(after)
            .is_some_and(|(b, a)| a.cache_misses > b.cache_misses);
    let mut s = format!("to_ms={} kf_ms={} wait_ms={wait_ms}", to.ms(), kf.ms());
    if let (Some(b), Some(a)) = (before, after) {
        let disk_b = a.disk_bytes.saturating_sub(b.disk_bytes);
        let mem_b = a.mem_bytes.saturating_sub(b.mem_bytes);
        let net_b = a.net_bytes.saturating_sub(b.net_bytes);
        let cache = if cached.is_none() {
            "direct"
        } else {
            // A concurrent prefetch can move the shared byte counters even on a hit.
            match (a.cache_hits > b.cache_hits, cache_miss) {
                (true, false) => "hit",
                (false, true) => "miss",
                (true, true) => "partial",
                (false, false) => "unknown",
            }
        };
        s += &format!(" cache={cache} disk_b={disk_b} mem_b={mem_b} net_b={net_b}");
    } else {
        s += " cache=local";
    }
    if let Some(cov) = cached {
        s += &format!(" cov={}/{}", cov.cached_bytes, cov.total_bytes);
    }
    (
        ServerMsg::SeekOk {
            gen,
            keyframe: kf,
            cache_miss,
        },
        s,
    )
}

/// Writes one packet and counts it.
fn put(
    w: &mut BufWriter<TcpStream>,
    gen: u64,
    p: &Packet,
    flow: &mut flow::Flow,
    local: &mut Stats,
    media_bytes: &AtomicU64,
) -> Result<()> {
    let n = proto::write_packet(w, gen, p)? as u64;
    media_bytes.fetch_add(p.data.len() as u64, Ordering::Relaxed);
    flow.sent_bytes(n, Instant::now());
    local.max_in_flight = local.max_in_flight.max(flow.in_flight());
    local.bytes_out += n;
    local.packets_out += 1;
    let e = local.by_track.entry(p.track).or_default();
    e.0 += 1;
    e.1 += n;
    Ok(())
}

/// The tracks one connection sends changed, and what changes them.
struct Changes {
    /// Video tracks sent as Dolby Vision 8.1, each with its converter.
    dovi: HashMap<TrackId, P7ToP81>,
    /// Sound tracks sent as PCM, with the most channels each may have; their decoders, made
    /// at the first packet after each seek.
    pcm: HashMap<TrackId, (Track, u16)>,
    decoders: HashMap<TrackId, PcmDecoder>,
    /// Decoders that failed since the last seek: that sound is left out until the next.
    broken: HashSet<TrackId>,
    wake: Wake,
}

/// How long the end of a film waits for a decoder's last sound.
const PCM_DRAIN: Duration = Duration::from_secs(5);

impl Changes {
    fn new(wake: Wake) -> Changes {
        Changes {
            dovi: HashMap::new(),
            pcm: HashMap::new(),
            decoders: HashMap::new(),
            broken: HashSet::new(),
            wake,
        }
    }

    fn add(&mut self, media: &Media, track: TrackId, kind: Transform) -> Result<()> {
        let t = media
            .manifest
            .info
            .track(track)
            .filter(|t| kind.applies(t))
            .ok_or_else(|| Error::unsupported(format!("can't change track {track} so")))?;
        match kind {
            Transform::DoviP81 => {
                // Annex B when the track has no hvcC to say otherwise.
                let len = nal::parse_hvcc(&t.private).map_or(0, |h| h.length_size);
                self.dovi.entry(track).or_insert_with(|| P7ToP81::new(len));
            }
            Transform::AudioPcm | Transform::AudioPcmMax(_) => {
                if !audio_decode::available() {
                    return Err(Error::unsupported("no ffmpeg to decode sound with"));
                }
                let max = kind.max_channels().unwrap_or(8);
                self.pcm.insert(track, (t.clone(), max));
            }
        }
        Ok(())
    }

    /// After a seek: the decoders start again from the next packet.
    fn restart(&mut self) {
        self.decoders.clear();
        self.broken.clear();
    }

    /// Only these tracks are sent now: other decoders go.
    fn keep_only(&mut self, tracks: &[TrackId]) {
        self.decoders.retain(|t, _| tracks.contains(t));
    }

    fn video(&mut self, p: &mut Packet, local: &mut Stats) {
        if let Some(f) = self.dovi.get_mut(&p.track) {
            let (c, e) = (f.converted, f.el_dropped);
            f.convert(&mut p.data);
            local.dovi_rpus += f.converted - c;
            local.dovi_el_dropped += f.el_dropped - e;
        }
    }

    /// What goes out for packet `p`: itself, changed or not, or for a decoded track the PCM
    /// made so far.
    fn pass(&mut self, mut p: Packet, local: &mut Stats) -> Vec<Packet> {
        let Some((t, max)) = self.pcm.get(&p.track) else {
            self.video(&mut p, local);
            return vec![p];
        };
        if self.broken.contains(&p.track) {
            return Vec::new();
        }
        if !self.decoders.contains_key(&p.track) {
            match PcmDecoder::start(t, *max, p.pts, self.wake.clone()) {
                Ok(d) => {
                    local.pcm_decoders += 1;
                    self.decoders.insert(p.track, d);
                }
                Err(_) => {
                    self.broken.insert(p.track);
                    return Vec::new();
                }
            }
        }
        let d = self.decoders.get_mut(&p.track).expect("just made");
        if d.feed(&p).is_err() {
            let id = p.track;
            self.decoders.remove(&id);
            self.broken.insert(id);
            return Vec::new();
        }
        let out = d.take();
        local.pcm_packets += out.len() as u64;
        out
    }

    /// PCM every decoder has ready.
    fn ready(&mut self, local: &mut Stats) -> Vec<Packet> {
        let mut out = Vec::new();
        for d in self.decoders.values_mut() {
            out.extend(d.take());
        }
        local.pcm_packets += out.len() as u64;
        out
    }

    /// The end of the film: the rest of every decoder's sound, then they go.
    fn finish(&mut self, local: &mut Stats) -> Vec<Packet> {
        let mut out = Vec::new();
        for (_, mut d) in self.decoders.drain() {
            out.extend(d.finish(PCM_DRAIN));
        }
        out.sort_by_key(|p| p.pts);
        local.pcm_packets += out.len() as u64;
        out
    }
}

fn error(
    w: &mut BufWriter<TcpStream>,
    gen: u64,
    e: &Error,
    local: &mut Stats,
    flow: &mut flow::Flow,
) -> Result<()> {
    let n = proto::write_server(
        w,
        &ServerMsg::Error {
            gen,
            code: ErrCode::from_error(e),
            message: e.to_string(),
        },
    )? as u64;
    w.flush()?;
    flow.sent_bytes(n, Instant::now());
    local.bytes_out += n;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    mod film_rate {
        use super::*;
        use coreplayer::io::{CacheConfig, CacheKey, CacheManager};
        use coreplayer::media::Kind;

        const MB: u64 = 1 << 20;

        fn clip() -> Media {
            let p = format!("{}/../core/tests/data/clip.mkv", env!("CARGO_MANIFEST_DIR"));
            let src: Source = Arc::new(coreplayer::io::FileSource::open(&p).unwrap());
            Remote::new(1).take("torbox/9/9", src).unwrap().0
        }

        /// A stream's tracker as `open` makes it for a cloud film: a real gate's guard and a
        /// real cache file (never read from here).
        fn tracker(name: &str) -> (Tracker, Arc<CachedFile>, CacheManager) {
            let dir = std::env::temp_dir().join(format!(
                "core-engine-film-rate-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let mut cfg = CacheConfig::new(&dir);
            cfg.min_free_bytes = 0;
            let mgr = CacheManager::new(cfg);
            let cf = mgr
                .open(CacheKey::new(name, 4096 * MB), "http://127.0.0.1:9/film")
                .unwrap();
            let gate = activity::ActivityGate::new();
            let guard = gate.register(StreamKind::CloudCore, name, name, None);
            let t = Tracker {
                guard,
                activity: gate,
                key: name.into(),
                cached: Some(cf.clone()),
                start_offset: None,
                last: None,
                thumbs: None,
                film: Default::default(),
                film_track: None,
            };
            (t, cf, mgr)
        }

        fn packet(track: TrackId, t_us: i64, pos: u64) -> Packet {
            Packet {
                track,
                pts: Us(t_us),
                dts: None,
                duration: None,
                key: false,
                data: vec![0; 16],
                pos,
            }
        }

        /// `rate` bytes per second of film, from `from_us` for `secs`: each of `tracks` every
        /// 40 ms, at the bytes the film has reached by then.
        fn play(t: &mut Tracker, tracks: &[TrackId], rate: u64, from_us: i64, secs: i64) {
            let mut at = 0;
            while at < secs * 1_000_000 {
                let pos = rate * (at as u64) / 1_000_000;
                for (i, &tr) in tracks.iter().enumerate() {
                    t.packet(&packet(tr, from_us + at, pos + i as u64 * 100));
                }
                at += 40_000;
            }
        }

        #[test]
        fn a_subtitle_first_does_not_keep_the_picture_from_measuring() {
            let mut media = clip();
            let info = media.manifest.info.clone();
            let video = info.of_kind(Kind::Video).next().unwrap().id;
            let audio = info.of_kind(Kind::Audio).next().unwrap().id;
            let sub = info.of_kind(Kind::Subtitle).next().unwrap().id;
            media.select(&[video, audio, sub]);
            let (mut t, cf, _mgr) = tracker("subfirst");
            t.time_film_on(media.film_rate_track());
            // The first packet out is a subtitle, then the film plays on.
            t.packet(&packet(sub, 0, 0));
            play(&mut t, &[audio, video], 2 * MB, 0, 30);
            let got = cf.film_rate();
            assert!(got.abs_diff(2 * MB) <= 2 * MB / 50, "{got}");
            // Subtitles alone measure nothing.
            let (mut t, cf, _mgr) = tracker("subonly");
            media.select(&[sub]);
            t.time_film_on(media.film_rate_track());
            play(&mut t, &[sub], 2 * MB, 0, 30);
            assert_eq!(cf.film_rate(), 0);
        }

        #[test]
        fn sound_alone_is_measured_on_the_sound() {
            let mut media = clip();
            let info = media.manifest.info.clone();
            let audio = info.of_kind(Kind::Audio).next().unwrap().id;
            let sub = info.of_kind(Kind::Subtitle).next().unwrap().id;
            let (mut t, cf, _mgr) = tracker("audioonly");
            t.time_film_on(media.film_rate_track());
            // The picture is switched off mid-stream: the sound times it from then on.
            media.select(&[sub, audio]);
            t.time_film_on(media.film_rate_track());
            t.packet(&packet(sub, 0, 0));
            play(&mut t, &[audio], MB / 4, 0, 30);
            let got = cf.film_rate();
            assert!(got.abs_diff(MB / 4) <= MB / 200, "{got}");
        }

        #[test]
        fn each_connection_measures_alone_and_a_seek_restarts() {
            let media = clip();
            let video = media.film_rate_track().unwrap();
            let (mut a, cf, _mgr) = tracker("twoviewers");
            let mut b = Tracker {
                guard: a
                    .activity
                    .register(StreamKind::CloudCore, "twoviewers", "b", None),
                activity: a.activity.clone(),
                key: "twoviewers".into(),
                cached: Some(cf.clone()),
                start_offset: None,
                last: None,
                thumbs: None,
                film: Default::default(),
                film_track: None,
            };
            a.time_film_on(Some(video));
            b.time_film_on(Some(video));
            // Two viewers far apart, packets alternating, plus seeks on one of them.
            let mut at = 0i64;
            while at < 40_000_000 {
                let pos = 3 * MB * (at as u64) / 1_000_000;
                a.packet(&packet(video, at, pos));
                b.packet(&packet(video, 3_000_000_000 + at, 2000 * MB + pos));
                if at % 10_000_000 == 0 {
                    b.seeked();
                }
                at += 40_000;
            }
            let got = cf.film_rate();
            assert!(got.abs_diff(3 * MB) <= 3 * MB / 50, "{got}");
        }
    }

    #[test]
    fn only_this_readers_misses_raise_the_landing_reserve() {
        use coreplayer::io::SourceStats;
        let before = SourceStats {
            cache_misses: 2,
            ..Default::default()
        };
        for (hits, misses, label, expected) in [
            (0, 2, "unknown", false),
            (1, 2, "hit", false),
            (0, 3, "miss", true),
            (1, 3, "partial", true),
        ] {
            let after = SourceStats {
                cache_hits: hits,
                cache_misses: misses,
                net_bytes: 1 << 20,
                ..before
            };
            let (msg, detail) = seek_response(
                1,
                Us::ZERO,
                Us::ZERO,
                20,
                Some(before),
                Some(after),
                Some(Default::default()),
            );
            assert!(matches!(msg, ServerMsg::SeekOk { cache_miss, .. } if cache_miss == expected));
            assert!(detail.contains(&format!("cache={label} ")), "{detail}");
        }
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let dir = std::env::temp_dir().join(format!("core-engine-resolve-{}", std::process::id()));
        let root = dir.join("lib");
        std::fs::create_dir_all(root.join("Movies")).unwrap();
        std::fs::write(root.join("Movies/a.mkv"), b"x").unwrap();
        std::fs::write(dir.join("secret.txt"), b"x").unwrap();
        let root = root.canonicalize().unwrap();
        assert!(resolve(&root, "Movies/a.mkv").is_ok());
        assert!(resolve(&root, "/Movies/./a.mkv").is_ok());
        for bad in [
            "../secret.txt",
            "Movies/../../secret.txt",
            "Movies",
            "Movies/missing.mkv",
            "Movies/a.mkv\0",
            "..\\secret.txt",
        ] {
            assert!(
                matches!(resolve(&root, bad), Err(Error::Refused(_))),
                "{bad:?}"
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("secret.txt"), root.join("link.mkv")).unwrap();
            assert!(resolve(&root, "link.mkv").is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
