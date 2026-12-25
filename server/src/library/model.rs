//! The library's rows as Rust values, how they are read from SQLite, and their `/api/v2`
//! JSON.

use super::Result;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, Params, Row};
use shared::json::{self, Value};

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

/// What is kept as a row of its own table.
pub(super) trait Stored: Sized {
    const TABLE: &'static str;
    /// Every column `read` reads, in its order.
    const COLUMNS: &'static str;

    fn read(cells: &mut Cells) -> rusqlite::Result<Self>;

    /// The columns of the table called `name` in a query.
    fn columns_of(name: &str) -> String {
        let columns = Self::COLUMNS.split(", ");
        let named: Vec<String> = columns.map(|c| format!("{name}.{c}")).collect();
        named.join(", ")
    }
}

/// A row, read from left to right.
pub(super) struct Cells<'r, 's> {
    row: &'r Row<'s>,
    at: usize,
}

impl<'r, 's> Cells<'r, 's> {
    pub(super) fn of(row: &'r Row<'s>) -> Self {
        Cells { row, at: 0 }
    }

    pub(super) fn take<T: FromSql>(&mut self) -> rusqlite::Result<T> {
        self.at += 1;
        self.row.get(self.at - 1)
    }

    /// A JSON column: `None` when NULL or not valid JSON.
    pub(super) fn json(&mut self) -> rusqlite::Result<Option<Value>> {
        self.at += 1;
        json_col(self.row, self.at - 1)
    }

    fn span(&mut self) -> rusqlite::Result<Option<(f64, f64)>> {
        let (a, b): (Option<f64>, Option<f64>) = (self.take()?, self.take()?);
        Ok(a.zip(b))
    }

    /// What an outer join found, if anything. The first column is never NULL in the table.
    pub(super) fn maybe<T: Stored>(&mut self) -> rusqlite::Result<Option<T>> {
        if self.row.get_ref(self.at)? == ValueRef::Null {
            self.at += T::COLUMNS.split(", ").count();
            return Ok(None);
        }
        T::read(self).map(Some)
    }
}

/// The rows `rest` (its `WHERE` and `ORDER BY`) picks out.
pub(super) fn many<T: Stored>(c: &Connection, rest: &str, with: impl Params) -> Result<Vec<T>> {
    let mut st = c.prepare_cached(&format!("SELECT {} FROM {} {rest}", T::COLUMNS, T::TABLE))?;
    let rows = st.query_map(with, |r| T::read(&mut Cells::of(r)))?;
    let rows = rows.collect::<rusqlite::Result<_>>()?;
    #[cfg(test)]
    STEPS.set(STEPS.get() + st.reset_status(rusqlite::StatementStatus::VmStep));
    Ok(rows)
}

#[cfg(test)]
thread_local! {
    /// How much work SQLite did for `many` on this thread, in steps.
    pub(super) static STEPS: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// The first of them, if there is any.
pub(super) fn one<T: Stored>(c: &Connection, rest: &str, with: impl Params) -> Result<Option<T>> {
    Ok(many(c, rest, with)?.into_iter().next())
}

impl FromSql for TitleKind {
    fn column_result(v: ValueRef) -> FromSqlResult<Self> {
        TitleKind::parse(v.as_str()?).ok_or(FromSqlError::InvalidType)
    }
}

impl FromSql for StorageKind {
    fn column_result(v: ValueRef) -> FromSqlResult<Self> {
        StorageKind::parse(v.as_str()?).ok_or(FromSqlError::InvalidType)
    }
}

/// A JSON column: `None` when NULL or not valid JSON.
pub(super) fn json_col(r: &Row, idx: usize) -> rusqlite::Result<Option<Value>> {
    let s: Option<String> = r.get(idx)?;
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

impl Stored for Title {
    const TABLE: &'static str = "titles";
    const COLUMNS: &'static str =
        "id, kind, title, sort_key, year, parent_id, show_id, season_num, episode_num, \
        tmdb_id, metadata_json, added_at, updated_at";

    fn read(cells: &mut Cells) -> rusqlite::Result<Self> {
        Ok(Title {
            id: cells.take()?,
            kind: cells.take()?,
            title: cells.take()?,
            sort_key: cells.take()?,
            year: cells.take()?,
            parent_id: cells.take()?,
            show_id: cells.take()?,
            season_num: cells.take()?,
            episode_num: cells.take()?,
            tmdb_id: cells.take()?,
            metadata: cells.json()?,
            added_at: cells.take()?,
            updated_at: cells.take()?,
        })
    }
}

impl Title {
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

/// A stretch of film as the apps read it.
pub(super) fn span_json((start, end): (f64, f64)) -> Value {
    let mut o = Value::obj();
    o.push("start", start);
    o.push("end", end);
    o
}

impl Stored for Edition {
    const TABLE: &'static str = "editions";
    const COLUMNS: &'static str =
        "id, title_id, label, duration_ms, chapters_json, intro_start_s, intro_end_s, \
        credits_start_s, credits_end_s, is_default, created_at";

    fn read(cells: &mut Cells) -> rusqlite::Result<Self> {
        Ok(Edition {
            id: cells.take()?,
            title_id: cells.take()?,
            label: cells.take()?,
            duration_ms: cells.take()?,
            chapters: cells.json()?,
            intro: cells.span()?,
            credits: cells.span()?,
            is_default: cells.take()?,
            created_at: cells.take()?,
        })
    }
}

impl Edition {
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

impl Stored for MediaFile {
    const TABLE: &'static str = "files";
    const COLUMNS: &'static str =
        "id, edition_id, identity_key, filename, size_bytes, duration_ms, mediainfo_json, \
        manifest_json, thumb_count, added_at";

    fn read(cells: &mut Cells) -> rusqlite::Result<Self> {
        Ok(MediaFile {
            id: cells.take()?,
            edition_id: cells.take()?,
            identity_key: cells.take()?,
            filename: cells.take()?,
            size_bytes: cells.take()?,
            duration_ms: cells.take()?,
            mediainfo: cells.json()?,
            manifest: cells.json()?,
            thumb_count: cells.take()?,
            added_at: cells.take()?,
        })
    }
}

impl MediaFile {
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

impl Stored for StorageLocation {
    const TABLE: &'static str = "storage_locations";
    const COLUMNS: &'static str =
        "id, file_id, kind, local_path, rel_path, infohash, torbox_torrent_id, \
        torbox_file_id, cache_key, cached_bytes, device_id, available, updated_at";

    fn read(cells: &mut Cells) -> rusqlite::Result<Self> {
        Ok(StorageLocation {
            id: cells.take()?,
            file_id: cells.take()?,
            kind: cells.take()?,
            local_path: cells.take()?,
            rel_path: cells.take()?,
            infohash: cells.take()?,
            torbox_torrent_id: cells.take()?,
            torbox_file_id: cells.take()?,
            cache_key: cells.take()?,
            cached_bytes: cells.take()?,
            device_id: cells.take()?,
            available: cells.take()?,
            updated_at: cells.take()?,
        })
    }
}

impl StorageLocation {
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
