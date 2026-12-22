//! TorBox cloud-torrent client: the account's files, links to stream them, and release search.
//!
//! API calls go through `curl` with `--config -` on stdin so API keys never appear in process
//! listings, matching `link_check` and `tmdb`. Playing a file goes through the streamer
//! (`streaming::Streamer`) on the link TorBox hands out, renewed when it expires.

pub mod finding;
pub mod releases;
pub mod taking;

use crate::json::{self, Value};
use crate::library::catalog::{ext, write_atomic_private, VIDEO_EXT};
use crate::library::names::guess_release;
use crate::library::old_watch::Watch;
use crate::library::tmdb::Tmdb;
use crate::playing::films::{Bytes, Stored};
use shared::bytes::{HttpOptions, Renew, Who};
use shared::container::{self, Demuxer};
use shared::error::{Error as CpError, Result as CpResult};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use streaming::{CacheKey, Streamer};

const DEFAULT_BASE: &str = "https://api.torbox.app";
const TORRENTIO_BASE: &str = "https://torrentio.strem.fun";
const DEEPSEEK_CHAT_URL: &str = "https://api.deepseek.com/chat/completions";
const DEEPSEEK_MODEL: &str = "deepseek-flash";
const API_TIMEOUT_SECS: &str = "25";
/// How long one instruction may take to read before the manager falls back to basic matching.
const DEEPSEEK_TIMEOUT_SECS: &str = "20";
/// How much of a film is held in memory when it isn't kept on disk.
const IN_MEMORY: usize = 96 << 20;
/// How long a film waits while nothing at all comes from TorBox. Whoever watches is told long
/// before, and may leave; the film itself carries on when TorBox does.
const PATIENCE: Duration = Duration::from_secs(120);
/// Longest one release is looked into while its finder waits.
const RELEASE_CHECK: Duration = Duration::from_secs(30);
const DL_URL_TTL: Duration = Duration::from_secs(20 * 60);
const LIST_CACHE_TTL: Duration = Duration::from_secs(30);
const MIN_LIBRARY_VIDEO_BYTES: u64 = 50 * 1024 * 1024; // skip tiny sample clips (< 50 MiB)

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentFile {
    pub id: u64,
    pub name: String,
    pub short_name: String,
    pub size: u64,
    pub is_video: bool,
}

