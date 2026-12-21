//! TorBox cloud-torrent client: the account's files, links to stream them, and release search.
//!
//! API calls go through `curl` with `--config -` on stdin so API keys never appear in process
//! listings, matching `probe.rs` and `tmdb.rs`. Playing a file is Core Player's own network
//! reader (`coreplayer::io::HttpSource`) on the link TorBox hands out, renewed when it expires.

mod torrentio;
mod types;

use torrentio::{parse_quality, parse_torrentio_streams, res_rank, spot_ratio};
use types::{parse_api_json, parse_torrent};
pub use types::{
    parse_stream_path, stream_key, CreatedTorrent, EnrichedMeta, GrabResult, LibraryItem, Release,
    Torrent, TorrentFile,
};

use crate::catalog::write_atomic_private;
use crate::json::{self, Value};
use crate::names::guess_release;
use crate::tmdb::Tmdb;
use coreplayer::error::{Error as CpError, Result as CpResult};
use coreplayer::io::{
    CacheKey, CacheManager, CachedFile, HttpOptions, HttpSource, ReadTier, Renew, Source,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_BASE: &str = "https://api.torbox.app";
const TORRENTIO_BASE: &str = "https://torrentio.strem.fun";
const DEEPSEEK_CHAT_URL: &str = "https://api.deepseek.com/chat/completions";
const DEEPSEEK_MODEL: &str = "deepseek-flash";
const API_TIMEOUT_SECS: &str = "25";
/// How long one instruction may take to read before the manager falls back to basic matching.
const DEEPSEEK_TIMEOUT_SECS: &str = "20";
/// One stream's blocks: the size the engine's demuxers read in.
const STREAM_BLOCK: usize = 256 << 10;
/// Bytes one stream keeps in memory: read-ahead plus what was just played.
const STREAM_CACHE_BYTES: usize = 48 << 20;
/// How far one stream reads ahead once playing is under way.
const STREAM_READ_AHEAD: usize = 20 << 20;
const DL_URL_TTL: Duration = Duration::from_secs(20 * 60);
const LIST_CACHE_TTL: Duration = Duration::from_secs(30);
const MIN_LIBRARY_VIDEO_BYTES: u64 = 50 * 1024 * 1024; // skip tiny sample clips (< 50 MiB)

struct BackgroundReads {
    gate: crate::activity::ActivityGate,
    cache: Option<Arc<CacheManager>>,
}

type DiscoverCache = HashMap<(bool, String, i32, i32), (Vec<Release>, Instant)>;

pub struct TorBox {
    background: std::sync::OnceLock<BackgroundReads>,
    base: String,
    api_key: String,
    enrich_path: Option<PathBuf>,
    dl_cache: Mutex<HashMap<(u64, u64), (String, Instant)>>,
    list_cache: Mutex<Option<(Vec<Torrent>, Instant)>>,
    list_refreshing: AtomicBool,
    tmdb: Mutex<Option<Arc<Tmdb>>>,
    enrich_cache: Mutex<HashMap<String, EnrichedMeta>>,
    meta_inflight: Mutex<HashSet<String>>,
    probing_hashes: Mutex<HashSet<String>>,
    discover_cache: Mutex<DiscoverCache>,
    deepseek_key: Mutex<Option<String>>,
    torrentio_base: String,
    deepseek_url: String,
}

impl TorBox {
    pub(crate) fn attach_playback(
        &self,
        gate: crate::activity::ActivityGate,
        cache: Option<Arc<CacheManager>>,
    ) {
        let _ = self.background.set(BackgroundReads { gate, cache });
    }

    fn busy(&self) -> bool {
        self.background
            .get()
            .is_some_and(|b| b.gate.should_yield_background())
    }

    pub fn new(api_key: String) -> TorBox {
        TorBox::with_base(DEFAULT_BASE.to_string(), api_key)
    }

    pub fn with_base(base: String, api_key: String) -> TorBox {
        TorBox {
            background: Default::default(),
            base: base.trim_end_matches('/').to_string(),
            api_key,
            enrich_path: None,
            dl_cache: Mutex::new(HashMap::new()),
            list_cache: Mutex::new(None),
            list_refreshing: AtomicBool::new(false),
            tmdb: Mutex::new(None),
            enrich_cache: Mutex::new(HashMap::new()),
            meta_inflight: Mutex::new(HashSet::new()),
            probing_hashes: Mutex::new(HashSet::new()),
            discover_cache: Mutex::new(HashMap::new()),
            deepseek_key: Mutex::new(None),
            torrentio_base: TORRENTIO_BASE.to_string(),
            deepseek_url: DEEPSEEK_CHAT_URL.to_string(),
        }
    }

    pub fn attach_tmdb(&self, tmdb: Arc<Tmdb>) {
        *self.tmdb.lock().unwrap_or_else(|p| p.into_inner()) = Some(tmdb);
    }

    pub fn attach_deepseek(&self, key: Option<String>, state: Option<&Path>) {
        let resolved = key
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let p = state?.join("deepseek.key");
                std::fs::read_to_string(p)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .filter(|k| !has_control_char(k));
        *self.deepseek_key.lock().unwrap_or_else(|p| p.into_inner()) = resolved;
    }

    pub fn has_deepseek(&self) -> bool {
        self.deepseek_key
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// Returns persisted/cached TMDB metadata + real probed Media specs for a TorBox item,
    /// kicking a background enrichment job (DeepSeek English title cleanup + TMDB + MKV header
    /// probe) whenever either piece is missing.
    pub fn enrich_for(self: &Arc<TorBox>, it: &LibraryItem) -> EnrichedMeta {
        let cur = self
            .enrich_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&it.id)
            .cloned()
            .unwrap_or_default();
        if !self.busy()
            && (cur.media.is_none()
                || (cur.tmdb.is_none()
                    && self
                        .tmdb
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .is_some()))
        {
            self.ensure_enriched(
                &it.id,
                it.torrent_id,
                it.file_id,
                &it.title,
                &it.file_name,
                it.year,
                None,
            );
        }
        cur
    }

    pub fn is_probing(&self, hash: &str) -> bool {
        self.probing_hashes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&hash.to_ascii_lowercase())
    }

    /// Synchronously seeds `enrich_cache` with known TMDB metadata and any already-probed
    /// media info so `sync_torbox_library` immediately has poster, TMDB ID and specs.
    pub fn seed_enrich(
        &self,
        id: &str,
        title: &str,
        year: i32,
        tmdb_id: Option<i64>,
        media: Option<Value>,
    ) {
        let mut cur = self
            .enrich_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .cloned()
            .unwrap_or_default();
        let mut changed = false;
        if !title.is_empty() && cur.title.is_none() {
            cur.title = Some(title.to_string());
            changed = true;
        }
        if year > 0 && cur.year == 0 {
            cur.year = year;
            changed = true;
        }
        if cur.tmdb.is_none() {
            if let Some(tid) = tmdb_id.filter(|&n| n > 0) {
                let tmdb_opt = self.tmdb.lock().unwrap_or_else(|p| p.into_inner()).clone();
                if let Some(tmdb) = tmdb_opt {
                    if let Some(m) = tmdb.movie_meta_for(title, year, Some(tid)) {
                        let mt = m.s("title");
                        if !mt.is_empty() {
                            cur.title = Some(mt.to_string());
                        }
                        let my = m.n("year") as i32;
                        if my > 0 {
                            cur.year = my;
                        }
                        cur.tmdb = Some(m);
                        changed = true;
                    }
                }
            }
        }
        if cur.media.is_none() {
            if let Some(mut m) = media {
                m.remove("chapters");
                cur.media = Some(m);
                changed = true;
            }
        }
        if changed {
            self.enrich_cache
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(id.to_string(), cur);
            self.save_enrich_disk();
        }
    }

    /// Triggers background enrichment for a TorBox item:
    /// 1. Uses DeepSeek Flash to translate/clean foreign or messy filenames (e.g. Russian scene
    ///    names) into clean English title + year when needed.
    /// 2. Fetches full TMDB movie metadata (poster, backdrop, overview, rating, cast, etc.).
    /// 3. Probes the real ~1.4 MB MKV/MP4 header via the shared reader for real bitrate, codec, HDR/DV,
    ///    all audio tracks & languages, and subtitles.
    /// 4. Persists the result to `<state>/v2/torbox-enrich.json`.
    #[allow(clippy::too_many_arguments)]
    pub fn ensure_enriched(
        self: &Arc<TorBox>,
        id: &str,
        torrent_id: u64,
        file_id: u64,
        title: &str,
        file_name: &str,
        year: i32,
        tmdb_id: Option<i64>,
    ) {
        {
            let mut inf = self.meta_inflight.lock().unwrap_or_else(|p| p.into_inner());
            // Bound speculative reads. A later sync retries skipped items.
            if (tmdb_id.is_none() && (inf.len() >= 2 || self.busy())) || !inf.insert(id.to_string())
            {
                return;
            }
        }
        let tb = Arc::clone(self);
        let id_s = id.to_string();
        let title_s = title.to_string();
        let file_s = file_name.to_string();
        let spawned = std::thread::Builder::new()
            .name("torbox-enrich".into())
            .spawn(move || {
                let mut cur = tb
                    .enrich_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&id_s)
                    .cloned()
                    .unwrap_or_default();
                let mut changed = false;

                // 1. Clean English title + TMDB metadata.
                if cur.tmdb.is_none() || tmdb_id.is_some() {
                    let tmdb_opt = tb.tmdb.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    let non_ascii = !title_s.is_ascii() || !file_s.is_ascii();
                    let mut search_title = title_s.clone();
                    let mut search_year = year;

                    if non_ascii && tmdb_id.is_none() {
                        if let Some((clean_t, clean_y)) =
                            tb.normalize_title_with_deepseek(&file_s, &title_s)
                        {
                            search_title = clean_t;
                            if clean_y > 0 {
                                search_year = clean_y;
                            }
                            cur.title = Some(search_title.clone());
                            if search_year > 0 {
                                cur.year = search_year;
                            }
                            changed = true;
                        }
                    }

                    if let Some(tmdb) = tmdb_opt {
                        let mut meta = tmdb.movie_meta_for(&search_title, search_year, tmdb_id);
                        if meta.is_none() && !non_ascii && tmdb_id.is_none() {
                            if let Some((clean_t, clean_y)) =
                                tb.normalize_title_with_deepseek(&file_s, &title_s)
                            {
                                search_title = clean_t;
                                if clean_y > 0 {
                                    search_year = clean_y;
                                }
                                meta = tmdb.movie_meta_for(&search_title, search_year, None);
                            }
                        }
                        if let Some(m) = meta {
                            let mt = m.s("title");
                            if !mt.is_empty() {
                                cur.title = Some(mt.to_string());
                            }
                            let my = m.n("year") as i32;
                            if my > 0 {
                                cur.year = my;
                            }
                            cur.tmdb = Some(m);
                            changed = true;
                        }
                    }
                }

                if cur.media.is_none() && torrent_id > 0 && !tb.busy() {
                    let cache = tb.background.get().and_then(|b| b.cache.as_ref());
                    if let Ok((src, ..)) = tb.open_cached_or_direct_source(
                        cache,
                        torrent_id,
                        file_id,
                        ReadTier::ProbeOrThumb,
                    ) {
                        if !tb.busy() {
                            if let Ok(d) = coreplayer::container::open_with_chunk(
                                src.clone(),
                                crate::thumbs_v2::OPEN_CHUNK,
                            ) {
                                let mut media = crate::mediainfo::from_media_info(
                                    d.info(),
                                    Path::new(&file_s),
                                    src.len().unwrap_or_default() as i64,
                                );
                                media.remove("chapters");
                                cur.media = Some(media);
                                changed = true;
                            }
                        }
                        src.cancel();
                    }
                }

                if changed {
                    tb.enrich_cache
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(id_s.clone(), cur);
                    tb.save_enrich_disk();
                }
                tb.meta_inflight
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&id_s);
            });
        if spawned.is_err() {
            self.meta_inflight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(id);
        }
    }

    /// Asks DeepSeek Flash to translate/clean any messy or foreign movie filename into its exact
    /// clean English title and release year (e.g. `Доктор Стрэндж.2016...` → `("Doctor Strange", 2016)`).
    fn normalize_title_with_deepseek(
        &self,
        file_name: &str,
        guessed: &str,
    ) -> Option<(String, i32)> {
        let key = self
            .deepseek_key
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        let sys = "Extract the clean official English movie title and 4-digit release year from a torrent filename (translate foreign titles like Russian/Japanese/French/Hindi into their official English TMDB title). Return ONLY JSON: {\"title\":\"English Title\",\"year\":2016}";
        let usr = format!("Filename: {file_name}\nGuessed: {guessed}");
        let mut sm = Value::obj();
        sm.push("role", "system");
        sm.push("content", sys);
        let mut um = Value::obj();
        um.push("role", "user");
        um.push("content", usr);
        let mut rf = Value::obj();
        rf.push("type", "json_object");
        let mut body = Value::obj();
        body.push("model", DEEPSEEK_MODEL);
        body.push("temperature", 0.0);
        body.push("response_format", rf);
        body.push("messages", Value::Arr(vec![sm, um]));
        let raw = curl_request_timeout(
            &self.deepseek_url,
            "POST",
            Some(&key),
            None,
            Some(&body.to_json()),
            "20",
        )
        .ok()?;
        let root = json::parse(std::str::from_utf8(&raw).ok()?).ok()?;
        let content = root
            .get("choices")
            .and_then(|c| c.arr().first())
            .and_then(|c| c.get("message"))
            .map(|m| m.s("content"))
            .unwrap_or("")
            .trim();
        let clean = content
            .strip_prefix("```json")
            .or_else(|| content.strip_prefix("```"))
            .unwrap_or(content)
            .trim()
            .strip_suffix("```")
            .unwrap_or(content)
            .trim();
        let parsed = json::parse(clean).ok()?;
        let t = parsed.s("title").trim();
        if t.is_empty() {
            return None;
        }
        Some((t.to_string(), parsed.n("year") as i32))
    }

    fn save_enrich_disk(&self) {
        let Some(ref path) = self.enrich_path else {
            return;
        };
        let mut root = Value::obj();
        {
            let cache = self.enrich_cache.lock().unwrap_or_else(|p| p.into_inner());
            for (k, v) in cache.iter() {
                root.push(k, v.to_json());
            }
        }
        let _ = write_atomic_private(path, root.to_json().as_bytes());
    }

    /// Sends one short text exchange to DeepSeek and returns the reply's content. Only the
    /// owner's own words and a fixed instruction go out: no library, account or file details.
    pub fn ask_deepseek(&self, system: &str, user: &str, search: bool) -> Result<String, String> {
        self.ask_deepseek_json(
            system,
            user,
            512,
            if search { "6" } else { DEEPSEEK_TIMEOUT_SECS },
        )
    }

    /// Sends a structured JSON prompt to DeepSeek Flash with thinking disabled.
    pub fn ask_deepseek_json(
        &self,
        system: &str,
        user: &str,
        max_tokens: i64,
        timeout_secs: &str,
    ) -> Result<String, String> {
        let key = self
            .deepseek_key
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or_else(|| "DeepSeek is not set up".to_string())?;
        let mut sm = Value::obj();
        sm.push("role", "system");
        sm.push("content", system);
        let mut um = Value::obj();
        um.push("role", "user");
        um.push("content", user);
        let mut rf = Value::obj();
        rf.push("type", "json_object");
        let mut thinking = Value::obj();
        thinking.push("type", "disabled");
        let mut body = Value::obj();
        body.push("model", DEEPSEEK_MODEL);
        body.push("thinking", thinking);
        body.push("max_tokens", max_tokens);
        body.push("temperature", 0.0);
        body.push("response_format", rf);
        body.push("messages", Value::Arr(vec![sm, um]));
        let raw = curl_request_timeout(
            &self.deepseek_url,
            "POST",
            Some(&key),
            None,
            Some(&body.to_json()),
            timeout_secs,
        )
        .map_err(|_| "DeepSeek could not be reached".to_string())?;
        let root = std::str::from_utf8(&raw)
            .ok()
            .and_then(|t| json::parse(t).ok())
            .ok_or_else(|| "DeepSeek sent an unreadable reply".to_string())?;
        root.get("choices")
            .and_then(|c| c.arr().first())
            .and_then(|c| c.get("message"))
            .map(|m| m.s("content").to_string())
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| "DeepSeek sent an empty reply".to_string())
    }

    /// Temporarily adds a cached release to TorBox (using `add_only_if_cached=true`), probes its
    /// header via `crate::probe::probe`, and deletes the temporary torrent at once if it wasn't
    /// already in the account. With `spot`, a frame stored at about 16:9 also gets one
    /// inexpensive look at a single position for black bars: a measurement, never a verdict.
    pub(crate) fn probe_release(
        &self,
        r: &Release,
        existing_hashes: &HashSet<String>,
        spot: bool,
    ) -> Option<(Value, Option<(f64, f64)>)> {
        let hash_lower = r.hash.to_ascii_lowercase();
        let already_owned = existing_hashes.contains(&hash_lower);
        struct TempGuard<'a> {
            tb: &'a TorBox,
            tid: u64,
            hash: String,
            delete_on_drop: bool,
        }
        impl Drop for TempGuard<'_> {
            fn drop(&mut self) {
                if self.delete_on_drop {
                    if self.tid > 0 {
                        let _ = self.tb.delete_torrent(self.tid);
                    }
                    self.tb
                        .probing_hashes
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&self.hash);
                }
            }
        }
        if !already_owned {
            self.probing_hashes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(hash_lower.clone());
        }
        let mut guard = TempGuard {
            tb: self,
            tid: 0,
            hash: hash_lower,
            delete_on_drop: !already_owned,
        };
        let magnet = format!("magnet:?xt=urn:btih:{}", r.hash);
        let created = self.create_torrent_opts(&magnet, true).ok()?;
        let tid = if created.torrent_id > 0 {
            created.torrent_id
        } else {
            self.my_list()
                .ok()?
                .into_iter()
                .find(|t| t.hash.eq_ignore_ascii_case(&r.hash))?
                .id
        };
        guard.tid = tid;
        let t = self.get_torrent(tid).ok()??;
        if !t.ready {
            return None;
        }
        let pref = r.filename.trim();
        let file = (!pref.is_empty())
            .then(|| {
                t.files.iter().find(|f| {
                    f.is_video
                        && (f.short_name.eq_ignore_ascii_case(pref)
                            || f.name.eq_ignore_ascii_case(pref))
                })
            })
            .flatten()
            .or_else(|| t.files.iter().find(|f| f.is_video))?;
        let dl_url = self.request_dl_resolved(tid, file.id, true).ok()?;
        let probed = crate::probe::probe(&dl_url).ok()?;
        let media = probed.get("media").cloned()?;
        let ratio = spot.then(|| spot_ratio(&dl_url, &media)).flatten();
        Some((media, ratio))
    }

    /// Loads a TorBox API key from an explicit value (`--torbox-key` / `TORBOX_KEY`) or
    /// `<state>/torbox.key`, and restores persisted enrichment from `<state>/v2/torbox-enrich.json`.
    pub fn load(explicit: Option<String>, state: Option<&Path>) -> Option<Arc<TorBox>> {
        let key = explicit
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let p = state?.join("torbox.key");
                std::fs::read_to_string(p)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })?;
        if has_control_char(&key) {
            return None;
        }
        let mut tb = TorBox::new(key);
        if let Some(st) = state {
            let path = st.join("v2/torbox-enrich.json");
            if let Ok(text) = std::fs::read_to_string(&path)
                .or_else(|_| std::fs::read_to_string(st.join("torbox-enrich.json")))
            {
                if let Ok(val) = json::parse(&text) {
                    let mut cache = tb.enrich_cache.lock().unwrap_or_else(|p| p.into_inner());
                    for (k, v) in val.members() {
                        cache.insert(k.clone(), EnrichedMeta::from_json(v));
                    }
                }
            }
            tb.enrich_path = Some(path);
        }
        Some(Arc::new(tb))
    }

    /// `load` against other API addresses (offline tests): TorBox, the release index and the
    /// DeepSeek chat endpoint.
    pub fn load_with_base(
        explicit: Option<String>,
        state: Option<&Path>,
        base: Option<String>,
    ) -> Option<Arc<TorBox>> {
        TorBox::load_with_upstreams(explicit, state, base, None, None)
    }

    pub fn load_with_upstreams(
        explicit: Option<String>,
        state: Option<&Path>,
        base: Option<String>,
        torrentio: Option<String>,
        deepseek: Option<String>,
    ) -> Option<Arc<TorBox>> {
        let tb = TorBox::load(explicit, state)?;
        let pick = |v: Option<String>| {
            v.filter(|b| !b.trim().is_empty())
                .map(|b| b.trim_end_matches('/').to_string())
        };
        let (base, torrentio, deepseek) = (pick(base), pick(torrentio), pick(deepseek));
        if base.is_none() && torrentio.is_none() && deepseek.is_none() {
            return Some(tb);
        }
        let mut tb = Arc::try_unwrap(tb).ok()?;
        if let Some(b) = base {
            tb.base = b;
        }
        if let Some(t) = torrentio {
            tb.torrentio_base = t;
        }
        if let Some(d) = deepseek {
            tb.deepseek_url = d;
        }
        Some(Arc::new(tb))
    }

    /// A file's exact identity, from the account's listing: the torrent's infohash (lower
    /// case, may be empty), the file's size and its name.
    pub fn file_identity(
        self: &Arc<TorBox>,
        torrent_id: u64,
        file_id: u64,
    ) -> Option<(String, u64, String)> {
        let t = self
            .list_cached()
            .into_iter()
            .find(|t| t.id == torrent_id)?;
        let f = t.files.iter().find(|f| f.id == file_id)?;
        let name = if f.short_name.is_empty() {
            t.name.clone()
        } else {
            f.short_name.clone()
        };
        Some((t.hash.trim().to_ascii_lowercase(), f.size, name))
    }

    /// TMDB's match and probed details for each video already enriched, keyed by its
    /// `tb_<torrent>_<file>` id, for `library::Library::sync_torbox_torrents`. Items not
    /// enriched yet are queued for it (as listing them always did).
    pub fn title_hints(self: &Arc<TorBox>) -> HashMap<String, crate::library::TitleHint> {
        let mut out = HashMap::new();
        for it in self.library_items() {
            let e = self.enrich_for(&it);
            if e.title.is_none() && e.tmdb.is_none() && e.media.is_none() {
                continue;
            }
            let tmdb_id = e
                .tmdb
                .as_ref()
                .map(|m| m.n("tmdb") as i64)
                .filter(|&t| t > 0);
            let title = e
                .tmdb
                .as_ref()
                .map(|m| m.s("title").trim().to_string())
                .filter(|t| !t.is_empty())
                .or(e.title.clone());
            out.insert(
                it.id.clone(),
                crate::library::TitleHint {
                    title,
                    year: e.year,
                    tmdb_id,
                    metadata: e.tmdb.clone(),
                    mediainfo: e.media.clone(),
                },
            );
        }
        out
    }

    /// Opens `(torrent_id, file_id)` for reading. With a cache and the file's exact identity
    /// (infohash and size) known, through the shared disk cache (`tb_<infohash>_<file id>`),
    /// so playback, thumbnails and prewarming fetch each byte once; returns the source, the
    /// cached file and its cache key. Without a cache (`MEDIA_CORE_CACHE=0`) or an identity,
    /// straight from TorBox's link as before.
    pub fn open_cached_or_direct_source(
        self: &Arc<TorBox>,
        cache: Option<&Arc<CacheManager>>,
        torrent_id: u64,
        file_id: u64,
        tier: ReadTier,
    ) -> CpResult<(Source, Option<Arc<CachedFile>>, Option<String>)> {
        let identity = self
            .file_identity(torrent_id, file_id)
            .filter(|(hash, size, _)| !hash.is_empty() && *size > 0);
        let (Some(cache), Some((hash, size, _))) = (cache, identity) else {
            let src: Source = self.open_stream_source(torrent_id, file_id)?;
            return Ok((src, None, None));
        };
        let link = self
            .request_dl_resolved(torrent_id, file_id, false)
            .map_err(CpError::Refused)?;
        let tb = Arc::clone(self);
        let renew = Renew(Arc::new(move || {
            tb.request_dl_resolved(torrent_id, file_id, true)
                .map_err(CpError::Refused)
        }));
        let opts = HttpOptions {
            renew: Some(renew),
            ..cache.config().http.clone()
        };
        let key = format!("tb_{hash}_{file_id}");
        let cf = cache.open_with(CacheKey::new(key.clone(), size), &link, opts)?;
        let src: Source = cf.open_source(tier);
        Ok((src, Some(cf), Some(key)))
    }

    /// Lists all torrents on the TorBox account, newest first, with video files flagged.
    pub fn my_list(&self) -> Result<Vec<Torrent>, String> {
        let url = format!("{}/v1/api/torrents/mylist?bypass_cache=true", self.base);
        let body = curl_request(&url, "GET", Some(&self.api_key), None, None)?;
        let root = parse_api_json(&body)?;
        let Some(Value::Arr(items)) = root.get("data") else {
            return Err("missing torrent list".into());
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let torrent = parse_torrent(item).ok_or("invalid torrent in listing")?;
            // Pending downloads can lack a manifest. A ready torrent without
            // one cannot establish which previously known files disappeared.
            if torrent.ready
                && (torrent.hash.trim().is_empty()
                    || torrent.files.is_empty()
                    || item.get("files").is_some_and(|files| {
                        files.arr().iter().any(|f| {
                            f.get("id").and_then(Value::num).is_none()
                                || (f.s("name").is_empty() && f.s("short_name").is_empty())
                                || f.get("size").and_then(Value::num).is_none()
                        })
                    }))
            {
                return Err("incomplete file listing for ready torrent".into());
            }
            out.push(torrent);
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.id));
        *self.list_cache.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((out.clone(), Instant::now()));
        Ok(out)
    }

    /// Stale-while-revalidate list cache: returns immediately if a snapshot exists, and kicks a
    /// single background refresh when older than `LIST_CACHE_TTL` so Library API calls never stall.
    pub fn list_cached(self: &Arc<TorBox>) -> Vec<Torrent> {
        self.try_list_cached().unwrap_or_default()
    }

    /// Only a successful snapshot may mark missing cloud files unavailable.
    pub(crate) fn try_list_cached(self: &Arc<TorBox>) -> Result<Vec<Torrent>, String> {
        let (cached, stale) = {
            let guard = self.list_cache.lock().unwrap_or_else(|p| p.into_inner());
            match guard.as_ref() {
                Some((list, at)) => (Some(list.clone()), at.elapsed() >= LIST_CACHE_TTL),
                None => (None, true),
            }
        };
        if let Some(list) = cached {
            if stale
                && self
                    .list_refreshing
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let tb = Arc::clone(self);
                if std::thread::Builder::new()
                    .name("torbox-list-refresh".into())
                    .spawn(move || {
                        let _ = tb.my_list();
                        tb.list_refreshing.store(false, Ordering::Release);
                    })
                    .is_err()
                {
                    self.list_refreshing.store(false, Ordering::Release);
                }
            }
            return Ok(list);
        }
        self.my_list()
    }

    /// Playable video files from ready TorBox cloud torrents, formatted for the unified Library.
    pub fn library_items(self: &Arc<TorBox>) -> Vec<LibraryItem> {
        let mut out = Vec::new();
        for t in self.list_cached() {
            if !t.ready {
                continue;
            }
            for f in t.files {
                if !f.is_video || (f.size > 0 && f.size < MIN_LIBRARY_VIDEO_BYTES) {
                    continue;
                }
                let raw_name = if f.short_name.is_empty() {
                    &t.name
                } else {
                    &f.short_name
                };
                let g = guess_release(raw_name);
                let title = if g.title.is_empty() {
                    raw_name.to_string()
                } else {
                    g.title
                };
                let (res, hdr) = parse_quality("", raw_name);
                out.push(LibraryItem {
                    id: format!("tb_{}_{}", t.id, f.id),
                    torrent_id: t.id,
                    file_id: f.id,
                    title,
                    year: g.year,
                    file_name: raw_name.to_string(),
                    size: f.size,
                    res,
                    hdr,
                });
            }
        }
        out
    }

    /// Looks up a single TorBox virtual library item by `tb_<tid>_<fid>`.
    pub fn library_item(self: &Arc<TorBox>, id: &str) -> Option<LibraryItem> {
        let (tid, fid) = parse_stream_path(id)?;
        self.library_items()
            .into_iter()
            .find(|it| it.torrent_id == tid && it.file_id == fid)
    }

    /// Looks up cached file size without making a blocking `get_torrent` API round-trip.
    pub fn cached_file_size(self: &Arc<TorBox>, torrent_id: u64, file_id: u64) -> Option<u64> {
        self.list_cached()
            .into_iter()
            .find(|t| t.id == torrent_id)
            .and_then(|t| t.files.into_iter().find(|f| f.id == file_id))
            .map(|f| f.size)
            .filter(|&n| n > 0)
    }

    /// Requests a direct HTTPS CDN link for `(torrent_id, file_id)`, optionally bypassing the
    /// in-memory cache and resolving any TorBox redirect once so seeks hit the final CDN directly.
    pub fn request_dl_resolved(
        &self,
        torrent_id: u64,
        file_id: u64,
        bypass_cache: bool,
    ) -> Result<String, String> {
        if !bypass_cache {
            let cache = self.dl_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((url, at)) = cache.get(&(torrent_id, file_id)) {
                if at.elapsed() < DL_URL_TTL {
                    return Ok(url.clone());
                }
            }
        }
        let url = format!(
            "{}/v1/api/torrents/requestdl?token={}&torrent_id={torrent_id}&file_id={file_id}&zip_link=false",
            self.base,
            percent_encode(&self.api_key)
        );
        let body = curl_request(&url, "GET", None, None, None)?;
        let root = parse_api_json(&body)?;
        let raw_link = root
            .get("data")
            .and_then(Value::str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !(raw_link.starts_with("https://") || raw_link.starts_with("http://"))
            || has_control_char(&raw_link)
        {
            return Err("TorBox returned an invalid download URL".into());
        }
        let link = raw_link;
        self.dl_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((torrent_id, file_id), (link.clone(), Instant::now()));
        Ok(link)
    }

    /// Opens `(torrent_id, file_id)` for streaming: Core Player's network reader on the link
    /// TorBox gives, which asks for a new one when it expires.
    pub fn open_stream_source(
        self: &Arc<TorBox>,
        torrent_id: u64,
        file_id: u64,
    ) -> CpResult<Arc<HttpSource>> {
        let link = self
            .request_dl_resolved(torrent_id, file_id, false)
            .map_err(CpError::Refused)?;
        let tb = Arc::clone(self);
        let renew = Renew(Arc::new(move || {
            tb.request_dl_resolved(torrent_id, file_id, true)
                .map_err(CpError::Refused)
        }));
        let opts = HttpOptions {
            block: STREAM_BLOCK,
            cache: STREAM_CACHE_BYTES,
            read_ahead: STREAM_READ_AHEAD,
            renew: Some(renew),
            ..HttpOptions::default()
        };
        HttpSource::open(&link, opts).map(Arc::new)
    }

    fn invalidate_list(&self) {
        *self.list_cache.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Looks up a single torrent by ID (used to find file metadata and size before streaming).
    pub fn get_torrent(&self, torrent_id: u64) -> Result<Option<Torrent>, String> {
        let url = format!(
            "{}/v1/api/torrents/mylist?id={torrent_id}&bypass_cache=true",
            self.base
        );
        let body = curl_request(&url, "GET", Some(&self.api_key), None, None)?;
        let root = parse_api_json(&body)?;
        let Some(data) = root.get("data") else {
            return Ok(None);
        };
        if let Some(t) = parse_torrent(data) {
            return Ok(Some(t));
        }
        Ok(data.arr().iter().find_map(parse_torrent))
    }

    /// Adds a magnet link to the TorBox account.
    pub fn create_torrent(&self, magnet: &str) -> Result<CreatedTorrent, String> {
        self.create_torrent_opts(magnet, false)
    }

    /// Adds a magnet link to TorBox, optionally requiring it to already be cached (`only_if_cached`).
    pub fn create_torrent_opts(
        &self,
        magnet: &str,
        only_if_cached: bool,
    ) -> Result<CreatedTorrent, String> {
        let magnet = magnet.trim();
        if !magnet.starts_with("magnet:?") {
            return Err("Expected a magnet:? link".into());
        }
        if has_control_char(magnet) {
            return Err("Invalid control character in magnet link".into());
        }
        let url = format!("{}/v1/api/torrents/createtorrent", self.base);
        let mut form = vec![
            ("magnet".to_string(), magnet.to_string()),
            ("seed".to_string(), "3".to_string()),
            ("allow_zip".to_string(), "false".to_string()),
        ];
        if only_if_cached {
            form.push(("add_only_if_cached".to_string(), "true".to_string()));
        }
        let body = curl_request(&url, "POST", Some(&self.api_key), Some(&form), None)?;
        let root = parse_api_json(&body)?;
        let data = root.get("data");
        let torrent_id = data
            .map(|d| d.n("torrent_id"))
            .filter(|&n| n > 0.0)
            .map(|n| n as u64)
            .unwrap_or(0);
        let hash = data.map(|d| d.s("hash").to_string()).unwrap_or_default();
        let detail = root.s("detail").to_string();
        self.invalidate_list();
        Ok(CreatedTorrent {
            torrent_id,
            hash,
            detail,
        })
    }

    /// Requests a direct HTTPS CDN link for `(torrent_id, file_id)`. Cached briefly in memory.
    pub fn request_dl(&self, torrent_id: u64, file_id: u64) -> Result<String, String> {
        self.request_dl_resolved(torrent_id, file_id, false)
    }

    /// Deletes a torrent from the TorBox account to free up cloud slots.
    pub fn delete_torrent(&self, torrent_id: u64) -> Result<(), String> {
        let url = format!("{}/v1/api/torrents/controltorrent", self.base);
        let mut payload = Value::obj();
        payload.push("torrent_id", torrent_id as i64);
        payload.push("operation", "delete");
        let body = curl_request(
            &url,
            "POST",
            Some(&self.api_key),
            None,
            Some(&payload.to_json()),
        )?;
        let _ = parse_api_json(&body)?;
        self.dl_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|&(tid, _), _| tid != torrent_id);
        self.invalidate_list();
        Ok(())
    }

    /// Checks which info-hashes are already cached on TorBox.
    pub fn check_cached(&self, hashes: &[String]) -> Result<Vec<String>, String> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        for h in hashes {
            if !h.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("Invalid torrent info-hash".into());
            }
        }
        let joined = hashes.join(",");
        let url = format!(
            "{}/v1/api/torrents/checkcached?hash={joined}&format=list",
            self.base
        );
        let body = curl_request(&url, "GET", Some(&self.api_key), None, None)?;
        let root = parse_api_json(&body)?;
        let mut cached = Vec::new();
        if let Some(data) = root.get("data") {
            for item in data.arr() {
                let h = item.s("hash");
                if !h.is_empty() {
                    cached.push(h.to_ascii_lowercase());
                }
            }
        }
        Ok(cached)
    }

    /// Discovers clean video-only torrent releases for an IMDb id (movie or TV episode) and
    /// marks which ones are already cached on TorBox for instant streaming/downloading.
    pub fn discover(
        &self,
        is_show: bool,
        imdb_id: &str,
        season: i32,
        episode: i32,
    ) -> Result<Vec<Release>, String> {
        let imdb = imdb_id.trim();
        if !imdb.starts_with("tt") || !imdb[2..].bytes().all(|b| b.is_ascii_digit()) {
            return Err("Invalid IMDb ID".into());
        }
        let key = (
            is_show,
            imdb.to_string(),
            if is_show { season.max(1) } else { 0 },
            if is_show { episode.max(1) } else { 0 },
        );
        {
            let c = self
                .discover_cache
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some((cached, when)) = c.get(&key) {
                if when.elapsed() < Duration::from_secs(600) {
                    return Ok(cached.clone());
                }
            }
        }
        let url = if is_show {
            let s = season.max(1);
            let e = episode.max(1);
            format!("{}/stream/series/{imdb}:{s}:{e}.json", self.torrentio_base)
        } else {
            format!("{}/stream/movie/{imdb}.json", self.torrentio_base)
        };
        let body = curl_request(&url, "GET", None, None, None)?;
        let mut releases = parse_torrentio_streams(&body)?;
        let hashes: Vec<String> = releases.iter().map(|r| r.hash.clone()).collect();
        if !hashes.is_empty() {
            if let Ok(cached_list) = self.check_cached(&hashes) {
                let cached_set: std::collections::HashSet<String> =
                    cached_list.into_iter().collect();
                for r in &mut releases {
                    if cached_set.contains(&r.hash) {
                        r.cached = true;
                    }
                }
            }
        }
        releases.sort_by(|a, b| {
            b.cached
                .cmp(&a.cached)
                .then_with(|| res_rank(&b.resolution).cmp(&res_rank(&a.resolution)))
                .then_with(|| b.seeders.cmp(&a.seeders))
        });
        if !releases.is_empty() {
            let mut c = self
                .discover_cache
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if c.len() >= 64 {
                if let Some(oldest) = c.iter().min_by_key(|(_, (_, t))| t).map(|(k, _)| k.clone()) {
                    c.remove(&oldest);
                }
            }
            c.insert(key, (releases.clone(), Instant::now()));
        }
        Ok(releases)
    }

    /// One-click grab: adds a release hash to TorBox, checks if it's immediately ready (cached),
    /// picks the matching video file, and returns its direct HTTPS URL when ready.
    pub fn grab_hash(&self, hash: &str, preferred_filename: &str) -> Result<GrabResult, String> {
        let h = hash.trim().to_ascii_lowercase();
        if h.len() != 40 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Invalid 40-character torrent info-hash".into());
        }
        let magnet = format!("magnet:?xt=urn:btih:{h}");
        let created = self.create_torrent(&magnet)?;
        let torrent = if created.torrent_id > 0 {
            self.get_torrent(created.torrent_id)?
        } else {
            self.my_list()?
                .into_iter()
                .find(|t| t.hash.eq_ignore_ascii_case(&h))
        };
        let Some(t) = torrent else {
            return Ok(GrabResult {
                torrent_id: created.torrent_id,
                file_id: 0,
                file_name: preferred_filename.to_string(),
                ready: false,
                download_url: None,
            });
        };
        if !t.ready {
            return Ok(GrabResult {
                torrent_id: t.id,
                file_id: 0,
                file_name: t.name,
                ready: false,
                download_url: None,
            });
        }
        let pref = preferred_filename.trim();
        let chosen = (!pref.is_empty())
            .then(|| {
                t.files.iter().find(|f| {
                    f.is_video
                        && (f.short_name.eq_ignore_ascii_case(pref)
                            || f.name.eq_ignore_ascii_case(pref))
                })
            })
            .flatten()
            .or_else(|| t.files.iter().find(|f| f.is_video))
            .or_else(|| t.files.first());
        let Some(file) = chosen else {
            return Err("Torrent has no downloadable files".into());
        };
        let url = self.request_dl(t.id, file.id)?;
        Ok(GrabResult {
            torrent_id: t.id,
            file_id: file.id,
            file_name: file.short_name.clone(),
            ready: true,
            download_url: Some(url),
        })
    }
}

