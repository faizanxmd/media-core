//! The library's rows as Rust values, how they are read from SQLite, and their `/api/v2`
//! JSON.

use crate::json::{self, Value};
use rusqlite::Row;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TitleKind {
    Movie,
    Show,
    Season,
    Episode,
}

impl TitleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TitleKind::Movie => "movie",
            TitleKind::Show => "show",
            TitleKind::Season => "season",
            TitleKind::Episode => "episode",
        }
    }

    pub fn parse(s: &str) -> Option<TitleKind> {
        Some(match s {
            "movie" => TitleKind::Movie,
            "show" => TitleKind::Show,
            "season" => TitleKind::Season,
            "episode" => TitleKind::Episode,
            _ => return None,
        })
    }

    /// Films and episodes have editions and files; shows and seasons hold other titles.
    pub fn playable(self) -> bool {
        matches!(self, TitleKind::Movie | TitleKind::Episode)
    }
}

/// Where a file's bytes are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorageKind {
    /// In the library folder, kept for good.
    LocalPermanent,
    /// In the TorBox account, streamed over HTTPS.
    TorBoxRemote,
    /// Parts of a TorBox file the server has kept on disk (needs `TorBoxRemote` for the rest).
    ManagedSparseCache,
    /// A copy downloaded to a phone for offline viewing.
    DeviceOffline,
}

impl StorageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StorageKind::LocalPermanent => "local_permanent",
            StorageKind::TorBoxRemote => "torbox_remote",
            StorageKind::ManagedSparseCache => "managed_sparse_cache",
            StorageKind::DeviceOffline => "device_offline",
        }
    }

    pub fn parse(s: &str) -> Option<StorageKind> {
        Some(match s {
            "local_permanent" => StorageKind::LocalPermanent,
            "torbox_remote" => StorageKind::TorBoxRemote,
            "managed_sparse_cache" => StorageKind::ManagedSparseCache,
            "device_offline" => StorageKind::DeviceOffline,
            _ => return None,
        })
    }
}

fn bad_text(col: usize, what: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        col,
        rusqlite::types::Type::Text,
        format!("unknown {what}").into(),
    )
}

/// A JSON column: `None` when NULL or not valid JSON.
fn json_col(r: &Row, col: &str) -> rusqlite::Result<Option<Value>> {
    let s: Option<String> = r.get(col)?;
    Ok(s.and_then(|s| json::parse(&s).ok()))
}

