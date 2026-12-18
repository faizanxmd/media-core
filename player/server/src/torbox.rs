//! TorBox cloud-torrent client and ranged HTTPS `ByteSource` for streaming via `core://`.
//!
//! Uses `curl` with `--config -` on stdin so API keys and signed CDN URLs never appear in
//! process listings, matching `probe.rs` and `tmdb.rs` with zero extra crate dependencies.

use crate::catalog::{ext, write_atomic_private, VIDEO_EXT};
use crate::json::{self, Value};
use crate::names::guess_release;
use crate::tmdb::Tmdb;
use crate::watch::Watch;
use coreplayer::error::{Error as CpError, Result as CpResult};
use coreplayer::io::{BlockCache, ByteSource, SourceStats};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const DEFAULT_BASE: &str = "https://api.torbox.app";
const TORRENTIO_BASE: &str = "https://torrentio.strem.fun";
const DEEPSEEK_CHAT_URL: &str = "https://api.deepseek.com/chat/completions";
const DEEPSEEK_MODEL: &str = "deepseek-flash";
const DEFAULT_PICK_PREF: &str = "4K IMAX / HDR / DV WEB-DL with great bitrate, not overkill (~12-38 GB preferred over 70-95 GB Remux), instant cached on TorBox";
const API_TIMEOUT_SECS: &str = "25";
const DEEPSEEK_TIMEOUT_SECS: &str = "120";
const STREAM_BLOCK: usize = 256 * 1024; // 256 KiB blocks (matches coreplayer demuxer chunk)
const STREAM_CACHE_BYTES: usize = 48 * 1024 * 1024; // 48 MiB bounded BlockCache per stream
const STREAM_READ_AHEAD: u64 = 20 * 1024 * 1024; // 20 MiB forward read-ahead
const MAX_HEADER_BYTES: usize = 64 * 1024;
const HEADER_SEED_MAX_TITLES: usize = 8;
const HEADER_SEED_MAX_BLOCKS: usize = 32; // up to 8 MiB of header/Cues blocks per title
const MAX_CONCURRENT_PREWARMS: usize = 2;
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

#[derive(Clone)]
struct HeaderSeed {
    used_at: Instant,
    len: Option<u64>,
    blocks: HashMap<u64, Arc<[u8]>>,
}

pub struct TorBox {
    base: String,
    api_key: String,
    enrich_path: Option<PathBuf>,
    dl_cache: Mutex<HashMap<(u64, u64), (String, Instant)>>,
    list_cache: Mutex<Option<(Vec<Torrent>, Instant)>>,
    list_refreshing: AtomicBool,
    seeds: Mutex<HashMap<(u64, u64), HeaderSeed>>,
    warming: Mutex<HashSet<(u64, u64)>>,
    warm_active: AtomicUsize,
    tmdb: Mutex<Option<Arc<Tmdb>>>,
    enrich_cache: Mutex<HashMap<String, EnrichedMeta>>,
    meta_inflight: Mutex<HashSet<String>>,
    deepseek_key: Mutex<Option<String>>,
}

impl TorBox {
    pub fn new(api_key: String) -> TorBox {
        TorBox::with_base(DEFAULT_BASE.to_string(), api_key)
    }

