//! TorBox cloud-torrent client: the account's files, links to stream them, and release search.
//!
//! API calls go through `curl` with `--config -` on stdin so API keys never appear in process
//! listings, matching `probe.rs` and `tmdb.rs`. Playing a file is Core Player's own network
//! reader (`coreplayer::io::HttpSource`) on the link TorBox hands out, renewed when it expires.

use crate::catalog::{ext, write_atomic_private, VIDEO_EXT};
use crate::json::{self, Value};
use crate::names::guess_release;
use crate::tmdb::Tmdb;
use crate::watch::Watch;
use coreplayer::error::{Error as CpError, Result as CpResult};
use coreplayer::io::{
    CacheKey, CacheManager, CachedFile, HttpOptions, HttpSource, ReadTier, Renew, Source,
};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_BASE: &str = "https://api.torbox.app";
const TORRENTIO_BASE: &str = "https://torrentio.strem.fun";
const DEEPSEEK_CHAT_URL: &str = "https://api.deepseek.com/chat/completions";
const DEEPSEEK_MODEL: &str = "deepseek-flash";
const DEFAULT_PICK_PREF: &str = "4K IMAX / HDR / DV WEB-DL with great bitrate, not overkill (~12-38 GB preferred over 70-95 GB Remux), instant cached on TorBox";
const API_TIMEOUT_SECS: &str = "25";
const DEEPSEEK_TIMEOUT_SECS: &str = "120";
/// One stream's blocks: the size the engine's demuxers read in.
const STREAM_BLOCK: usize = 256 << 10;
/// Bytes one stream keeps in memory: read-ahead plus what was just played.
const STREAM_CACHE_BYTES: usize = 48 << 20;
/// How far one stream reads ahead once playing is under way.
const STREAM_READ_AHEAD: usize = 20 << 20;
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
pub struct SmartPick {
    pub hash: String,
    pub label: String,
    pub reason: String,
}

impl SmartPick {
    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("hash", self.hash.as_str());
        o.push("label", self.label.as_str());
        o.push("reason", self.reason.as_str());
        o
    }
}

#[derive(Clone, Debug)]
pub struct CuratedPick {
    pub rank: u32,
    pub badge: String,
    pub score: u32,
    pub verdict: String,
    pub pros: Vec<String>,
    pub caveat: String,
    pub release: Release,
    pub probed: bool,
    pub media: Option<Value>,
}

impl CuratedPick {
    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("rank", self.rank as i64);
        o.push("badge", self.badge.as_str());
        o.push("score", self.score as i64);
        o.push("verdict", self.verdict.as_str());
        o.push(
            "pros",
            Value::Arr(self.pros.iter().map(|s| Value::from(s.as_str())).collect()),
        );
        if !self.caveat.is_empty() {
            o.push("caveat", self.caveat.as_str());
        }
        o.push("release", self.release.to_json());
        o.push("probed", self.probed);
        if let Some(ref m) = self.media {
            o.push("media", m.clone());
        }
        o
    }
}

#[derive(Clone, Debug, Default)]
pub struct MasteringBrief {
    pub imax_status: String,
    pub best_official_master: String,
    pub fake_warning: String,
}

impl MasteringBrief {
    fn is_empty(&self) -> bool {
        self.imax_status.is_empty()
            && self.best_official_master.is_empty()
            && self.fake_warning.is_empty()
    }

    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        if !self.imax_status.is_empty() {
            o.push("imax_status", self.imax_status.as_str());
        }
        if !self.best_official_master.is_empty() {
            o.push("best_official_master", self.best_official_master.as_str());
        }
        if !self.fake_warning.is_empty() {
            o.push("fake_warning", self.fake_warning.as_str());
        }
        o
    }
}

#[derive(Clone, Debug)]
pub struct CuratedResult {
    pub summary: String,
    pub mastering: MasteringBrief,
    pub probed_count: usize,
    pub picks: Vec<CuratedPick>,
}

