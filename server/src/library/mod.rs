//! What there is to watch, and what was watched: one SQLite file (`<state>/v2/library.db`)
//! holding every film and show the server knows, wherever its bytes live, and how far each
//! person is.
//!
//! - `folder` reads the names in the library folder, and `gather` brings those and TorBox's
//!   films into the database. `local` is the folder as the database has it.
//! - `media_info`, `markers` and `tmdb` find out more about the films. That is kept in the
//!   database too; `old_files` brings in what older servers kept beside it.
//! - `store` keeps titles, editions, files and places; `progress` where each person got to,
//!   and `profiles` who there is.
//! - `letting_go` takes out what was deleted.
//! - `for_apps` shows it all to the apps, `for_manager` to the manager's page.
//!
//! The model is `Title → Edition → File → StorageLocation`:
//!
//! * a **Title** is the work: a film, a show, one of its seasons or one episode;
//! * an **Edition** is one cut of a film or episode (Theatrical, Director's Cut, IMAX…), with
//!   its own timeline, so its own chapters, intro and credits and its own watch progress;
//! * a **File** is one exact encode of an edition, known by an immutable `identity_key`
//!   (`local:<path in library>` or `torbox:<infohash>:<file id>:<size>`), never a URL and
//!   never TorBox's per-upload torrent id;
//! * a **StorageLocation** is where a file's bytes can be read right now: the library folder,
//!   TorBox, the server's sparse cache, or a phone's offline copy.
//!
//! Editions are never merged on a guess. A file only joins an existing edition when it *is*
//! the same file (same `identity_key`), or when someone merges editions by hand;
//! the manager's page only points out likely pairs.
//!
//! Watch progress is per profile and per edition (`progress`), so local, TorBox, mixed and
//! offline playback all share one record, and `(session, seq)` ordering keeps a phone's late
//! offline upload from undoing newer playback elsewhere.
//!
//! Ids the apps were given keep their meaning for good (`v1_aliases`).

pub mod folder;
mod for_apps;
mod for_manager;
pub mod markers;
pub mod media_info;
pub mod names;
pub mod profiles;
pub mod tmdb;

mod gather;
mod letting_go;
mod local;
mod model;
mod old_files;
mod progress;
mod schema;
mod store;
mod strips;

pub use for_apps::{AppId, Found};
pub use gather::{SyncReport, TitleHint};
pub use letting_go::{Bundle, Held};
pub use local::{Details, Heard, LocalTitle, LocalVideo};
pub use model::{Edition, MediaFile, StorageKind, StorageLocation, Title, TitleKind};
pub use old_files::OldFiles;
pub use progress::{Report, WatchState};
pub use store::{edition_label, CloudFile};
pub use strips::ThumbJob;

use rusqlite::Connection;
use shared::json::Value;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The database's file name inside the state folder.
pub const DB_FILE: &str = "library.db";

#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    Io(std::io::Error),
    /// No row with that id.
    NotFound(String),
    /// The call doesn't make sense for these rows (merging editions of two titles…).
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Sql(e) => write!(f, "library database: {e}"),
            Error::Io(e) => write!(f, "library database: {e}"),
            Error::NotFound(what) => write!(f, "not in the library: {what}"),
            Error::Invalid(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Error {
        Error::Sql(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// The library database. Every call takes the one connection for its whole length, so calls
/// never interleave and never wait on each other in a cycle; write paths run in a transaction.
pub struct Library {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
    names: Mutex<Names>,
}

/// How the library is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    /// How many rows were ever written since the start.
    rows: i64,
    /// Bytes in the scrub strips still being made.
    strips: u64,
}

/// What searches look through (`for_apps::searched`), by title.
#[derive(Default)]
struct Names {
    /// The `Library::version` it is of.
    version: Option<Version>,
    lines: Vec<(String, String)>,
}

/// The library as it is at one moment. All that is read through it is one transaction, so
/// SQLite takes its locks once and not for every query.
struct Reading<'a>(MutexGuard<'a, Connection>);

impl std::ops::Deref for Reading<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.0
    }
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("COMMIT");
    }
}

impl Library {
    /// Opens (creating if needed) `<v2_dir>/library.db` and brings its schema up to date.
    pub fn open(v2_dir: &Path) -> Result<Library> {
        std::fs::create_dir_all(v2_dir)?;
        let path = v2_dir.join(DB_FILE);
        let conn = Connection::open(&path)?;
        Library::setup(conn, Some(path))
    }

    /// A database in memory, for tests.
    pub fn open_in_memory() -> Result<Library> {
        Library::setup(Connection::open_in_memory()?, None)
    }

    fn setup(mut conn: Connection, path: Option<PathBuf>) -> Result<Library> {
        // `journal_mode` answers with the mode it settled on ("memory" for an in-memory db).
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "cache_size", -8000)?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        schema::migrate(&mut conn)?;
        Ok(Library {
            conn: Mutex::new(conn),
            path,
            names: Mutex::default(),
        })
    }

    /// Where the database lives (`None` in memory).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn read(&self) -> Result<Reading<'_>> {
        let c = self.lock();
        c.execute_batch("BEGIN")?;
        Ok(Reading(c))
    }

    /// What was made from the library stays good for as long as this is the same.
    pub fn version(&self) -> Result<Version> {
        let strips = self.strips_version();
        let c = self.lock();
        let mut st = c.prepare_cached("SELECT total_changes()")?;
        let rows = st.query_row([], |r| r.get(0))?;
        Ok(Version { rows, strips })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic mid-call rolled its transaction back when the guard dropped: the connection
        // itself is still sound.
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A stretch of a film or episode: from and to, in seconds.
pub type Span = (f64, f64);

/// An object with only the given fields, in that order, without the empty ones.
fn fields(v: &Value, wanted: &[&str]) -> Value {
    let empty = |x: &Value| match x {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Num(n) => *n == 0.0,
        Value::Str(s) => s.is_empty(),
        Value::Arr(a) => a.is_empty(),
        Value::Obj(_) => false,
    };
    let mut out = Value::obj();
    for f in wanted {
        if let Some(x) = v.get(f).filter(|x| !empty(x)) {
            out.push(f, x.clone());
        }
    }
    out
}

/// Unix seconds, to the millisecond.
fn now_f64() -> f64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0.0, |d| d.as_millis() as f64 / 1000.0)
}

/// A short, stable, opaque id: `prefix` and 16 hex digits of the seed's SHA-1.
pub(crate) fn opaque_id(prefix: &str, seed: &str) -> String {
    let h = crate::hash::sha1(seed.as_bytes());
    format!("{prefix}{}", crate::hash::hex(&h[..8]))
}

#[cfg(test)]
mod tests;
