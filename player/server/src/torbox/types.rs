//! TorBox data types, JSON serialization, stream keys, and API response parsing.

use crate::catalog::{ext, VIDEO_EXT};
use crate::json::{self, Value};
use crate::watch::Watch;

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
    pub(super) fn to_json(&self) -> Value {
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

    pub(super) fn from_json(v: &Value) -> EnrichedMeta {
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

pub(super) fn parse_torrent(v: &Value) -> Option<Torrent> {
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

pub(super) fn bool_field(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::bool).unwrap_or(false)
}

pub(super) fn parse_api_json(bytes: &[u8]) -> Result<Value, String> {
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