impl CuratedResult {
    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("summary", self.summary.as_str());
        if !self.mastering.is_empty() {
            o.push("mastering", self.mastering.to_json());
        }
        o.push("probed_count", self.probed_count as i64);
        o.push(
            "picks",
            Value::Arr(self.picks.iter().map(CuratedPick::to_json).collect()),
        );
        o
    }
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
    gate: crate::activity::ActivityGate,
    cache: Option<Arc<CacheManager>>,
}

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
    deepseek_key: Mutex<Option<String>>,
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
            deepseek_key: Mutex::new(None),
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
            DEEPSEEK_CHAT_URL,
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

    /// Uses DeepSeek to curate the top 2–3 video releases matching the user's preference.
    pub fn smart_pick(
        &self,
        title: &str,
        year: i32,
        preference: &str,
        releases: &[Release],
    ) -> Result<Vec<SmartPick>, String> {
        let key = self
            .deepseek_key
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or_else(|| "DeepSeek is not configured (set DEEPSEEK_KEY)".to_string())?;
        if releases.is_empty() {
            return Ok(Vec::new());
        }
        let pref = if preference.trim().is_empty() {
            DEFAULT_PICK_PREF
        } else {
            preference.trim()
        };
        let mut cands = Value::Arr(Vec::new());
        let mut valid_hashes = HashSet::new();
        if let Value::Arr(ref mut arr) = cands {
            for r in releases.iter().take(35) {
                valid_hashes.insert(r.hash.clone());
                let mut o = Value::obj();
                o.push("hash", r.hash.as_str());
                o.push("cached", r.cached);
                o.push("res", r.resolution.as_str());
                o.push("hdr", r.hdr.as_str());
                o.push("size", r.size_text.as_str());
                o.push("seeds", r.seeders as i64);
                o.push("source", r.source.as_str());
                o.push(
                    "file",
                    if r.filename.is_empty() {
                        r.title.as_str()
                    } else {
                        r.filename.as_str()
                    },
                );
                arr.push(o);
            }
        }
        let sys_prompt = "You are a media release curator for a 4K HDR home-cinema server. \
Pick the best 2 to 3 distinct video releases for the user's preference from the provided candidates. \
Strongly prefer cached=true (instant on TorBox), clean high-bitrate WEB-DL/IMAX/HDR/DV releases with English or multi audio, and avoid bloated 70-100 GB Remuxes unless requested or no good WEB-DL exists. \
Give each pick a short label (e.g. 'Best Balance', 'IMAX 4K Pick', 'Compact 4K', 'Max Quality') and a crisp 1-sentence reason. \
NEVER invent hashes — only use exact hashes from the candidate list. \
Respond ONLY with JSON: {\"picks\":[{\"hash\":\"...\",\"label\":\"...\",\"reason\":\"...\"}]}";
        let user_prompt = format!(
            "Title: {title}{}\nPreference: {pref}\nCandidates:\n{}",
            if year > 0 {
                format!(" ({year})")
            } else {
                String::new()
            },
            cands.to_json()
        );
        let mut sys_msg = Value::obj();
        sys_msg.push("role", "system");
        sys_msg.push("content", sys_prompt);
        let mut usr_msg = Value::obj();
        usr_msg.push("role", "user");
        usr_msg.push("content", user_prompt);
        let mut rf = Value::obj();
        rf.push("type", "json_object");
        let mut body = Value::obj();
        body.push("model", DEEPSEEK_MODEL);
        body.push("temperature", 0.2);
        body.push("response_format", rf);
        body.push("messages", Value::Arr(vec![sys_msg, usr_msg]));

        let raw = curl_request_timeout(
            DEEPSEEK_CHAT_URL,
            "POST",
            Some(&key),
            None,
            Some(&body.to_json()),
            DEEPSEEK_TIMEOUT_SECS,
        )?;
        parse_deepseek_picks(&raw, &valid_hashes)
    }

    /// 3-stage high-precision curator:
    /// 1. Selects up to 4 diverse cached finalists (4K IMAX/HDR WEB-DL sweet spot, compact 4K/1080p,
    ///    and reference Remux).
    /// 2. Probes each finalist's real MKV/MP4 header (~1.4 MB in parallel) via TorBox + `probe.rs`
    ///    and immediately cleans up any temporary TorBox entries.
    /// 3. Feeds the real verified technical specs (codec, 10-bit, DV profile, real Mb/s bitrate,
    ///    every audio track & language, subtitles) to `deepseek-v4-pro` to produce a scored
    ///    comparison chart of the top 2–3 releases.
    pub fn curate_releases(
        self: &Arc<TorBox>,
        title: &str,
        year: i32,
        note: &str,
        releases: &[Release],
    ) -> Result<CuratedResult, String> {
        let key = self
            .deepseek_key
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or_else(|| "DeepSeek is not configured (set DEEPSEEK_KEY)".to_string())?;
        if releases.is_empty() {
            return Ok(CuratedResult {
                summary: "No releases found to analyze.".into(),
                mastering: MasteringBrief::default(),
                probed_count: 0,
                picks: Vec::new(),
            });
        }

        let finalists = select_probe_finalists(releases);
        let existing_hashes: HashSet<String> = self
            .my_list()
            .unwrap_or_else(|_| self.list_cached())
            .into_iter()
            .map(|t| t.hash.to_ascii_lowercase())
            .collect();

        // Probe the top 4 cached finalists in parallel (~1-2s total).
        let probed_list: Vec<(Release, Option<Value>)> = std::thread::scope(|s| {
            let handles: Vec<_> = finalists
                .iter()
                .map(|r| {
                    let tb = Arc::clone(self);
                    let rel = r.clone();
                    let ex = &existing_hashes;
                    s.spawn(move || {
                        let media = tb.probe_cached_release(&rel, ex);
                        (rel, media)
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        // Refresh list cache cleanly after temporary probe cleanups.
        self.invalidate_list();

        let probed_count = probed_list.iter().filter(|(_, m)| m.is_some()).count();
        let mut by_hash: HashMap<String, (Release, Option<Value>)> = HashMap::new();
        let mut payload_arr = Vec::new();
        for (r, m) in &probed_list {
            by_hash.insert(r.hash.clone(), (r.clone(), m.clone()));
            payload_arr.push(curate_candidate_json(r, m.as_ref()));
        }
        // Only include unprobed fallback candidates if fewer than 2 finalists probed cleanly.
        if probed_count < 2 {
            for r in releases.iter().filter(|r| r.cached).take(8) {
                if payload_arr.len() >= 6 {
                    break;
                }
                if by_hash.contains_key(&r.hash) {
                    continue;
                }
                by_hash.insert(r.hash.clone(), (r.clone(), None));
                payload_arr.push(curate_candidate_json(r, None));
            }
        }

        let sys_prompt = "You are a senior home-cinema video mastering engineer curating releases for a 4K HDR / Dolby Vision TV streaming server (Media Core).\n\
You are given REAL probed MKV/MP4 header telemetry (`probed_media`: actual resolution `w`x`h`, `active_frame` from real cropdetect/dimensions, codec, bit depth, exact HDR/Dolby Vision profile, real Mb/s bitrate, EVERY audio track + language in exact track order, and embedded subtitles) for the top cached finalists.\n\
\n\
PART 1 — OFFICIAL MASTERING & IMAX DEEP BRIEF (`mastering`):\n\
Using your knowledge of official home-video masters (4K UHD Blu-Ray, Disney+ IMAX Enhanced, Apple TV+, 3D Blu-Ray, theatrical open matte), honestly answer:\n\
- `imax_status`: Does an official IMAX / Expanded Aspect Ratio / Open Matte version exist for this movie? State clearly whether it is 100% full-movie IMAX, shifting IMAX scenes only (and approx. how much / which platform), or strictly 2.39:1/1.85:1 with NO official IMAX.\n\
- `best_official_master`: Compare the official 4K UHD Blu-Ray vs streaming WEB-DL (e.g. Disney+ IMAX Enhanced / Apple TV+) and mention if Hybrid muxes combine the best video (IMAX + DV) with lossless Blu-Ray audio.\n\
- `fake_warning`: Call out any fake/cropped traps (e.g. 3840x1600 files labeled 'IMAX' that physically have zero expanded vertical pixels, letterboxed 2.39:1 inside 16:9, or unofficial zoomed crops).\n\
\n\
PART 2 — STRICT GRADING RUBRIC (100 points) FOR THE PROBED CANDIDATES:\n\
1. Picture, Aspect Ratio & HDR/DV Compatibility (35 pts): Prefer verified 4K (3840x2160 or 3840x2024 IMAX) HEVC 10-bit with Dolby Vision 8.1, HDR10+, or HDR10. Cross-check `probed_media.active_frame` against the filename! Penalize files claiming 'IMAX' when `active_frame` shows cropped 2.40:1 or letterboxed 2.39:1, and penalize Dolby Vision Profile 5 without HDR10 fallback.\n\
2. Bitrate Efficiency vs Bloat (25 pts): Sweet spot is ~15-38 Mb/s 4K WEB-DL or high-bitrate encode (~12-40 GB). A 75-95 GB Remux rarely gives proportional visual gain over a strong 20-35 GB 4K WEB-DL/IMAX encode — rank the well-balanced high-bitrate WEB-DL #1 unless the WEB-DL is starved (<12 Mb/s) or the user explicitly asks for Remux.\n\
3. Verified English Audio & Track Hygiene (25 pts): Inspect `probed_media.tracks` carefully! Prefer native English TrueHD Atmos / DTS-HD MA / DD+ Atmos / DD+ 5.1 as track #1 (default). If Russian/foreign dubs are Track #1 with English buried later, warn explicitly in `caveat` and prefer a clean English-default release when quality is comparable.\n\
4. Subtitles & Instant Availability (15 pts): Reward verified embedded English subtitles (`probed_media.subs`) and `cached: true`.\n\
\n\
OUTPUT RULES:\n\
- Pick the best 2 to 3 distinct releases, ranked 1 (Best Overall), 2 (Runner-up / Alternative), 3 (Optional 3rd distinct tier like Max Quality Remux or Compact).\n\
- Cite exact verified numbers from `probed_media` (`mbps`, `hdr`, `active_frame`, `tracks`, `subs`). Never invent specs or hashes.\n\
- Return ONLY valid JSON matching this exact schema:\n\
{\"summary\":\"One crisp sentence explaining the #1 recommendation.\",\"mastering\":{\"imax_status\":\"...\",\"best_official_master\":\"...\",\"fake_warning\":\"...\"},\"picks\":[{\"rank\":1,\"hash\":\"exact-40-char-hash\",\"badge\":\"Best Overall\",\"score\":94,\"verdict\":\"One sharp comparative sentence explaining why this wins.\",\"pros\":[\"Verified Dolby Vision 8.1 at 24.8 Mb/s\",\"Verified 3840x2160 active frame\"],\"caveat\":\"Optional honest warning or empty string\"}]}";

        let user_note = note.trim();
        let user_prompt = format!(
            "Movie: {title}{}\n{}\nCandidates (probed finalists first):\n{}",
            if year > 0 {
                format!(" ({year})")
            } else {
                String::new()
            },
            if user_note.is_empty() {
                "User preference: Best quality-to-size sweet spot (4K IMAX / HDR / DV WEB-DL with strong bitrate, not bloated 80 GB Remux unless clearly necessary, English audio + subs)."
                    .to_string()
            } else {
                format!("User preference override: {user_note}")
            },
            Value::Arr(payload_arr).to_json()
        );

        let mut sys_msg = Value::obj();
        sys_msg.push("role", "system");
        sys_msg.push("content", sys_prompt);
        let mut usr_msg = Value::obj();
        usr_msg.push("role", "user");
        usr_msg.push("content", user_prompt);
        let mut rf = Value::obj();
        rf.push("type", "json_object");
        let mut thinking = Value::obj();
        thinking.push("type", "enabled");
        let mut body = Value::obj();
        body.push("model", DEEPSEEK_MODEL);
        body.push("thinking", thinking);
        body.push("reasoning_effort", "high");
        body.push("response_format", rf);
        body.push("messages", Value::Arr(vec![sys_msg, usr_msg]));

        let raw = curl_request_timeout(
            DEEPSEEK_CHAT_URL,
            "POST",
            Some(&key),
            None,
            Some(&body.to_json()),
            DEEPSEEK_TIMEOUT_SECS,
        )?;
        parse_curated_result(&raw, &by_hash, probed_count)
    }

    /// Temporarily adds a cached release to TorBox (using `add_only_if_cached=true`), probes its
    /// first ~1.4 MB MKV/MP4 header via `crate::probe::probe`, and deletes the temporary torrent
    /// immediately if it wasn't already in the user's TorBox cloud.
    fn probe_cached_release(
        self: &Arc<TorBox>,
        r: &Release,
        existing_hashes: &HashSet<String>,
    ) -> Option<Value> {
        let already_owned = existing_hashes.contains(&r.hash);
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
        struct TempGuard<'a> {
            tb: &'a TorBox,
            tid: u64,
            delete_on_drop: bool,
        }
        impl Drop for TempGuard<'_> {
            fn drop(&mut self) {
                if self.delete_on_drop && self.tid > 0 {
                    let _ = self.tb.delete_torrent(self.tid);
                }
            }
        }
        let _guard = TempGuard {
            tb: self.as_ref(),
            tid,
            delete_on_drop: !already_owned,
        };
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
        let mut media = probed.get("media").cloned()?;
        if let Some(frame_note) = detect_active_frame(&dl_url, &media) {
            media.set("active_frame", frame_note);
        }
        Some(media)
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

    /// `load` against another API address (offline tests).
    pub fn load_with_base(
        explicit: Option<String>,
        state: Option<&Path>,
        base: Option<String>,
    ) -> Option<Arc<TorBox>> {
        let tb = TorBox::load(explicit, state)?;
        let Some(base) = base.filter(|b| !b.trim().is_empty()) else {
            return Some(tb);
        };
        let mut tb = Arc::try_unwrap(tb).ok()?;
        tb.base = base.trim_end_matches('/').to_string();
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
        let url = if is_show {
            let s = season.max(1);
            let e = episode.max(1);
            format!("{TORRENTIO_BASE}/stream/series/{imdb}:{s}:{e}.json")
        } else {
            format!("{TORRENTIO_BASE}/stream/movie/{imdb}.json")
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

/// The id the engine knows a TorBox file by: `torbox/<torrent_id>/<file_id>`.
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

fn parse_deepseek_picks(
    bytes: &[u8],
    valid_hashes: &HashSet<String>,
) -> Result<Vec<SmartPick>, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "DeepSeek returned non-UTF-8")?;
    let root = json::parse(text).map_err(|e| format!("DeepSeek returned invalid JSON: {e}"))?;
    if let Some(err) = root.get("error") {
        let msg = err.s("message");
        if !msg.is_empty() {
            return Err(format!("DeepSeek error: {msg}"));
        }
    }
    let content = root
        .get("choices")
        .and_then(|c| c.arr().first())
        .and_then(|c| c.get("message"))
        .map(|m| m.s("content"))
        .unwrap_or("")
        .trim();
    if content.is_empty() {
        return Err("DeepSeek returned an empty response".into());
    }
    let clean = content
        .strip_prefix("```json")
        .or_else(|| content.strip_prefix("```"))
        .unwrap_or(content)
        .trim()
        .strip_suffix("```")
        .unwrap_or(content)
        .trim();
    let parsed =
        json::parse(clean).map_err(|e| format!("DeepSeek pick JSON failed to parse: {e}"))?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(arr) = parsed.get("picks") {
        for p in arr.arr() {
            let hash = p.s("hash").trim().to_ascii_lowercase();
            if !valid_hashes.contains(&hash) || !seen.insert(hash.clone()) {
                continue;
            }
            let label = p.s("label").trim();
            let reason = p.s("reason").trim();
            out.push(SmartPick {
                hash,
                label: if label.is_empty() {
                    "Smart Pick".into()
                } else {
                    label.to_string()
                },
                reason: reason.to_string(),
            });
            if out.len() >= 3 {
                break;
            }
        }
    }
    Ok(out)
}

/// Selects up to 4 diverse cached finalists for real ~1.4 MB MKV/MP4 header probing:
/// 2 sweet-spot 4K WEB-DL / IMAX / HDR releases (10–45 GB, favoring English-titled releases),
/// 1 compact 4K/1080p encode (3–15 GB), and 1 reference high-bitrate/Remux (45–105 GB).
fn select_probe_finalists(releases: &[Release]) -> Vec<Release> {
    const GIB: u64 = 1024 * 1024 * 1024;
    let is_cyrillic = |s: &str| s.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let is_remux = |r: &Release| {
        let up = format!("{} {}", r.title, r.filename).to_ascii_uppercase();
        up.contains("REMUX")
    };
    let is_imax = |r: &Release| {
        let up = format!("{} {}", r.title, r.filename).to_ascii_uppercase();
        up.contains("IMAX")
    };
    let is_pack = |r: &Release| {
        let up = format!("{} {}", r.title, r.filename).to_ascii_uppercase();
        up.contains("COLLECTION") || up.contains("TRILOGY") || r.size_bytes > 110 * GIB
    };
    let sweet_score = |r: &Release| -> i64 {
        let mut s = r.seeders as i64;
        if !is_cyrillic(&r.title) && !is_cyrillic(&r.filename) {
            s += 500;
        }
        if is_imax(r) {
            s += 250;
        }
        if !r.hdr.is_empty() {
            s += 150;
        }
        if r.title.to_ascii_uppercase().contains("WEB-DL")
            || r.filename.to_ascii_uppercase().contains("WEB-DL")
        {
            s += 120;
        }
        s
    };

    let cached: Vec<&Release> = releases
        .iter()
        .filter(|r| r.cached && !is_pack(r))
        .collect();
    let mut picked: Vec<Release> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    fn push_one(picked: &mut Vec<Release>, seen: &mut HashSet<String>, cand: Option<&Release>) {
        if let Some(r) = cand {
            if picked.len() < 4 && seen.insert(r.hash.clone()) {
                picked.push(r.clone());
            }
        }
    }

    // 1 & 2: Top two 4K sweet-spot WEB-DL / encodes (10–45 GB, non-Remux).
    let mut sweet: Vec<&Release> = cached
        .iter()
        .copied()
        .filter(|r| {
            r.resolution == "4K"
                && !is_remux(r)
                && r.size_bytes >= 10 * GIB
                && r.size_bytes <= 45 * GIB
        })
        .collect();
    sweet.sort_by_key(|r| std::cmp::Reverse(sweet_score(r)));
    push_one(&mut picked, &mut seen, sweet.first().copied());
    push_one(&mut picked, &mut seen, sweet.get(1).copied());

    // 3: Best compact 4K or 1080p encode (3–15 GB).
    let mut compact: Vec<&Release> = cached
        .iter()
        .copied()
        .filter(|r| {
            !seen.contains(&r.hash)
                && matches!(r.resolution.as_str(), "4K" | "1080p")
                && r.size_bytes >= 3 * GIB
                && r.size_bytes <= 15 * GIB
        })
        .collect();
    compact.sort_by_key(|r| {
        std::cmp::Reverse(sweet_score(r) + if r.resolution == "4K" { 200 } else { 0 })
    });
    push_one(&mut picked, &mut seen, compact.first().copied());

    // 4: Best reference Remux / high-bitrate 4K (>45 GB) for honest comparison.
    let mut ref_hi: Vec<&Release> = cached
        .iter()
        .copied()
        .filter(|r| !seen.contains(&r.hash) && r.resolution == "4K" && r.size_bytes > 45 * GIB)
        .collect();
    ref_hi.sort_by_key(|r| std::cmp::Reverse(sweet_score(r)));
    push_one(&mut picked, &mut seen, ref_hi.first().copied());

    // Backfill up to 4 from any remaining cached releases.
    for r in cached {
        if picked.len() >= 4 {
            break;
        }
        if seen.insert(r.hash.clone()) {
            picked.push(r.clone());
        }
    }
    picked
}

fn curate_candidate_json(r: &Release, media: Option<&Value>) -> Value {
    let mut o = Value::obj();
    o.push("hash", r.hash.as_str());
    o.push("cached", r.cached);
    o.push("size", r.size_text.as_str());
    o.push("seeds", r.seeders as i64);
    o.push("source", r.source.as_str());
    o.push(
        "file",
        if r.filename.is_empty() {
            r.title.as_str()
        } else {
            r.filename.as_str()
        },
    );
    o.push("probed", media.is_some());
    if let Some(m) = media {
        o.push("probed_media", m.clone());
    } else {
        o.push("res_guess", r.resolution.as_str());
        o.push("hdr_guess", r.hdr.as_str());
    }
    o
}

/// Determines the true active frame geometry of a probed release:
/// - Cropped scope containers (e.g. 3840x1600, ratio > 2.05) return instantly (0 ms).
/// - True 1.90:1 IMAX containers (e.g. 3840x2024) return instantly (0 ms).
/// - 16:9 containers (e.g. 3840x2160) run a fast single-point `ffmpeg cropdetect` sample
///   at ~35% into the film to prove whether the image is expanded 1.78:1/1.90:1 or letterboxed 2.39:1.
fn detect_active_frame(url: &str, media: &Value) -> Option<String> {
    let w = media.n("w") as u32;
    let h = media.n("h") as u32;
    if w == 0 || h == 0 {
        return None;
    }
    let coded_ar = w as f64 / h as f64;
    if coded_ar > 2.05 {
        return Some(format!(
            "{w}x{h} ({coded_ar:.2}:1 cropped scope — no IMAX vertical pixels)"
        ));
    }
    if coded_ar >= 1.86 {
        return Some(format!("{w}x{h} ({coded_ar:.2}:1 expanded IMAX container)"));
    }
    // 16:9 container (e.g. 3840x2160): sample active pixels at ~35% duration via ffmpeg cropdetect.
    let dur = media.n("dur");
    let seek_secs = if dur > 600.0 {
        (dur * 0.35) as u64
    } else {
        300
    };
    let out = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-nostdin",
            "-rw_timeout",
            "7000000",
            "-ss",
            &seek_secs.to_string(),
            "-i",
            url,
            "-frames:v",
            "5",
            "-vf",
            "cropdetect=24:2:0",
            "-f",
            "null",
            "-",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut active = None;
    for tok in stderr.split_whitespace() {
        if let Some(rest) = tok.strip_prefix("crop=") {
            let mut parts = rest.split(':');
            if let (Some(cw), Some(ch)) = (
                parts.next().and_then(|s| s.parse::<u32>().ok()),
                parts.next().and_then(|s| s.parse::<u32>().ok()),
            ) {
                if cw > 0 && ch > 0 {
                    active = Some((cw, ch));
                }
            }
        }
    }
    if let Some((cw, ch)) = active {
        let ar = cw as f64 / ch as f64;
        if ar > 2.10 {
            Some(format!(
                "{w}x{h} container · Letterboxed {cw}x{ch} ({ar:.2}:1 scope at 35%)"
            ))
        } else {
            Some(format!(
                "{w}x{h} · Verified expanded {cw}x{ch} ({ar:.2}:1 active frame)"
            ))
        }
    } else {
        Some(format!("{w}x{h} ({coded_ar:.2}:1 container)"))
    }
}

fn parse_curated_result(
    bytes: &[u8],
    by_hash: &HashMap<String, (Release, Option<Value>)>,
    probed_count: usize,
) -> Result<CuratedResult, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "DeepSeek returned non-UTF-8")?;
    let root = json::parse(text).map_err(|e| format!("DeepSeek returned invalid JSON: {e}"))?;
    if let Some(err) = root.get("error") {
        let msg = err.s("message");
        if !msg.is_empty() {
            return Err(format!("DeepSeek error: {msg}"));
        }
    }
    let content = root
        .get("choices")
        .and_then(|c| c.arr().first())
        .and_then(|c| c.get("message"))
        .map(|m| m.s("content"))
        .unwrap_or("")
        .trim();
    if content.is_empty() {
        return Err("DeepSeek returned an empty response".into());
    }
    let clean = content
        .strip_prefix("```json")
        .or_else(|| content.strip_prefix("```"))
        .unwrap_or(content)
        .trim()
        .strip_suffix("```")
        .unwrap_or(content)
        .trim();
    let parsed =
        json::parse(clean).map_err(|e| format!("DeepSeek curate JSON failed to parse: {e}"))?;
    let summary = parsed.s("summary").trim().to_string();
    let mastering = parsed
        .get("mastering")
        .map(|m| MasteringBrief {
            imax_status: m.s("imax_status").trim().to_string(),
            best_official_master: m.s("best_official_master").trim().to_string(),
            fake_warning: m.s("fake_warning").trim().to_string(),
        })
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let mut picks = Vec::new();
    if let Some(arr) = parsed.get("picks") {
        for (i, p) in arr.arr().iter().enumerate() {
            let hash = p.s("hash").trim().to_ascii_lowercase();
            let Some((rel, media)) = by_hash.get(&hash) else {
                continue;
            };
            if !seen.insert(hash) {
                continue;
            }
            let raw_rank = p.n("rank") as u32;
            let rank = if raw_rank == 0 {
                (i + 1).min(3) as u32
            } else {
                raw_rank.clamp(1, 3)
            };
            let badge = p.s("badge").trim();
            let score = (p.n("score") as u32).clamp(1, 100);
            let verdict = p.s("verdict").trim().to_string();
            let caveat = p.s("caveat").trim().to_string();
            let pros: Vec<String> = p
                .get("pros")
                .map(Value::arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(|x| x.str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .take(4)
                .collect();
            picks.push(CuratedPick {
                rank,
                badge: if badge.is_empty() {
                    format!("Pick #{rank}")
                } else {
                    badge.to_string()
                },
                score,
                verdict,
                pros,
                caveat,
                release: rel.clone(),
                probed: media.is_some(),
                media: media.clone(),
            });
            if picks.len() >= 3 {
                break;
            }
        }
    }
    picks.sort_by_key(|p| p.rank);
    Ok(CuratedResult {
        summary,
        mastering,
        probed_count,
        picks,
    })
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
    fn deepseek_pick_parser_validates_hashes_and_strips_fences() {
        let valid: HashSet<String> = [
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        ]
        .into_iter()
        .collect();
        let resp = br#"{"choices":[{"message":{"content":"```json\n{\"picks\":[{\"hash\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"label\":\"Best Balance\",\"reason\":\"4K IMAX HDR WEB-DL at 27 GB, cached\"},{\"hash\":\"deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\",\"label\":\"Fake\",\"reason\":\"hallucinated\"}]}\n```"}}]}"#;
        let picks = parse_deepseek_picks(resp, &valid).unwrap();
        assert_eq!(picks.len(), 1);
        assert_eq!(picks[0].hash, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(picks[0].label, "Best Balance");
    }

    #[test]
    fn curated_parser_attaches_probed_media_and_rejects_unknown_hashes() {
        let h = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let rel = Release {
            hash: h.clone(),
            title: "Example.2024.IMAX.2160p.WEB-DL".into(),
            filename: "Example.2024.IMAX.2160p.WEB-DL.mkv".into(),
            resolution: "4K".into(),
            hdr: "DV".into(),
            size_text: "24.0 GB".into(),
            size_bytes: 24 * 1024 * 1024 * 1024,
            seeders: 120,
            source: "RARBG".into(),
            cached: true,
        };
        let mut media = Value::obj();
        media.push("mbps", 24.8);
        media.push("hdr", "Dolby Vision 8.1");
        let mut map = HashMap::new();
        map.insert(h.clone(), (rel, Some(media)));
        let raw = br#"{"choices":[{"message":{"content":"{\"summary\":\"Best balance is the 24 GB IMAX DV WEB-DL.\",\"picks\":[{\"rank\":1,\"hash\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"badge\":\"Best Overall\",\"score\":95,\"verdict\":\"Great bitrate without Remux bloat.\",\"pros\":[\"Verified Dolby Vision 8.1 at 24.8 Mb/s\"],\"caveat\":\"\"},{\"rank\":2,\"hash\":\"0000000000000000000000000000000000000000\",\"badge\":\"Fake\",\"score\":99,\"verdict\":\"Hallucinated\"}]}"}}]}"#;
        let out = parse_curated_result(raw, &map, 1).unwrap();
        assert_eq!(out.probed_count, 1);
        assert_eq!(out.picks.len(), 1);
        assert_eq!(out.picks[0].score, 95);
        assert!(out.picks[0].probed);
        assert_eq!(out.picks[0].media.as_ref().unwrap().n("mbps"), 24.8);
    }
}
