//! The library's rows as Rust values, how they are read from SQLite, and their `/api/v2`
//! JSON.

use crate::json::JsonExt;
use crate::json::{self, Value};
use rusqlite::Row;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum StorageKind {
    #[serde(rename = "local_permanent")]
    LocalPermanent,
    #[serde(rename = "torbox_remote")]
    TorBoxRemote,
    #[serde(rename = "managed_sparse_cache")]
    ManagedSparseCache,
    #[serde(rename = "device_offline")]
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
fn json_col(r: &Row, idx: usize) -> rusqlite::Result<Option<Value>> {
    let s: Option<String> = r.get(idx)?;
    Ok(s.and_then(|s| json::parse(&s).ok()))
}

pub(crate) fn json_text(v: Option<&Value>) -> Option<String> {
    v.map(Value::to_json)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Title {
    pub id: String,
    pub kind: TitleKind,
    pub title: String,
    #[serde(skip_serializing)]
    pub sort_key: String,
    #[serde(skip_serializing_if = "crate::json::is_zero_i32")]
    pub year: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_id: Option<String>,
    #[serde(rename = "season", skip_serializing_if = "Option::is_none")]
    pub season_num: Option<i32>,
    #[serde(rename = "episode", skip_serializing_if = "Option::is_none")]
    pub episode_num: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmdb_id: Option<i64>,
    #[serde(rename = "meta", skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    pub added_at: i64,
    pub updated_at: i64,
}

impl Title {
    pub(crate) const COLS: &'static str = "id, kind, title, sort_key, year, parent_id, show_id, \
         season_num, episode_num, tmdb_id, metadata_json, added_at, updated_at";

    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Title> {
        let kind: String = r.get(1)?;
        Ok(Title {
            id: r.get(0)?,
            kind: TitleKind::parse(&kind).ok_or_else(|| bad_text(1, "title kind"))?,
            title: r.get(2)?,
            sort_key: r.get(3)?,
            year: r.get(4)?,
            parent_id: r.get(5)?,
            show_id: r.get(6)?,
            season_num: r.get(7)?,
            episode_num: r.get(8)?,
            tmdb_id: r.get(9)?,
            metadata: json_col(r, 10)?,
            added_at: r.get(11)?,
            updated_at: r.get(12)?,
        })
    }

    pub fn to_json(&self) -> Value {
        json::to_value(self)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Edition {
    pub id: String,
    pub title_id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chapters: Option<Value>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_opt_span"
    )]
    pub intro: Option<(f64, f64)>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_opt_span"
    )]
    pub credits: Option<(f64, f64)>,
    pub is_default: bool,
    pub created_at: i64,
}

fn span(r: &Row, a: usize, b: usize) -> rusqlite::Result<Option<(f64, f64)>> {
    let a: Option<f64> = r.get(a)?;
    let b: Option<f64> = r.get(b)?;
    Ok(a.zip(b))
}

fn ser_opt_span<S: serde::Serializer>(v: &Option<(f64, f64)>, s: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Span {
        start: f64,
        end: f64,
    }
    match *v {
        Some((start, end)) => Span { start, end }.serialize(s),
        None => s.serialize_none(),
    }
}

impl Edition {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Edition> {
        Ok(Edition {
            id: r.get(0)?,
            title_id: r.get(1)?,
            label: r.get(2)?,
            duration_ms: r.get(3)?,
            chapters: json_col(r, 4)?,
            intro: span(r, 5, 6)?,
            credits: span(r, 7, 8)?,
            is_default: r.get(9)?,
            created_at: r.get(10)?,
        })
    }

    pub fn to_json(&self) -> Value {
        json::to_value(self)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MediaFile {
    pub id: String,
    pub edition_id: String,
    pub identity_key: String,
    pub filename: String,
    #[serde(rename = "size")]
    pub size_bytes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(rename = "info", skip_serializing_if = "Option::is_none")]
    pub mediainfo: Option<Value>,
    #[serde(skip_serializing)]
    pub manifest: Option<Value>,
    #[serde(rename = "thumbs", skip_serializing_if = "crate::json::is_le_zero_i64")]
    pub thumb_count: i64,
    pub added_at: i64,
}

impl MediaFile {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<MediaFile> {
        Ok(MediaFile {
            id: r.get(0)?,
            edition_id: r.get(1)?,
            identity_key: r.get(2)?,
            filename: r.get(3)?,
            size_bytes: r.get(4)?,
            duration_ms: r.get(5)?,
            mediainfo: json_col(r, 6)?,
            manifest: json_col(r, 7)?,
            thumb_count: r.get(8)?,
            added_at: r.get(9)?,
        })
    }

    pub fn to_json(&self) -> Value {
        json::to_value(self)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StorageLocation {
    #[serde(skip_serializing)]
    pub id: i64,
    #[serde(skip_serializing)]
    pub file_id: String,
    pub kind: StorageKind,
    #[serde(skip_serializing)]
    pub local_path: Option<String>,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub infohash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub torbox_torrent_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub torbox_file_id: Option<i64>,
    #[serde(skip_serializing)]
    pub cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_bytes: Option<i64>,
    #[serde(skip_serializing_if = "crate::json::is_empty_str")]
    pub device_id: String,
    pub updated_at: i64,
}

impl StorageLocation {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<StorageLocation> {
        let kind: String = r.get(2)?;
        Ok(StorageLocation {
            id: r.get(0)?,
            file_id: r.get(1)?,
            kind: StorageKind::parse(&kind).ok_or_else(|| bad_text(2, "storage kind"))?,
            local_path: r.get(3)?,
            rel_path: r.get(4)?,
            infohash: r.get(5)?,
            torbox_torrent_id: r.get(6)?,
            torbox_file_id: r.get(7)?,
            cache_key: r.get(8)?,
            cached_bytes: r.get(9)?,
            device_id: r.get(10)?,
            available: r.get(11)?,
            updated_at: r.get(12)?,
        })
    }

    pub fn to_json(&self) -> Value {
        json::to_value(self)
    }
}

/// Two editions of one title that run about as long: maybe the same cut.
#[derive(Clone, Debug, PartialEq, Serialize)]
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
        let mut v = json::to_value(self);
        v.push(
            "difference_ms",
            (self.keep_duration_ms - self.absorb_duration_ms).abs(),
        );
        v
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StorageChoice {
    pub primary: StorageLocation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache: Option<StorageLocation>,
}

impl StorageChoice {
    pub fn to_json(&self) -> Value {
        json::to_value(self)
    }
}