impl TorrentFile {
    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("id", self.id as i64);
        o.push("name", self.name.as_str());
        o.push("short_name", self.short_name.as_str());
        o.push("size", self.size as i64);
        o.push("is_video", self.is_video);
        o
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Torrent {
    pub id: u64,
    pub name: String,
    pub hash: String,
    pub size: u64,
    pub progress: f64,
    pub state: String,
    pub cached: bool,
    pub ready: bool,
    pub files: Vec<TorrentFile>,
}

impl Torrent {
    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("id", self.id as i64);
        o.push("name", self.name.as_str());
        o.push("hash", self.hash.as_str());
        o.push("size", self.size as i64);
        o.push("progress", self.progress);
        o.push("state", self.state.as_str());
        o.push("cached", self.cached);
        o.push("ready", self.ready);
        o.push(
            "files",
            Value::Arr(self.files.iter().map(TorrentFile::to_json).collect()),
        );
        o
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedTorrent {
    pub torrent_id: u64,
    pub hash: String,
    pub detail: String,
}

impl CreatedTorrent {
    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("torrent_id", self.torrent_id as i64);
        o.push("hash", self.hash.as_str());
        o.push("detail", self.detail.as_str());
        o
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub hash: String,
    pub title: String,
    pub filename: String,
    pub resolution: String,
    pub hdr: String,
    pub size_text: String,
    pub size_bytes: u64,
    pub seeders: u32,
    pub source: String,
    pub cached: bool,
}

impl Release {
    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("hash", self.hash.as_str());
        o.push("title", self.title.as_str());
        o.push("filename", self.filename.as_str());
        o.push("resolution", self.resolution.as_str());
        o.push("hdr", self.hdr.as_str());
        o.push("size_text", self.size_text.as_str());
        o.push("size_bytes", self.size_bytes as i64);
        o.push("seeders", self.seeders as i64);
        o.push("source", self.source.as_str());
        o.push("cached", self.cached);
        o
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrabResult {
    pub torrent_id: u64,
    pub file_id: u64,
    pub file_name: String,
    pub ready: bool,
    pub download_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryItem {
    pub id: String,
    pub torrent_id: u64,
    pub file_id: u64,
    pub title: String,
    pub year: i32,
    pub file_name: String,
    pub size: u64,
    pub res: String,
    pub hdr: String,
}

#[derive(Clone, Debug, Default)]
pub struct EnrichedMeta {
    pub title: Option<String>,
    pub year: i32,
    pub tmdb: Option<Value>,
    pub media: Option<Value>,
}

impl EnrichedMeta {
    fn to_json(&self) -> Value {
        let mut o = Value::obj();
        if let Some(ref t) = self.title {
            if !t.is_empty() {
                o.push("title", t.as_str());
            }
        }
        if self.year > 0 {
            o.push("year", self.year as i64);
        }
        if let Some(ref m) = self.tmdb {
            o.push("tmdb", m.clone());
        }
        if let Some(ref info) = self.media {
            o.push("media", info.clone());
        }
        o
    }

    fn from_json(v: &Value) -> EnrichedMeta {
        let t = v.s("title").trim();
        EnrichedMeta {
            title: (!t.is_empty()).then(|| t.to_string()),
            year: v.n("year") as i32,
            tmdb: v.get("tmdb").cloned(),
            media: v.get("media").cloned(),
        }
    }
}

impl LibraryItem {
    /// Formats this TorBox cloud video as a standard Media Core catalog item JSON object
    /// so Android TV, Android, macOS, and the web UI can display and play it over `core://`.
    pub fn to_api_json(
        &self,
        watch: &Watch,
        admin: bool,
        enriched: &EnrichedMeta,
        slim: bool,
    ) -> Value {
        let clean_title = enriched
            .tmdb
            .as_ref()
            .map(|m| m.s("title"))
            .filter(|s| !s.is_empty())
            .or(enriched.title.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.title);
        let clean_year = if enriched.year > 0 {
            enriched.year
        } else {
            self.year
        };
        let mut v = Value::obj();
        v.push("id", self.id.as_str());
        v.push("type", "movie");
        v.push("source", "torbox");
        v.push("torrent_id", self.torrent_id as i64);
        v.push("file_id", self.file_id as i64);
        v.push("title", clean_title);
        if clean_year > 0 {
            v.push("year", clean_year as i64);
        }
        v.push("added", self.torrent_id as i64);
        if self.size > 0 {
            v.push("size", self.size as i64);
        }
        if let Some(ref probed_info) = enriched.media {
            v.push("info", probed_info.clone());
        } else if !self.res.is_empty() || !self.hdr.is_empty() {
            let mut info = Value::obj();
            if !self.res.is_empty() {
                info.push("res", self.res.as_str());
            }
            if !self.hdr.is_empty() {
                info.push("hdr", self.hdr.as_str());
            }
            v.push("info", info);
        }
        let has_tmdb = enriched.tmdb.is_some();
        let meta = match enriched.tmdb.clone() {
            Some(mut m) => {
                if slim {
                    m.remove("cast");
                }
                m
            }
            None => {
                let mut m = Value::obj();
                m.push("title", clean_title);
                m.push("overview", format!("TorBox Cloud · {}", self.file_name));
                m
            }
        };
        v.push("meta", meta);
        if let Some(s) = watch.get(&self.id) {
            v.push("watch", s.to_json());
        }
        if admin {
            v.push("file", self.file_name.as_str());
            v.push(
                "match",
                if has_tmdb && enriched.media.is_some() {
                    "ok"
                } else {
                    "pending"
                },
            );
        }
        v
    }
}

struct BackgroundReads {
    gate: crate::playing::activity::ActivityGate,
    cache: Option<Streamer>,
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
        gate: crate::playing::activity::ActivityGate,
        cache: Option<Streamer>,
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
                    if let Ok(Bytes { src, .. }) = tb.open(cache, torrent_id, file_id, Who::Looking)
                    {
                        if !tb.busy() {
                            if let Ok(d) = container::open_with_chunk(
                                src.clone(),
                                crate::pictures::making::OPEN_CHUNK,
                            ) {
                                let mut media = crate::library::media_info::from_media_info(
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

    /// Temporarily adds a cached release to TorBox (using `add_only_if_cached=true`), reads what
    /// is in it, and deletes the temporary torrent at once if it wasn't already in the account.
    /// It is opened like any other film, so it waits its turn behind whoever is watching, and a
    /// release that is then picked has its beginning here already. With `spot`, a frame stored
    /// at about 16:9 also gets one inexpensive look at a single position for black bars: a
    /// measurement, never a verdict.
    pub(crate) fn probe_release(
        self: &Arc<TorBox>,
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
        let identity = Some((t.hash.trim().to_ascii_lowercase(), file.size));
        let cache = self.background.get().and_then(|b| b.cache.as_ref());
        let src = self
            .open_as(cache, tid, file.id, identity, Who::Looking)
            .ok()?
            .src;
        // Someone is waiting for the list: a release that is slow to answer goes unmeasured.
        let (done, slow) = mpsc::channel::<()>();
        let late = src.clone();
        std::thread::spawn(move || {
            if slow.recv_timeout(RELEASE_CHECK) == Err(RecvTimeoutError::Timeout) {
                late.cancel();
            }
        });
        let mut film =
            container::open_with_chunk(src.clone(), crate::pictures::making::OPEN_CHUNK).ok()?;
        let mut media = crate::library::media_info::from_media_info(
            film.info(),
            Path::new(&file.short_name),
            file.size as i64,
        );
        media.remove("chapters");
        let ratio = spot.then(|| spot_ratio(film.as_mut(), &media)).flatten();
        drop(done);
        src.cancel();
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
    /// (infohash and size) known, it is kept on disk (as `tb_<infohash>_<file id>`) and shared
    /// by everyone who reads it, so each byte comes once. Without a cache
    /// (`MEDIA_CORE_CACHE=0`) or an identity, this reader has it to itself, in memory.
    pub fn open(
        self: &Arc<TorBox>,
        cache: Option<&Streamer>,
        torrent_id: u64,
        file_id: u64,
        who: Who,
    ) -> CpResult<Bytes> {
        let identity = self
            .file_identity(torrent_id, file_id)
            .map(|(hash, size, _)| (hash, size));
        self.open_as(cache, torrent_id, file_id, identity, who)
    }

    /// `open`, for a file whose infohash and size the caller knows.
    fn open_as(
        self: &Arc<TorBox>,
        cache: Option<&Streamer>,
        torrent_id: u64,
        file_id: u64,
        identity: Option<(String, u64)>,
        who: Who,
    ) -> CpResult<Bytes> {
        let identity = identity.filter(|(hash, size)| !hash.is_empty() && *size > 0);
        let link = self
            .request_dl(torrent_id, file_id)
            .map_err(CpError::Refused)?;
        let tb = Arc::clone(self);
        let renew = Renew(Arc::new(move || {
            tb.new_link(torrent_id, file_id).map_err(|e| match e {
                NoLink::OutOfReach(e) => CpError::Http(e),
                NoLink::Refused(e) => CpError::Refused(e),
            })
        }));
        let opts = HttpOptions {
            cache: IN_MEMORY,
            read_timeout: PATIENCE,
            renew: Some(renew),
            ..HttpOptions::default()
        };
        let (Some(cache), Some((hash, size))) = (cache, identity) else {
            let src = streaming::open(&link, opts)?;
            src.reads_as(who);
            return Ok(Bytes { src, stored: None });
        };
        let key = format!("tb_{hash}_{file_id}");
        let file = cache.open(CacheKey::new(key.clone(), size), &link, opts)?;
        Ok(Bytes {
            src: file.reader(who),
            stored: Some(Stored { file, key }),
        })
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

    /// Asks TorBox for a new link to a file, which may lead to another server than the last.
    fn new_link(&self, torrent_id: u64, file_id: u64) -> Result<String, NoLink> {
        let url = format!(
            "{}/v1/api/torrents/requestdl?token={}&torrent_id={torrent_id}&file_id={file_id}&zip_link=false",
            self.base,
            percent_encode(&self.api_key)
        );
        let body = curl_request(&url, "GET", None, None, None).map_err(NoLink::OutOfReach)?;
        // A page in place of an answer comes from something in front of TorBox, in an outage.
        let answered = body.trim_ascii_start().starts_with(b"{");
        let no = if answered {
            NoLink::Refused
        } else {
            NoLink::OutOfReach
        };
        let root = parse_api_json(&body).map_err(no)?;
        let raw_link = root
            .get("data")
            .and_then(Value::str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !(raw_link.starts_with("https://") || raw_link.starts_with("http://"))
            || has_control_char(&raw_link)
        {
            let what = "TorBox returned an invalid download URL";
            return Err(NoLink::Refused(what.into()));
        }
        let link = raw_link;
        self.dl_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((torrent_id, file_id), (link.clone(), Instant::now()));
        Ok(link)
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
        {
            let cache = self.dl_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((url, at)) = cache.get(&(torrent_id, file_id)) {
                if at.elapsed() < DL_URL_TTL {
                    return Ok(url.clone());
                }
            }
        }
        self.new_link(torrent_id, file_id)
            .map_err(|(NoLink::OutOfReach(e) | NoLink::Refused(e))| e)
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

/// What a TorBox film's bytes are stored under, from its file's `identity_key`
/// (`torbox:<hash>:<file_id>:<size>`).
pub fn cache_key(identity_key: &str) -> Option<CacheKey> {
    let mut parts = identity_key.strip_prefix("torbox:")?.split(':');
    let (hash, file_id, size) = (parts.next()?, parts.next()?, parts.next()?);
    let size = size.parse().ok().filter(|&s| s > 0)?;
    Some(CacheKey::new(format!("tb_{hash}_{file_id}"), size))
}

/// The id the server knows a TorBox file by: `torbox/<torrent_id>/<file_id>`.
pub fn stream_key(torrent_id: u64, file_id: u64) -> String {
    format!("torbox/{torrent_id}/{file_id}")
}

/// Parses `torbox/<torrent_id>/<file_id>` or `tb_<torrent_id>_<file_id>` (with optional
/// leading slash) into `(torrent_id, file_id)`.
pub fn parse_stream_path(path: &str) -> Option<(u64, u64)> {
    let trimmed = path.trim_start_matches('/');
    if let Some(rest) = trimmed.strip_prefix("torbox/") {
        let (tid, fid) = rest.split_once('/')?;
        if fid.contains('/') {
            return None;
        }
        return Some((tid.parse().ok()?, fid.parse().ok()?));
    }
    if let Some(rest) = trimmed.strip_prefix("tb_") {
        let (tid, fid) = rest.split_once('_')?;
        if fid.contains('_') || fid.contains('/') {
            return None;
        }
        return Some((tid.parse().ok()?, fid.parse().ok()?));
    }
    None
}

fn parse_torrent(v: &Value) -> Option<Torrent> {
    let id = v.n("id") as u64;
    if id == 0 {
        return None;
    }
    let name = v.s("name").to_string();
    let hash = v.s("hash").to_string();
    let size = v.n("size").max(0.0) as u64;
    let progress = v.n("progress").clamp(0.0, 1.0);
    let state = v.s("download_state").to_string();
    let cached = bool_field(v, "cached");
    let ready =
        bool_field(v, "download_present") || bool_field(v, "download_finished") || progress >= 1.0;
    let mut files = Vec::new();
    if let Some(arr) = v.get("files") {
        for f in arr.arr() {
            let fid = f.n("id") as u64;
            let fname = f.s("name").to_string();
            let short = f.s("short_name");
            let short_name = if short.is_empty() {
                fname
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(&fname)
                    .to_string()
            } else {
                short.to_string()
            };
            let fsize = f.n("size").max(0.0) as u64;
            let is_video = VIDEO_EXT.contains(&ext(&short_name).as_str());
            files.push(TorrentFile {
                id: fid,
                name: fname,
                short_name,
                size: fsize,
                is_video,
            });
        }
    }
    // Put playable video files largest-first so the main movie/episode is always at the top.
    files.sort_by(|a, b| {
        b.is_video
            .cmp(&a.is_video)
            .then_with(|| b.size.cmp(&a.size))
    });
    Some(Torrent {
        id,
        name,
        hash,
        size,
        progress,
        state,
        cached,
        ready,
        files,
    })
}

fn bool_field(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::bool).unwrap_or(false)
}

/// Why TorBox gave no link.
enum NoLink {
    /// It couldn't be asked: that says nothing about the file.
    OutOfReach(String),
    Refused(String),
}

fn parse_api_json(bytes: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "TorBox returned non-UTF-8 response")?;
    let val = json::parse(text).map_err(|e| format!("TorBox returned invalid JSON: {e}"))?;
    if !bool_field(&val, "success") {
        let detail = val.s("detail");
        let err = val.s("error");
        let msg = if !detail.is_empty() {
            detail.to_string()
        } else if !err.is_empty() {
            err.to_string()
        } else {
            "TorBox request failed".to_string()
        };
        return Err(msg);
    }
    Ok(val)
}

fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn escape_curl(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn curl_request(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    form: Option<&[(String, String)]>,
    json_body: Option<&str>,
) -> Result<Vec<u8>, String> {
    curl_request_timeout(url, method, bearer, form, json_body, API_TIMEOUT_SECS)
}

fn curl_request_timeout(
    url: &str,
    method: &str,
    bearer: Option<&str>,
    form: Option<&[(String, String)]>,
    json_body: Option<&str>,
    timeout_secs: &str,
) -> Result<Vec<u8>, String> {
    if has_control_char(url) || bearer.is_some_and(has_control_char) {
        return Err("control character in request".into());
    }
    let mut cfg = format!("url = \"{}\"\n", escape_curl(url));
    cfg.push_str(&format!("request = \"{method}\"\n"));
    if let Some(tok) = bearer {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            escape_curl(tok)
        ));
    }
    if let Some(fields) = form {
        for (k, v) in fields {
            if has_control_char(k) || has_control_char(v) {
                return Err("control character in form field".into());
            }
            cfg.push_str(&format!(
                "form-string = \"{}={}\"\n",
                escape_curl(k),
                escape_curl(v)
            ));
        }
    }
    if let Some(body) = json_body {
        cfg.push_str("header = \"Content-Type: application/json\"\n");
        cfg.push_str(&format!("data-raw = \"{}\"\n", escape_curl(body)));
    }
    let mut child = Command::new("curl")
        .args(["-sSL", "--max-time", timeout_secs, "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "TorBox HTTP request failed".into()
        } else {
            format!("TorBox HTTP request failed: {err}")
        });
    }
    Ok(out.stdout)
}

/// Parses Torrentio JSON streams into clean, video-only `Release` records.
/// Rejects non-video filenames (`.exe`, `.zip`, `.scr`, etc.) and deduplicates by info-hash.
fn parse_torrentio_streams(bytes: &[u8]) -> Result<Vec<Release>, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "Torrentio returned non-UTF-8")?;
    let val = json::parse(text).map_err(|e| format!("Torrentio returned invalid JSON: {e}"))?;
    let streams = val.get("streams").map(Value::arr).unwrap_or(&[]);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for s in streams {
        let hash = s.s("infoHash").trim().to_ascii_lowercase();
        if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if !seen.insert(hash.clone()) {
            continue;
        }
        let filename = s
            .get("behaviorHints")
            .map(|h| h.s("filename").trim().to_string())
            .unwrap_or_default();
        // Strictly reject any non-video file (prevents .exe, .zip, .scr, .lnk, etc.).
        if !filename.is_empty() && !VIDEO_EXT.contains(&ext(&filename).as_str()) {
            continue;
        }
        let name_field = s.s("name");
        let title_field = s.s("title");
        let title = title_field.lines().next().unwrap_or("").trim().to_string();
        if title.is_empty() {
            continue;
        }
        // Skip obvious low-quality CAM/TS releases so clean formats stay at the top.
        if is_cam_junk(&title) {
            continue;
        }
        let (resolution, hdr) = parse_quality(name_field, &title);
        let (seeders, size_text, size_bytes, source) = parse_meta_line(title_field);
        out.push(Release {
            hash,
            title,
            filename,
            resolution,
            hdr,
            size_text,
            size_bytes,
            seeders,
            source,
            cached: false,
        });
        if out.len() >= 80 {
            break;
        }
    }
    Ok(out)
}

fn is_cam_junk(title: &str) -> bool {
    let up = title.to_ascii_uppercase();
    for tok in up.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(
            tok,
            "CAM" | "HDCAM" | "CAMRIP" | "TS" | "HDTS" | "TELESYNC" | "TC" | "TELECINE"
        ) {
            return true;
        }
    }
    false
}

fn parse_quality(name_field: &str, title: &str) -> (String, String) {
    let combined = format!("{name_field} {title}").to_ascii_lowercase();
    let res = if combined.contains("2160p") || combined.contains("4k") || combined.contains("uhd") {
        "4K".to_string()
    } else if combined.contains("1080p") {
        "1080p".to_string()
    } else if combined.contains("720p") {
        "720p".to_string()
    } else if combined.contains("480p") {
        "480p".to_string()
    } else {
        String::new()
    };
    let mut hdr_parts = Vec::new();
    if combined.contains("dv") || combined.contains("dovi") || combined.contains("dolby vision") {
        hdr_parts.push("DV");
    }
    if combined.contains("hdr10+") {
        hdr_parts.push("HDR10+");
    } else if combined.contains("hdr") {
        hdr_parts.push("HDR");
    }
    (res, hdr_parts.join(" · "))
}

fn parse_meta_line(title_field: &str) -> (u32, String, u64, String) {
    let mut seeders = 0u32;
    let mut size_text = String::new();
    let mut size_bytes = 0u64;
    let mut source = String::new();
    for line in title_field.lines().skip(1) {
        if let Some(after) = line.split('👤').nth(1) {
            if let Some(tok) = after.split_whitespace().next() {
                seeders = tok.parse().unwrap_or(seeders);
            }
        }
        if let Some(after) = line.split('💾').nth(1) {
            let mut it = after.split_whitespace();
            if let (Some(num), Some(unit)) = (it.next(), it.next()) {
                size_text = format!("{num} {unit}");
                size_bytes = parse_size_bytes(num, unit);
            }
        }
        if let Some(after) = line.split("⚙️").nth(1).or_else(|| line.split('⚙').nth(1)) {
            let s = after.trim();
            if !s.is_empty() {
                source = s.to_string();
            }
        }
    }
    (seeders, size_text, size_bytes, source)
}

fn parse_size_bytes(num: &str, unit: &str) -> u64 {
    let Ok(v) = num.parse::<f64>() else {
        return 0;
    };
    let mult = match unit.to_ascii_uppercase().as_str() {
        "TB" | "TIB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        "MB" | "MIB" => 1024.0 * 1024.0,
        "KB" | "KIB" => 1024.0,
        _ => 1.0,
    };
    (v * mult).max(0.0) as u64
}

fn res_rank(res: &str) -> u8 {
    match res {
        "4K" => 4,
        "1080p" => 3,
        "720p" => 2,
        "480p" => 1,
        _ => 0,
    }
}

/// One look at a single position (about a third of the way in) for black bars, on a frame
/// stored at about 16:9. Returns the measured picture ratio and the second it was taken at.
/// A frame stored wider than that already shows its shape, so it gets no look.
fn spot_ratio(film: &mut dyn Demuxer, media: &Value) -> Option<(f64, f64)> {
    let (w, h) = (media.n("w"), media.n("h"));
    if w <= 0.0 || h <= 0.0 || w / h > 1.86 {
        return None;
    }
    let dur = media.n("dur");
    let at = if dur > 600.0 {
        (dur / 3.0).floor()
    } else {
        300.0
    };
    let said = crate::pictures::making::crop_at(film, shared::Us::from_secs(at as i64))?;
    Some((parse_cropdetect(&said)?, at))
}

/// The last `crop=W:H:X:Y` ffmpeg's cropdetect printed, as a width-to-height ratio.
fn parse_cropdetect(stderr: &str) -> Option<f64> {
    stderr
        .split_whitespace()
        .rev()
        .filter_map(|tok| tok.strip_prefix("crop="))
        .filter_map(|rest| {
            let mut parts = rest.split(':');
            let cw = parts.next()?.parse::<f64>().ok()?;
            let ch = parts.next()?.parse::<f64>().ok()?;
            (cw > 0.0 && ch > 0.0).then(|| cw / ch)
        })
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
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
    fn no_new_link_in_an_outage_is_not_a_refusal() {
        let ask = |base: String| TorBox::with_base(base, "test-key".into()).new_link(10, 2);
        let says = |body: &str| {
            spawn_once(format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ))
        };
        let nobody = "http://127.0.0.1:1".to_string();
        assert!(matches!(ask(nobody), Err(NoLink::OutOfReach(_))));
        let page = says("<html>502 Bad Gateway</html>");
        assert!(matches!(ask(page), Err(NoLink::OutOfReach(_))));
        let no = says(r#"{"success":false,"detail":"not found"}"#);
        assert!(matches!(ask(no), Err(NoLink::Refused(_))));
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

    /// A pretend TorBox with one ready release, whose file it serves itself. Remembers what it
    /// was asked for.
    fn one_release(file: Vec<u8>, hash: &str) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let (size, link, log) = (file.len(), format!("{base}/film.mkv"), asked.clone());
        let torrent = format!(
            r#"{{"id":7,"name":"Film","hash":"{hash}","size":{size},"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{{"id":3,"name":"Film/film.mkv","short_name":"film.mkv","size":{size}}}]}}"#
        );
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let (mut s, file, log) = (s.unwrap(), file.clone(), log.clone());
                let (link, torrent) = (link.clone(), torrent.clone());
                std::thread::spawn(move || {
                    let mut ask = Vec::new();
                    let mut byte = [0u8; 1];
                    while !ask.ends_with(b"\r\n\r\n") && s.read(&mut byte).unwrap_or(0) == 1 {
                        ask.push(byte[0]);
                    }
                    let ask = String::from_utf8_lossy(&ask).into_owned();
                    let path = ask.split_whitespace().nth(1).unwrap_or("").to_string();
                    let length = |l: &str| {
                        let (name, v) = l.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    };
                    let mut body = vec![0u8; ask.lines().find_map(length).unwrap_or(0)];
                    let _ = s.read_exact(&mut body);
                    let body = String::from_utf8_lossy(&body).into_owned();
                    log.lock().unwrap().push(format!("{path} {body}"));
                    if path == "/film.mkv" {
                        let range = ask.to_ascii_lowercase();
                        let range = range.split("range: bytes=").nth(1).unwrap_or("0-");
                        let mut ends = range.split(['-', '\r']);
                        let from: usize = ends.next().unwrap().parse().unwrap();
                        let last = ends.next().and_then(|n| n.parse().ok());
                        let to = last.map_or(size, |n: usize| (n + 1).min(size));
                        let _ = write!(
                            s,
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{size}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            to - 1,
                            to - from
                        );
                        let _ = s.write_all(&file[from..to]);
                        return;
                    }
                    let data = if path.contains("createtorrent") {
                        r#"{"torrent_id":7}"#.to_string()
                    } else if path.contains("requestdl") {
                        format!("\"{link}\"")
                    } else {
                        torrent
                    };
                    let reply = format!(r#"{{"success":true,"data":{data}}}"#);
                    let _ = write!(
                        s,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                });
            }
        });
        (base, asked)
    }

    /// Ten seconds of a 2.39:1 picture inside a 16:9 frame, 10-bit as HDR films are.
    fn letterboxed() -> Option<Vec<u8>> {
        let at = std::env::temp_dir().join(format!("letterboxed-{}.mkv", std::process::id()));
        let made = Command::new(crate::playing::audio_decode::ffmpeg())
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1280x536:rate=24:duration=10",
            ])
            .args(["-vf", "pad=1280:720:0:92:black"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p10le", "-g", "24"])
            .arg(&at)
            .status();
        let film = made.is_ok_and(|s| s.success()).then(|| std::fs::read(&at));
        let _ = std::fs::remove_file(&at);
        film?.ok()
    }

    #[test]
    fn a_release_is_looked_into_and_leaves_the_account_again() {
        let Some(film) = letterboxed() else {
            eprintln!("skipped: no ffmpeg that can make the film");
            return;
        };
        let hash = "abababababababababababababababababababab";
        let (base, asked) = one_release(film, hash);
        let mut tb = TorBox::new("made-up-key".into());
        tb.base = base;
        let tb = Arc::new(tb);
        let release = Release {
            hash: hash.into(),
            title: "Film".into(),
            filename: "film.mkv".into(),
            resolution: String::new(),
            hdr: String::new(),
            size_text: String::new(),
            size_bytes: 0,
            seeders: 0,
            source: String::new(),
            cached: true,
        };
        let (media, spot) = tb.probe_release(&release, &HashSet::new(), true).unwrap();
        assert_eq!((media.n("w"), media.n("h")), (1280.0, 720.0));
        let (ratio, _) = spot.expect("the black bars are measured");
        assert!((ratio - 1280.0 / 536.0).abs() < 0.03, "{ratio}");
        assert!(!tb.is_probing(hash));
        let asked = asked.lock().unwrap();
        let last = asked.last().unwrap();
        assert!(
            last.contains("controltorrent") && last.contains("delete"),
            "{asked:?}"
        );
        drop(asked);

        // One that is in the account already stays there.
        let (base, asked) = one_release(letterboxed().unwrap(), hash);
        let mut tb = TorBox::new("made-up-key".into());
        tb.base = base;
        let owned = HashSet::from([hash.to_string()]);
        let (_, spot) = Arc::new(tb).probe_release(&release, &owned, false).unwrap();
        assert!(spot.is_none());
        assert!(!asked
            .lock()
            .unwrap()
            .iter()
            .any(|a| a.contains("controltorrent")));
    }

    #[test]
    fn cropdetect_reads_the_last_measurement() {
        let err = "[Parsed_cropdetect_0] x1:0 crop=3840:1600:0:280\n[Parsed_cropdetect_0] crop=3840:2160:0:0";
        assert_eq!(parse_cropdetect(err), Some(3840.0 / 2160.0));
        assert_eq!(parse_cropdetect("nothing here"), None);
    }
}