use crate::fetch::{
    curl_request as curl_request_timeout, has_control_char, url_encode as percent_encode,
};

fn curl_request(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    form: Option<&[(String, String)]>,
    json_body: Option<&str>,
) -> Result<Vec<u8>, String> {
    curl_request_timeout(url, method, bearer, form, json_body, API_TIMEOUT_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::io::Write;
    use std::net::TcpListener;

    fn spawn_once(reply: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(reply.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn parses_stream_paths() {
        assert_eq!(parse_stream_path("torbox/42/7"), Some((42, 7)));
        assert_eq!(parse_stream_path("/torbox/42/7"), Some((42, 7)));
        assert_eq!(parse_stream_path("torbox/42"), None);
        assert_eq!(parse_stream_path("torbox/42/7/extra"), None);
        assert_eq!(parse_stream_path("Movies/a.mkv"), None);
    }

    #[test]
    fn my_list_parses_and_sorts_video_files() {
        let body = r#"{"success":true,"data":[{"id":10,"name":"Example.2024","hash":"abc","size":5000,"progress":1.0,"download_state":"cached","cached":true,"download_present":true,"files":[{"id":1,"name":"Example/readme.txt","short_name":"readme.txt","size":100},{"id":2,"name":"Example/Example.2024.mkv","short_name":"Example.2024.mkv","size":4900}]}]}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let base = spawn_once(reply);
        let tb = TorBox::with_base(base, "test-key".into());
        let list = tb.my_list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, 10);
        assert!(list[0].cached);
        assert!(list[0].ready);
        assert_eq!(list[0].files[0].id, 2);
        assert!(list[0].files[0].is_video);
        assert!(!list[0].files[1].is_video);
    }

    #[test]
    fn incomplete_ready_torrent_does_not_replace_the_snapshot() {
        let body = r#"{"success":true,"data":[{"id":1,"hash":"abc","progress":1,"files":null}]}"#;
        let base = spawn_once(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        let tb = TorBox::with_base(base, "test-key".into());
        assert!(tb.my_list().is_err());
        assert!(tb.list_cache.lock().unwrap().is_none());
    }

    #[test]
    fn request_dl_caches_result() {
        let body = r#"{"success":true,"data":"https://cdn.example.invalid/movie.mkv"}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let base = spawn_once(reply);
        let tb = TorBox::with_base(base, "test-key".into());
        let u1 = tb.request_dl(10, 2).unwrap();
        // Second call hits the in-memory cache even though the mock server only accepted once.
        let u2 = tb.request_dl(10, 2).unwrap();
        assert_eq!(u1, "https://cdn.example.invalid/movie.mkv");
        assert_eq!(u1, u2);
    }

    #[test]
    fn torrentio_parser_filters_non_video_and_cam_junk() {
        let sample = br#"{"streams":[
            {"name":"Torrentio\n4k DV | HDR10+","title":"Example.2024.2160p.REMUX.DV.HDR10+\n\uD83D\uDC64 120 \uD83D\uDCBE 42.5 GB \u2699\uFE0F RARBG","infoHash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","behaviorHints":{"filename":"Example.2024.2160p.mkv"}},
            {"name":"Torrentio\n1080p","title":"Example.2024.1080p.FAKE","infoHash":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","behaviorHints":{"filename":"setup.exe"}},
            {"name":"Torrentio\n1080p","title":"Example.2024.HDCAM.1080p","infoHash":"cccccccccccccccccccccccccccccccccccccccc","behaviorHints":{"filename":"Example.cam.mp4"}}
        ]}"#;
        let out = parse_torrentio_streams(sample).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].hash, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(out[0].resolution, "4K");
        assert_eq!(out[0].hdr, "DV · HDR10+");
        assert_eq!(out[0].seeders, 120);
        assert_eq!(out[0].size_text, "42.5 GB");
        assert_eq!(out[0].source, "RARBG");
    }

    #[test]
    fn cropdetect_reads_the_last_measurement() {
        let err = "[Parsed_cropdetect_0] x1:0 crop=3840:1600:0:280\n[Parsed_cropdetect_0] crop=3840:2160:0:0";
        assert_eq!(torrentio::parse_cropdetect(err), Some(3840.0 / 2160.0));
        assert_eq!(torrentio::parse_cropdetect("nothing here"), None);
    }
}