    pub fn with_base(base: String, api_key: String) -> TorBox {
        TorBox {
            base: base.trim_end_matches('/').to_string(),
            api_key,
            enrich_path: None,
            dl_cache: Mutex::new(HashMap::new()),
            list_cache: Mutex::new(None),
            list_refreshing: AtomicBool::new(false),
            seeds: Mutex::new(HashMap::new()),
            warming: Mutex::new(HashSet::new()),
            warm_active: AtomicUsize::new(0),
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
        if cur.tmdb.is_none() || cur.media.is_none() {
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
    /// 3. Probes the real ~1.4 MB MKV/MP4 header via `probe.rs` for real bitrate, codec, HDR/DV,
    ///    all audio tracks & languages, and subtitles.
    /// 4. Persists the result to `<state>/torbox-enrich.json`.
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
            if !inf.insert(id.to_string()) {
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

                // 2. Real MKV/MP4 header probe (~1.4 MB, ~0.6s) for full local-grade Media specs.
                if cur.media.is_none() && torrent_id > 0 {
                    if let Ok(url) = tb.request_dl_resolved(torrent_id, file_id, false) {
                        if let Ok(probed) = crate::probe::probe(&url) {
                            if let Some(media) = probed.get("media").cloned() {
                                cur.media = Some(media);
                                changed = true;
                            }
                        }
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
    /// `<state>/torbox.key`, and restores persisted enrichment from `<state>/torbox-enrich.json`.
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
            let path = st.join("torbox-enrich.json");
            if let Ok(text) = std::fs::read_to_string(&path) {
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

    /// Lists all torrents on the TorBox account, newest first, with video files flagged.
    pub fn my_list(&self) -> Result<Vec<Torrent>, String> {
        let url = format!("{}/v1/api/torrents/mylist?bypass_cache=true", self.base);
        let body = curl_request(&url, "GET", Some(&self.api_key), None, None)?;
        let root = parse_api_json(&body)?;
        let items = root.get("data").map(Value::arr).unwrap_or(&[]);
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            if let Some(t) = parse_torrent(item) {
                out.push(t);
            }
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.id));
        *self.list_cache.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((out.clone(), Instant::now()));
        Ok(out)
    }

    /// Stale-while-revalidate list cache: returns immediately if a snapshot exists, and kicks a
    /// single background refresh when older than `LIST_CACHE_TTL` so Library API calls never stall.
    pub fn list_cached(self: &Arc<TorBox>) -> Vec<Torrent> {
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
            return list;
        }
        self.my_list().unwrap_or_default()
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
        let link = resolve_final_url(&raw_link).unwrap_or(raw_link);
        self.dl_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((torrent_id, file_id), (link.clone(), Instant::now()));
        Ok(link)
    }

    /// Opens a persistent streaming `HttpsByteSource` for `(torrent_id, file_id)`, pre-seeded
    /// with any cached header/index blocks and wired with an automatic URL re-resolver on expiry.
    pub fn open_stream_source(
        self: &Arc<TorBox>,
        torrent_id: u64,
        file_id: u64,
    ) -> CpResult<Arc<HttpsByteSource>> {
        let url = self
            .request_dl_resolved(torrent_id, file_id, false)
            .map_err(CpError::Refused)?;
        let (seed_len, seed_blocks) = {
            let mut seeds = self.seeds.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(s) = seeds.get_mut(&(torrent_id, file_id)) {
                s.used_at = Instant::now();
                (s.len, s.blocks.clone())
            } else {
                (None, HashMap::new())
            }
        };
        let known_len = seed_len.or_else(|| self.cached_file_size(torrent_id, file_id));
        let tb_refresh = Arc::clone(self);
        let re_resolve: ReResolver =
            Arc::new(move || tb_refresh.request_dl_resolved(torrent_id, file_id, true));
        let tb_seed = Arc::clone(self);
        let on_seed: SeedRecorder = Arc::new(move |len, idx, data| {
            tb_seed.record_seed_block(torrent_id, file_id, len, idx, data);
        });
        HttpsByteSource::new_streaming(url, known_len, seed_blocks, Some(re_resolve), Some(on_seed))
    }

    /// Pre-resolves the CDN URL and parses container headers/Cues in the background when a user
    /// opens a TorBox item's detail page so pressing Play starts almost instantaneously.
    pub fn prewarm(self: &Arc<TorBox>, torrent_id: u64, file_id: u64) {
        {
            let seeds = self.seeds.lock().unwrap_or_else(|p| p.into_inner());
            if seeds.contains_key(&(torrent_id, file_id)) {
                return;
            }
        }
        {
            let mut w = self.warming.lock().unwrap_or_else(|p| p.into_inner());
            if w.contains(&(torrent_id, file_id)) {
                return;
            }
            if self.warm_active.load(Ordering::Acquire) >= MAX_CONCURRENT_PREWARMS {
                return;
            }
            w.insert((torrent_id, file_id));
            self.warm_active.fetch_add(1, Ordering::AcqRel);
        }
        let tb = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("torbox-prewarm".into())
            .spawn(move || {
                struct Done(Arc<TorBox>, u64, u64);
                impl Drop for Done {
                    fn drop(&mut self) {
                        self.0
                            .warming
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&(self.1, self.2));
                        self.0.warm_active.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                let _done = Done(Arc::clone(&tb), torrent_id, file_id);
                if let Ok(src) = tb.open_stream_source(torrent_id, file_id) {
                    let s: coreplayer::io::Source = src.clone();
                    let _ = coreplayer::container::open_with_chunk(s, STREAM_BLOCK);
                    src.cancel();
                }
            });
        if spawned.is_err() {
            self.warming
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&(torrent_id, file_id));
            self.warm_active.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn record_seed_block(
        &self,
        torrent_id: u64,
        file_id: u64,
        len: Option<u64>,
        idx: u64,
        data: Arc<[u8]>,
    ) {
        let mut seeds = self.seeds.lock().unwrap_or_else(|p| p.into_inner());
        let entry = seeds
            .entry((torrent_id, file_id))
            .or_insert_with(|| HeaderSeed {
                used_at: Instant::now(),
                len,
                blocks: HashMap::new(),
            });
        entry.used_at = Instant::now();
        if entry.len.is_none() {
            entry.len = len;
        }
        if entry.blocks.len() < HEADER_SEED_MAX_BLOCKS {
            entry.blocks.entry(idx).or_insert(data);
        }
        while seeds.len() > HEADER_SEED_MAX_TITLES {
            if let Some((&oldest, _)) = seeds.iter().min_by_key(|(_, s)| s.used_at) {
                if oldest == (torrent_id, file_id) {
                    break;
                }
                seeds.remove(&oldest);
            } else {
                break;
            }
        }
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

type ReResolver = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;
type SeedRecorder = Arc<dyn Fn(Option<u64>, u64, Arc<[u8]>) + Send + Sync>;

/// A persistent streaming HTTPS `ByteSource` backed by a long-lived `curl` stdout pipe pouring
/// 256 KiB blocks into a 48 MiB `BlockCache`, with instant `kill()` on seek/interrupt/cancel,
/// far-range direct reads for MKV Cues / MP4 `moov`, and automatic TorBox URL refresh on expiry.
pub struct HttpsByteSource {
    state: Arc<StreamState>,
    pump: Mutex<Option<JoinHandle<()>>>,
}

struct StreamState {
    mu: Mutex<StreamInner>,
    cv: Condvar,
    pump_child: Mutex<Option<Child>>,
    direct_children: Mutex<HashMap<u64, Child>>,
    next_direct_id: AtomicU64,
    re_resolve: Option<ReResolver>,
    on_seed: Option<SeedRecorder>,
    bytes_in: AtomicU64,
}

struct StreamInner {
    url: String,
    len: Option<u64>,
    cache: BlockCache,
    reader_off: u64,
    pump_target: u64,
    pump_pos: u64,
    pump_gen: u64,
    interrupt_gen: u64,
    cancelled: bool,
    last_err: Option<String>,
    in_flight_direct: HashSet<u64>,
    last_direct_idx: Option<u64>,
}

impl StreamState {
    fn kill_pump_child(&self) {
        if let Some(c) = self
            .pump_child
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            let _ = c.kill();
        }
    }

    fn kill_direct_children(&self) {
        let mut map = self
            .direct_children
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for c in map.values_mut() {
            let _ = c.kill();
        }
    }

    fn maybe_refresh_url(&self, status: u16, failed_url: &str) -> bool {
        if !matches!(status, 401 | 403 | 410) {
            return false;
        }
        let Some(ref resolver) = self.re_resolve else {
            return false;
        };
        let Ok(fresh) = resolver() else {
            return false;
        };
        if !(fresh.starts_with("https://") || fresh.starts_with("http://"))
            || has_control_char(&fresh)
        {
            return false;
        }
        let mut g = self.mu.lock().unwrap_or_else(|p| p.into_inner());
        if g.url == failed_url {
            g.url = fresh;
        }
        true
    }
}

impl HttpsByteSource {
    pub fn new(url: String, known_len: Option<u64>) -> CpResult<Arc<HttpsByteSource>> {
        HttpsByteSource::new_streaming(url, known_len, HashMap::new(), None, None)
    }

    fn new_streaming(
        url: String,
        known_len: Option<u64>,
        seed_blocks: HashMap<u64, Arc<[u8]>>,
        re_resolve: Option<ReResolver>,
        on_seed: Option<SeedRecorder>,
    ) -> CpResult<Arc<HttpsByteSource>> {
        if !(url.starts_with("https://") || url.starts_with("http://")) || has_control_char(&url) {
            return Err(CpError::Http("invalid remote stream URL".into()));
        }
        let mut cache = BlockCache::new(STREAM_BLOCK, STREAM_CACHE_BYTES);
        for (idx, data) in seed_blocks {
            cache.put(idx, data, idx);
        }
        let state = Arc::new(StreamState {
            mu: Mutex::new(StreamInner {
                url,
                len: known_len.filter(|&n| n > 0),
                cache,
                reader_off: 0,
                pump_target: 0,
                pump_pos: 0,
                pump_gen: 0,
                interrupt_gen: 0,
                cancelled: false,
                last_err: None,
                in_flight_direct: HashSet::new(),
                last_direct_idx: None,
            }),
            cv: Condvar::new(),
            pump_child: Mutex::new(None),
            direct_children: Mutex::new(HashMap::new()),
            next_direct_id: AtomicU64::new(1),
            re_resolve,
            on_seed,
            bytes_in: AtomicU64::new(0),
        });
        let st_pump = Arc::clone(&state);
        let handle = std::thread::Builder::new()
            .name("torbox-stream-pump".into())
            .spawn(move || pump_loop(st_pump))
            .map_err(CpError::Io)?;
        Ok(Arc::new(HttpsByteSource {
            state,
            pump: Mutex::new(Some(handle)),
        }))
    }

    fn direct_fetch_block(&self, idx: u64, my_int: u64) -> CpResult<()> {
        {
            let mut g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
            while !g.cache.has(idx) {
                if g.cancelled || g.interrupt_gen != my_int {
                    return Err(CpError::Cancelled);
                }
                if g.in_flight_direct.insert(idx) {
                    break;
                }
                g = self.state.cv.wait(g).unwrap_or_else(|p| p.into_inner());
            }
            if g.cache.has(idx) {
                return Ok(());
            }
        }
        struct ClearFlight<'a>(&'a StreamState, u64);
        impl Drop for ClearFlight<'_> {
            fn drop(&mut self) {
                let mut g = self.0.mu.lock().unwrap_or_else(|p| p.into_inner());
                g.in_flight_direct.remove(&self.1);
                self.0.cv.notify_all();
            }
        }
        let _clear = ClearFlight(&self.state, idx);

        let from = idx * STREAM_BLOCK as u64;
        let known = self.state.mu.lock().unwrap_or_else(|p| p.into_inner()).len;
        if let Some(total) = known {
            if from >= total {
                return Ok(());
            }
        }
        let mut want = STREAM_BLOCK as u64;
        if let Some(total) = known {
            want = want.min(total - from);
        }
        let to = from.saturating_add(want - 1);

        let mut last_err = None;
        for attempt in 0..2 {
            let url = self
                .state
                .mu
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .url
                .clone();
            match self.run_direct_curl(&url, from, to, want as usize, my_int) {
                Ok((total_hdr, data)) => {
                    self.state
                        .bytes_in
                        .fetch_add(data.len() as u64, Ordering::Relaxed);
                    let arc: Arc<[u8]> = Arc::from(data);
                    let final_len = {
                        let mut g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(t) = total_hdr {
                            if g.len.is_none() {
                                g.len = Some(t);
                            }
                        }
                        let keep = g.cache.index(g.reader_off);
                        g.cache.put(idx, arc.clone(), keep);
                        g.len
                    };
                    if let Some(ref rec) = self.state.on_seed {
                        rec(final_len, idx, arc);
                    }
                    self.state.cv.notify_all();
                    return Ok(());
                }
                Err(DirectErr::Cancelled) => return Err(CpError::Cancelled),
                Err(DirectErr::Status(code)) => {
                    if attempt == 0 && self.state.maybe_refresh_url(code, &url) {
                        continue;
                    }
                    last_err = Some(CpError::Http(format!("remote stream HTTP {code}")));
                    break;
                }
                Err(DirectErr::Other(e)) => {
                    last_err = Some(e);
                    if attempt == 0 {
                        std::thread::sleep(Duration::from_millis(150));
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| CpError::Http("remote range fetch failed".into())))
    }

    fn run_direct_curl(
        &self,
        url: &str,
        from: u64,
        to: u64,
        max_bytes: usize,
        my_int: u64,
    ) -> Result<(Option<u64>, Vec<u8>), DirectErr> {
        let mut child = spawn_curl_stream(url, from, Some(to), "25")
            .map_err(|e| DirectErr::Other(CpError::Io(e)))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DirectErr::Other(CpError::Http("curl stdout missing".into())))?;
        let cid = self.state.next_direct_id.fetch_add(1, Ordering::Relaxed);
        self.state
            .direct_children
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(cid, child);

        struct Reap<'a>(&'a StreamState, u64);
        impl Drop for Reap<'_> {
            fn drop(&mut self) {
                if let Some(mut c) = self
                    .0
                    .direct_children
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&self.1)
                {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let _reap = Reap(&self.state, cid);

        let mut br = BufReader::with_capacity(16 * 1024, stdout);
        let (status, total) = match read_http_headers(&mut br) {
            Ok(v) => v,
            Err(e) => {
                let g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
                if g.cancelled || g.interrupt_gen != my_int {
                    return Err(DirectErr::Cancelled);
                }
                return Err(DirectErr::Other(e));
            }
        };
        if status != 206 && !(from == 0 && status == 200) {
            return Err(DirectErr::Status(status));
        }
        let mut data = Vec::with_capacity(max_bytes.min(STREAM_BLOCK));
        let mut chunk = [0u8; 16 * 1024];
        while data.len() < max_bytes {
            let need = (max_bytes - data.len()).min(chunk.len());
            match br.read(&mut chunk[..need]) {
                Ok(0) => break,
                Ok(n) => data.extend_from_slice(&chunk[..n]),
                Err(e) => {
                    let g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
                    if g.cancelled || g.interrupt_gen != my_int {
                        return Err(DirectErr::Cancelled);
                    }
                    return Err(DirectErr::Other(CpError::Io(e)));
                }
            }
        }
        let g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
        if g.cancelled || g.interrupt_gen != my_int {
            return Err(DirectErr::Cancelled);
        }
        Ok((total, data))
    }
}

enum DirectErr {
    Cancelled,
    Status(u16),
    Other(CpError),
}

impl Drop for HttpsByteSource {
    fn drop(&mut self) {
        self.cancel();
        if let Some(h) = self.pump.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = h.join();
        }
    }
}

impl ByteSource for HttpsByteSource {
    fn len(&self) -> Option<u64> {
        let cur = self.state.mu.lock().unwrap_or_else(|p| p.into_inner()).len;
        if cur.is_some() {
            return cur;
        }
        let my_int = self
            .state
            .mu
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .interrupt_gen;
        let _ = self.direct_fetch_block(0, my_int);
        self.state.mu.lock().unwrap_or_else(|p| p.into_inner()).len
    }

    fn will_read(&self, offset: u64) {
        let aligned = (offset / STREAM_BLOCK as u64) * STREAM_BLOCK as u64;
        let mut should_kill = false;
        {
            let mut g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
            if g.cancelled {
                return;
            }
            g.reader_off = offset;
            g.last_err = None;
            let idx = g.cache.index(offset);
            let near_ahead =
                aligned >= g.pump_pos && aligned <= g.pump_pos.saturating_add(2 * 1024 * 1024);
            if !g.cache.has(idx) && !near_ahead {
                g.pump_target = aligned;
                g.pump_pos = aligned;
                g.pump_gen = g.pump_gen.wrapping_add(1);
                should_kill = true;
            }
        }
        if should_kill {
            self.state.kill_pump_child();
        }
        self.state.cv.notify_all();
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> CpResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut kill_pump = false;
        let (my_int, far_idx) = {
            let mut g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
            if g.cancelled {
                return Err(CpError::Cancelled);
            }
            if let Some(total) = g.len {
                if offset >= total {
                    return Ok(0);
                }
            }
            let n = g.cache.read(offset, buf);
            if n > 0 {
                let end = offset.saturating_add(n as u64);
                if end > g.reader_off && end <= g.reader_off.saturating_add(4 * 1024 * 1024) {
                    g.reader_off = end;
                    self.state.cv.notify_all();
                }
                return Ok(n);
            }
            let idx = g.cache.index(offset);
            let near_pump =
                offset >= g.pump_pos && offset < g.pump_pos.saturating_add(4 * 1024 * 1024);
            let near_reader =
                offset >= g.reader_off && offset < g.reader_off.saturating_add(4 * 1024 * 1024);
            if near_pump {
                if offset > g.reader_off {
                    g.reader_off = offset;
                }
                g.last_err = None;
                self.state.cv.notify_all();
                (g.interrupt_gen, None)
            } else if near_reader
                || g.last_direct_idx
                    .is_some_and(|prev| idx > prev && idx <= prev + 2)
            {
                // Sequential reader moved (or two adjacent far reads proved sequential playback):
                // reposition the persistent pump here instead of doing per-block curl spawns.
                let aligned = (offset / STREAM_BLOCK as u64) * STREAM_BLOCK as u64;
                g.reader_off = offset;
                g.pump_target = aligned;
                g.pump_pos = aligned;
                g.pump_gen = g.pump_gen.wrapping_add(1);
                g.last_direct_idx = None;
                g.last_err = None;
                kill_pump = true;
                (g.interrupt_gen, None)
            } else {
                g.last_direct_idx = Some(idx);
                (g.interrupt_gen, Some(idx))
            }
        };
        if kill_pump {
            self.state.kill_pump_child();
            self.state.cv.notify_all();
        }

        if let Some(idx) = far_idx {
            self.direct_fetch_block(idx, my_int)?;
            let mut g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
            if g.cancelled || g.interrupt_gen != my_int {
                return Err(CpError::Cancelled);
            }
            return Ok(g.cache.read(offset, buf));
        }

        let mut g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if g.cancelled || g.interrupt_gen != my_int {
                return Err(CpError::Cancelled);
            }
            if let Some(total) = g.len {
                if offset >= total {
                    return Ok(0);
                }
            }
            let n = g.cache.read(offset, buf);
            if n > 0 {
                let end = offset.saturating_add(n as u64);
                if end > g.reader_off {
                    g.reader_off = end;
                    self.state.cv.notify_all();
                }
                return Ok(n);
            }
            if let Some(ref e) = g.last_err {
                return Err(CpError::Http(e.clone()));
            }
            g = self.state.cv.wait(g).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn interrupt(&self) {
        {
            let mut g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
            g.interrupt_gen = g.interrupt_gen.wrapping_add(1);
        }
        // Only abort far-range direct reads; let `will_read` decide whether the sequential pump
        // actually needs to move (so seeks inside RAM cache or near pump stay zero-reconnect!).
        self.state.kill_direct_children();
        self.state.cv.notify_all();
    }

    fn cancel(&self) {
        {
            let mut g = self.state.mu.lock().unwrap_or_else(|p| p.into_inner());
            g.cancelled = true;
            g.interrupt_gen = g.interrupt_gen.wrapping_add(1);
        }
        self.state.kill_pump_child();
        self.state.kill_direct_children();
        self.state.cv.notify_all();
    }

    fn stats(&self) -> SourceStats {
        let cached = self
            .state
            .mu
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cache
            .used() as u64;
        SourceStats {
            bytes_in: self.state.bytes_in.load(Ordering::Relaxed),
            cached,
            ..SourceStats::default()
        }
    }
}

/// Long-lived sequential streaming pump: holds one continuous `curl` connection open from
/// `pump_pos` and pours 256 KiB blocks into `BlockCache`, pausing when `STREAM_READ_AHEAD` ahead.
fn pump_loop(st: Arc<StreamState>) {
    let mut consecutive_fails = 0u32;
    loop {
        let (start, gen, url) = {
            let mut g = st.mu.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if g.cancelled {
                    return;
                }
                // Advance past blocks already cached (e.g. from pre-seeded header blocks).
                let limit = g.reader_off.saturating_add(STREAM_READ_AHEAD);
                while g.pump_pos < limit
                    && g.len.is_none_or(|l| g.pump_pos < l)
                    && g.cache.has(g.cache.index(g.pump_pos))
                {
                    g.pump_pos = g.pump_pos.saturating_add(STREAM_BLOCK as u64);
                }
                let at_eof = g.len.is_some_and(|l| g.pump_pos >= l);
                let ahead_enough = g.pump_pos >= limit;
                if !at_eof && !ahead_enough {
                    break (g.pump_pos, g.pump_gen, g.url.clone());
                }
                g = st.cv.wait(g).unwrap_or_else(|p| p.into_inner());
            }
        };

        let mut child = match spawn_curl_stream(&url, start, None, "0") {
            Ok(c) => c,
            Err(e) => {
                consecutive_fails += 1;
                if consecutive_fails >= 3 {
                    let mut g = st.mu.lock().unwrap_or_else(|p| p.into_inner());
                    g.last_err = Some(e.to_string());
                    st.cv.notify_all();
                    std::thread::sleep(Duration::from_millis(500));
                } else {
                    std::thread::sleep(Duration::from_millis(200 * u64::from(consecutive_fails)));
                }
                continue;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            continue;
        };
        *st.pump_child.lock().unwrap_or_else(|p| p.into_inner()) = Some(child);

        let mut br = BufReader::with_capacity(64 * 1024, stdout);
        let hdr = read_http_headers(&mut br);
        let mut stream_err: Option<String> = None;
        let mut status_code = 0u16;

        match hdr {
            Ok((status, total)) => {
                status_code = status;
                if status != 206 && !(start == 0 && status == 200) {
                    stream_err = Some(format!("remote stream HTTP {status}"));
                } else {
                    consecutive_fails = 0;
                    if let Some(t) = total {
                        let mut g = st.mu.lock().unwrap_or_else(|p| p.into_inner());
                        if g.len.is_none() {
                            g.len = Some(t);
                        }
                    }
                    let mut pos = start;
                    let mut block_buf = Vec::with_capacity(STREAM_BLOCK);
                    let mut tmp = [0u8; 32 * 1024];
                    loop {
                        // Stay on the SAME TCP+TLS connection while ahead: pause cleanly on cv
                        // until reader advances, only closing if paused/idle for > 8 seconds.
                        let should_break = {
                            let mut g = st.mu.lock().unwrap_or_else(|p| p.into_inner());
                            let mut idle_break = false;
                            while !g.cancelled
                                && g.pump_gen == gen
                                && pos >= g.reader_off.saturating_add(STREAM_READ_AHEAD)
                            {
                                let (ng, timed) = st
                                    .cv
                                    .wait_timeout(g, Duration::from_secs(8))
                                    .unwrap_or_else(|p| p.into_inner());
                                g = ng;
                                if timed.timed_out()
                                    && pos >= g.reader_off.saturating_add(STREAM_READ_AHEAD)
                                {
                                    idle_break = true;
                                    break;
                                }
                            }
                            g.cancelled || g.pump_gen != gen || idle_break
                        };
                        if should_break {
                            break;
                        }
                        let need = (STREAM_BLOCK - block_buf.len()).min(tmp.len());
                        match br.read(&mut tmp[..need]) {
                            Ok(0) => {
                                if !block_buf.is_empty() {
                                    let idx = pos / STREAM_BLOCK as u64;
                                    let arc: Arc<[u8]> = Arc::from(std::mem::take(&mut block_buf));
                                    let n = arc.len() as u64;
                                    st.bytes_in.fetch_add(n, Ordering::Relaxed);
                                    let final_len = {
                                        let mut g = st.mu.lock().unwrap_or_else(|p| p.into_inner());
                                        if g.pump_gen == gen && !g.cancelled {
                                            let keep = g.cache.index(g.reader_off);
                                            g.cache.put(idx, arc.clone(), keep);
                                            pos = pos.saturating_add(n);
                                            g.pump_pos = pos;
                                            if g.len.is_none() {
                                                g.len = Some(pos);
                                            }
                                            g.len
                                        } else {
                                            None
                                        }
                                    };
                                    if idx < 8 {
                                        if let Some(ref rec) = st.on_seed {
                                            rec(final_len, idx, arc);
                                        }
                                    }
                                    st.cv.notify_all();
                                }
                                break;
                            }
                            Ok(n) => {
                                block_buf.extend_from_slice(&tmp[..n]);
                                if block_buf.len() == STREAM_BLOCK {
                                    let idx = pos / STREAM_BLOCK as u64;
                                    let arc: Arc<[u8]> = Arc::from(std::mem::replace(
                                        &mut block_buf,
                                        Vec::with_capacity(STREAM_BLOCK),
                                    ));
                                    st.bytes_in
                                        .fetch_add(STREAM_BLOCK as u64, Ordering::Relaxed);
                                    let final_len = {
                                        let mut g = st.mu.lock().unwrap_or_else(|p| p.into_inner());
                                        if g.pump_gen != gen || g.cancelled {
                                            break;
                                        }
                                        let keep = g.cache.index(g.reader_off);
                                        g.cache.put(idx, arc.clone(), keep);
                                        pos = pos.saturating_add(STREAM_BLOCK as u64);
                                        g.pump_pos = pos;
                                        g.len
                                    };
                                    if idx < 8 {
                                        if let Some(ref rec) = st.on_seed {
                                            rec(final_len, idx, arc);
                                        }
                                    }
                                    st.cv.notify_all();
                                }
                            }
                            Err(e) => {
                                stream_err = Some(e.to_string());
                                break;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                stream_err = Some(e.to_string());
            }
        }

        // Always kill and reap the curl process before looping or sleeping.
        drop(br);
        if let Some(mut c) = st
            .pump_child
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = c.kill();
            let _ = c.wait();
        }

        let (cancelled, jumped) = {
            let g = st.mu.lock().unwrap_or_else(|p| p.into_inner());
            (g.cancelled, g.pump_gen != gen)
        };
        if cancelled {
            return;
        }
        if jumped {
            consecutive_fails = 0;
            continue;
        }
        if let Some(err) = stream_err {
            if st.maybe_refresh_url(status_code, &url) {
                consecutive_fails = 0;
                continue;
            }
            consecutive_fails += 1;
            if consecutive_fails >= 3 {
                // One last attempt to refresh an expired TorBox CDN link on repeated failure.
                if consecutive_fails == 3 && st.maybe_refresh_url(403, &url) {
                    continue;
                }
                let mut g = st.mu.lock().unwrap_or_else(|p| p.into_inner());
                g.last_err = Some(err);
                st.cv.notify_all();
                let _ = st.cv.wait_timeout(g, Duration::from_secs(1));
            } else {
                std::thread::sleep(Duration::from_millis(200 * u64::from(consecutive_fails)));
            }
        }
    }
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

/// Resolves any redirect chain once so subsequent seeks hit the final CDN URL directly.
fn resolve_final_url(url: &str) -> Option<String> {
    if has_control_char(url) {
        return None;
    }
    let cfg = format!("url = \"{}\"\n", escape_curl(url));
    let mut child = Command::new("curl")
        .args([
            "-sSLI",
            "-o",
            "/dev/null",
            "-w",
            "%{url_effective}",
            "--connect-timeout",
            "8",
            "--max-time",
            "12",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let eff = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if (eff.starts_with("https://") || eff.starts_with("http://")) && !has_control_char(&eff) {
        Some(eff)
    } else {
        None
    }
}

/// Spawns a streaming `curl` child for a byte range (`from..=to` or open-ended `from..`).
fn spawn_curl_stream(
    url: &str,
    from: u64,
    to: Option<u64>,
    max_time: &str,
) -> std::io::Result<Child> {
    let range = match to {
        Some(end) => format!("{from}-{end}"),
        None => format!("{from}-"),
    };
    let cfg = format!("url = \"{}\"\nrange = \"{range}\"\n", escape_curl(url));
    let mut args = vec![
        "-sSL",
        "-D",
        "-",
        "--connect-timeout",
        "10",
        "--speed-limit",
        "1024",
        "--speed-time",
        "25",
    ];
    if max_time != "0" {
        args.push("--max-time");
        args.push(max_time);
    }
    args.push("--config");
    args.push("-");
    let mut child = Command::new("curl")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    Ok(child)
}

/// Incrementally reads HTTP response headers from `curl -D -` (following any 3xx redirect
/// blocks) without touching the body bytes, capping header size to prevent memory abuse.
fn read_http_headers<R: BufRead>(r: &mut R) -> CpResult<(u16, Option<u64>)> {
    let mut total_read = 0usize;
    loop {
        let mut status = 0u16;
        let mut total = None;
        let mut content_len = None;
        let mut line = String::new();
        let mut first = true;
        loop {
            line.clear();
            let n = r.read_line(&mut line).map_err(CpError::Io)?;
            if n == 0 {
                return Err(CpError::Http("truncated HTTP response headers".into()));
            }
            total_read += n;
            if total_read > MAX_HEADER_BYTES {
                return Err(CpError::Http("HTTP response headers too large".into()));
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if first {
                    continue;
                }
                break;
            }
            if first {
                first = false;
                status = trimmed
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse::<u16>().ok())
                    .ok_or_else(|| CpError::Http("bad HTTP status line".into()))?;
            } else if let Some((k, v)) = trimmed.split_once(':') {
                if k.eq_ignore_ascii_case("content-range") {
                    if let Some((_, sz)) = v.trim().rsplit_once('/') {
                        if let Ok(num) = sz.trim().parse::<u64>() {
                            total = Some(num);
                        }
                    }
                } else if k.eq_ignore_ascii_case("content-length") {
                    if let Ok(num) = v.trim().parse::<u64>() {
                        content_len = Some(num);
                    }
                }
            }
        }
        if (300..400).contains(&status) {
            continue;
        }
        if total.is_none() && status == 200 {
            total = content_len;
        }
        return Ok((status, total));
    }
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
    fn https_byte_source_reads_ranges_and_eof() {
        let data: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
        let data_srv = data.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(4).flatten() {
                let mut s = stream;
                let mut req = [0u8; 2048];
                let n = s.read(&mut req).unwrap_or(0);
                let text = String::from_utf8_lossy(&req[..n]);
                let mut from = 0usize;
                let mut to = data_srv.len() - 1;
                for line in text.lines() {
                    if let Some(r) = line
                        .strip_prefix("Range: bytes=")
                        .or_else(|| line.strip_prefix("range: bytes="))
                    {
                        if let Some((a, b)) = r.trim().split_once('-') {
                            from = a.parse().unwrap_or(0);
                            to = b
                                .parse()
                                .unwrap_or(data_srv.len() - 1)
                                .min(data_srv.len() - 1);
                        }
                    }
                }
                let slice = &data_srv[from..=to];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{to}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data_srv.len(),
                    slice.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(slice);
            }
        });
        let src = HttpsByteSource::new(format!("http://{addr}/film.mkv"), None).unwrap();
        assert_eq!(src.len(), Some(1024));
        let mut buf = [0u8; 64];
        let n = src.read_at(100, &mut buf).unwrap();
        assert_eq!(n, 64);
        assert_eq!(&buf[..], &data[100..164]);
        let eof = src.read_at(1024, &mut buf).unwrap();
        assert_eq!(eof, 0);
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