pub(crate) fn json_text(v: Option<&Value>) -> Option<String> {
    v.map(Value::to_json)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Title {
    pub id: String,
    pub kind: TitleKind,
    pub title: String,
    pub sort_key: String,
    pub year: i32,
    pub parent_id: Option<String>,
    pub show_id: Option<String>,
    pub season_num: Option<i32>,
    pub episode_num: Option<i32>,
    pub tmdb_id: Option<i64>,
    /// TMDB's text and artwork (`TMeta` shape) or what a source knew.
    pub metadata: Option<Value>,
    pub added_at: i64,
    pub updated_at: i64,
}

impl Title {
    pub(crate) const COLS: &'static str = "id, kind, title, sort_key, year, parent_id, show_id, \
         season_num, episode_num, tmdb_id, metadata_json, added_at, updated_at";

    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Title> {
        let kind: String = r.get("kind")?;
        Ok(Title {
            id: r.get("id")?,
            kind: TitleKind::parse(&kind).ok_or_else(|| bad_text(1, "title kind"))?,
            title: r.get("title")?,
            sort_key: r.get("sort_key")?,
            year: r.get("year")?,
            parent_id: r.get("parent_id")?,
            show_id: r.get("show_id")?,
            season_num: r.get("season_num")?,
            episode_num: r.get("episode_num")?,
            tmdb_id: r.get("tmdb_id")?,
            metadata: json_col(r, "metadata_json")?,
            added_at: r.get("added_at")?,
            updated_at: r.get("updated_at")?,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("id", self.id.as_str());
        v.push("kind", self.kind.as_str());
        v.push("title", self.title.as_str());
        if self.year != 0 {
            v.push("year", self.year);
        }
        if let Some(p) = &self.parent_id {
            v.push("parent_id", p.as_str());
        }
        if let Some(s) = &self.show_id {
            v.push("show_id", s.as_str());
        }
        if let Some(n) = self.season_num {
            v.push("season", n);
        }
        if let Some(n) = self.episode_num {
            v.push("episode", n);
        }
        if let Some(t) = self.tmdb_id {
            v.push("tmdb_id", t);
        }
        if let Some(m) = &self.metadata {
            v.push("meta", m.clone());
        }
        v.push("added_at", self.added_at);
        v.push("updated_at", self.updated_at);
        v
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Edition {
    pub id: String,
    pub title_id: String,
    pub label: String,
    pub duration_ms: Option<i64>,
    pub chapters: Option<Value>,
    pub intro: Option<(f64, f64)>,
    pub credits: Option<(f64, f64)>,
    pub is_default: bool,
    pub created_at: i64,
}

fn span(r: &Row, a: &str, b: &str) -> rusqlite::Result<Option<(f64, f64)>> {
    let a: Option<f64> = r.get(a)?;
    let b: Option<f64> = r.get(b)?;
    Ok(a.zip(b))
}

fn span_json((start, end): (f64, f64)) -> Value {
    let mut o = Value::obj();
    o.push("start", start);
    o.push("end", end);
    o
}

impl Edition {
    pub(crate) const COLS: &'static str = "id, title_id, label, duration_ms, chapters_json, \
         intro_start_s, intro_end_s, credits_start_s, credits_end_s, is_default, created_at";

    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Edition> {
        Ok(Edition {
            id: r.get("id")?,
            title_id: r.get("title_id")?,
            label: r.get("label")?,
            duration_ms: r.get("duration_ms")?,
            chapters: json_col(r, "chapters_json")?,
            intro: span(r, "intro_start_s", "intro_end_s")?,
            credits: span(r, "credits_start_s", "credits_end_s")?,
            is_default: r.get("is_default")?,
            created_at: r.get("created_at")?,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("id", self.id.as_str());
        v.push("title_id", self.title_id.as_str());
        v.push("label", self.label.as_str());
        if let Some(d) = self.duration_ms {
            v.push("duration_ms", d);
        }
        if let Some(c) = &self.chapters {
            v.push("chapters", c.clone());
        }
        if let Some(s) = self.intro {
            v.push("intro", span_json(s));
        }
        if let Some(s) = self.credits {
            v.push("credits", span_json(s));
        }
        v.push("is_default", self.is_default);
        v.push("created_at", self.created_at);
        v
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaFile {
    pub id: String,
    pub edition_id: String,
    pub identity_key: String,
    pub filename: String,
    pub size_bytes: i64,
    pub duration_ms: Option<i64>,
    /// Picture and sound details (`MInfo` shape).
    pub mediainfo: Option<Value>,
    /// What else belongs with the file: sidecar subtitles (`{"subs": […]}`) and the like.
    pub manifest: Option<Value>,
    pub thumb_count: i64,
    pub added_at: i64,
}

impl MediaFile {
    pub(crate) const COLS: &'static str = "id, edition_id, identity_key, filename, size_bytes, \
         duration_ms, mediainfo_json, manifest_json, thumb_count, added_at";

    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<MediaFile> {
        Ok(MediaFile {
            id: r.get("id")?,
            edition_id: r.get("edition_id")?,
            identity_key: r.get("identity_key")?,
            filename: r.get("filename")?,
            size_bytes: r.get("size_bytes")?,
            duration_ms: r.get("duration_ms")?,
            mediainfo: json_col(r, "mediainfo_json")?,
            manifest: json_col(r, "manifest_json")?,
            thumb_count: r.get("thumb_count")?,
            added_at: r.get("added_at")?,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("id", self.id.as_str());
        v.push("edition_id", self.edition_id.as_str());
        v.push("identity_key", self.identity_key.as_str());
        v.push("filename", self.filename.as_str());
        v.push("size", self.size_bytes);
        if let Some(d) = self.duration_ms {
            v.push("duration_ms", d);
        }
        if let Some(i) = &self.mediainfo {
            v.push("info", i.clone());
        }
        if self.thumb_count > 0 {
            v.push("thumbs", self.thumb_count);
        }
        v.push("added_at", self.added_at);
        v
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StorageLocation {
    pub id: i64,
    pub file_id: String,
    pub kind: StorageKind,
    pub local_path: Option<String>,
    pub rel_path: Option<String>,
    pub infohash: Option<String>,
    /// TorBox's id for the current upload of the torrent: changes when it is re-added.
    pub torbox_torrent_id: Option<i64>,
    pub torbox_file_id: Option<i64>,
    pub cache_key: Option<String>,
    pub cached_bytes: Option<i64>,
    /// "" except for `DeviceOffline`.
    pub device_id: String,
    pub available: bool,
    pub updated_at: i64,
}

impl StorageLocation {
    pub(crate) const COLS: &'static str = "id, file_id, kind, local_path, rel_path, infohash, \
         torbox_torrent_id, torbox_file_id, cache_key, cached_bytes, device_id, available, \
         updated_at";

    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<StorageLocation> {
        let kind: String = r.get("kind")?;
        Ok(StorageLocation {
            id: r.get("id")?,
            file_id: r.get("file_id")?,
            kind: StorageKind::parse(&kind).ok_or_else(|| bad_text(2, "storage kind"))?,
            local_path: r.get("local_path")?,
            rel_path: r.get("rel_path")?,
            infohash: r.get("infohash")?,
            torbox_torrent_id: r.get("torbox_torrent_id")?,
            torbox_file_id: r.get("torbox_file_id")?,
            cache_key: r.get("cache_key")?,
            cached_bytes: r.get("cached_bytes")?,
            device_id: r.get("device_id")?,
            available: r.get("available")?,
            updated_at: r.get("updated_at")?,
        })
    }

    /// The location as the apps may see it: no absolute server paths.
    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("kind", self.kind.as_str());
        v.push("available", self.available);
        if let Some(r) = &self.rel_path {
            v.push("rel_path", r.as_str());
        }
        if let Some(h) = &self.infohash {
            v.push("infohash", h.as_str());
        }
        if let Some(t) = self.torbox_torrent_id {
            v.push("torbox_torrent_id", t);
        }
        if let Some(f) = self.torbox_file_id {
            v.push("torbox_file_id", f);
        }
        if let Some(b) = self.cached_bytes {
            v.push("cached_bytes", b);
        }
        if !self.device_id.is_empty() {
            v.push("device_id", self.device_id.as_str());
        }
        v.push("updated_at", self.updated_at);
        v
    }
}

/// Two editions of one title that run about as long: maybe the same cut, for someone to
/// merge by hand. Never acted on automatically.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeSuggestion {
    pub title_id: String,
    pub keep_edition_id: String,
    pub absorb_edition_id: String,
    pub keep_label: String,
    pub absorb_label: String,
    pub keep_duration_ms: i64,
    pub absorb_duration_ms: i64,
}

impl MergeSuggestion {
    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("title_id", self.title_id.as_str());
        v.push("keep_edition_id", self.keep_edition_id.as_str());
        v.push("absorb_edition_id", self.absorb_edition_id.as_str());
        v.push("keep_label", self.keep_label.as_str());
        v.push("absorb_label", self.absorb_label.as_str());
        v.push("keep_duration_ms", self.keep_duration_ms);
        v.push("absorb_duration_ms", self.absorb_duration_ms);
        v.push(
            "difference_ms",
            (self.keep_duration_ms - self.absorb_duration_ms).abs(),
        );
        v
    }
}

/// Where to read a file from: the best location, and the sparse cache that sits in front of
/// TorBox when there is one.
#[derive(Clone, Debug, PartialEq)]
pub struct StorageChoice {
    pub primary: StorageLocation,
    pub cache: Option<StorageLocation>,
}

impl StorageChoice {
    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("primary", self.primary.to_json());
        if let Some(c) = &self.cache {
            v.push("cache", c.to_json());
        }
        v
    }
}
