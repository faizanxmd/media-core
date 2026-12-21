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
pub(crate) mod fetch;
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
mod session;
pub mod system;
pub mod telemetry;
pub mod thumbs;
pub mod thumbs_capture;
pub mod thumbs_v2;
pub mod tmdb;
pub mod torbox;
mod transform;
pub mod watch;

pub use app::{App, CacheSettings};
pub use auth::same_secret;

use auth::Auth;
use coreplayer::io::ReadTier;
use coreplayer::media::TrackId;
use coreplayer::stream::proto;
use coreplayer::{Error, Result};
use media::{Cache, Remote};
use std::collections::{HashMap, HashSet};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

/// How long a new connection may take to say hello and name its file.
pub(crate) const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Small packets (sound, subtitles) are gathered up to this before going to the socket.
pub(crate) const WRITE_BUFFER: usize = 64 << 10;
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

impl Stats {
    pub(crate) fn merge_delta(&mut self, mut d: Stats) {
        self.bytes_out += d.bytes_out;
        self.packets_out += d.packets_out;
        self.window_waits += d.window_waits;
        self.seeks += d.seeks;
        self.scrubs += d.scrubs;
        self.thinned += d.thinned;
        self.thinned_bytes += d.thinned_bytes;
        self.transforms += d.transforms;
        self.dovi_rpus += d.dovi_rpus;
        self.dovi_el_dropped += d.dovi_el_dropped;
        self.pcm_decoders += d.pcm_decoders;
        self.pcm_packets += d.pcm_packets;
        self.max_in_flight = self.max_in_flight.max(d.max_in_flight);
        for (t, (p, b)) in d.by_track.drain() {
            let e = self.by_track.entry(t).or_default();
            e.0 += p;
            e.1 += b;
        }
    }
}

pub(crate) struct Shared {
    pub(crate) root: PathBuf,
    pub(crate) app: Arc<App>,
    pub(crate) cache: Cache,
    pub(crate) remote: Remote,
    warming: Mutex<HashSet<PathBuf>>,
    pub(crate) window: flow::Window,
    stats: Mutex<Stats>,
    conns: Mutex<HashMap<u64, Conn>>,
    pub(crate) next: AtomicU64,
    stop: AtomicBool,
    pub(crate) log: bool,
}

/// One open `core://` connection: whose, which film, since when.
pub(crate) struct Conn {
    pub(crate) device: Option<String>,
    pub(crate) asked: String,
    pub(crate) film: Option<PathBuf>,
    pub(crate) sock: TcpStream,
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
    pub(crate) fn stats(&self) -> MutexGuard<'_, Stats> {
        self.stats.lock().unwrap_or_else(|p| p.into_inner())
    }
    pub(crate) fn conns(&self) -> MutexGuard<'_, HashMap<u64, Conn>> {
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
                .spawn(move || session::connection(shared, s));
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
    pub(crate) fn target(&self, what: &str) -> Result<Target> {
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
pub(crate) enum Target {
    Local(PathBuf),
    /// TorBox's `(torrent id, file id)`.
    Cloud(u64, u64),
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

#[cfg(test)]
mod tests {
    use super::*;
    use coreplayer::stream::proto::ServerMsg;
    use coreplayer::Us;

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
            let (msg, detail) = session::seek_response(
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
