//! The database's tables, as numbered migrations. A database records each migration it has
//! run in `schema_migrations`; opening it runs the missing ones in order, each in its own
//! transaction, so a crash leaves it at the last whole version.

use rusqlite::{Connection, OptionalExtension};

/// `(version, SQL)`, oldest first. Never edit a released entry: add a new one.
pub const MIGRATIONS: &[(i64, &str)] = &[(1, V1), (2, V2), (3, V3)];

/// A title taken off the manager's list, kept for where people are in it until it is back.
const V2: &str = "ALTER TABLE titles ADD COLUMN forgotten INTEGER NOT NULL DEFAULT 0";

/// What was found out about the videos in the library folder, and TMDB's answers. Both were
/// JSON files before (`old_files`).
const V3: &str = r#"
-- Which version of `media_info` read the file on this disk (0: none did), and which measured
-- the shape of its picture.
ALTER TABLE files ADD COLUMN info_version INTEGER NOT NULL DEFAULT 0;
ALTER TABLE files ADD COLUMN shape_version INTEGER NOT NULL DEFAULT 0;
-- Intro and credits found by listening to an episode (`markers`).
CREATE TABLE heard (
    file_id         TEXT PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    version         INTEGER NOT NULL,
    -- How many other episodes it was compared with.
    peers           INTEGER NOT NULL,
    intro_start_s   REAL,
    intro_end_s     REAL,
    credits_start_s REAL,
    credits_end_s   REAL
);
-- Which title a film's or show's folder is (0: TMDB has none that fits).
CREATE TABLE tmdb_matches (
    folder  TEXT PRIMARY KEY,
    tmdb_id INTEGER NOT NULL,
    -- A person picked it.
    by_hand INTEGER NOT NULL DEFAULT 0,
    at      REAL NOT NULL
);
CREATE TABLE tmdb_details (
    kind         TEXT NOT NULL CHECK (kind IN ('movie', 'show', 'season')),
    -- TMDB's id; a season's is `<show>/<number>`.
    key          TEXT NOT NULL,
    details_json TEXT NOT NULL,
    PRIMARY KEY (kind, key)
);
"#;

const V1: &str = r#"
CREATE TABLE titles (
    id            TEXT PRIMARY KEY,
    kind          TEXT NOT NULL CHECK (kind IN ('movie', 'show', 'season', 'episode')),
    title         TEXT NOT NULL,
    sort_key      TEXT NOT NULL,
    -- `names::norm_title(title)`: how titles from different sources are matched.
    norm_title    TEXT NOT NULL DEFAULT '',
    year          INTEGER NOT NULL DEFAULT 0,
    parent_id     TEXT REFERENCES titles(id) ON DELETE CASCADE,
    show_id       TEXT REFERENCES titles(id) ON DELETE CASCADE,
    season_num    INTEGER,
    episode_num   INTEGER,
    tmdb_id       INTEGER,
    metadata_json TEXT,
    added_at      INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL
);
CREATE INDEX titles_parent ON titles(parent_id);
CREATE INDEX titles_show ON titles(show_id);
CREATE INDEX titles_match ON titles(kind, norm_title, year);
CREATE INDEX titles_tmdb ON titles(kind, tmdb_id) WHERE tmdb_id IS NOT NULL;
CREATE UNIQUE INDEX titles_one_season ON titles(parent_id, season_num) WHERE kind = 'season';

CREATE TABLE editions (
    id              TEXT PRIMARY KEY,
    title_id        TEXT NOT NULL REFERENCES titles(id) ON DELETE CASCADE,
    label           TEXT NOT NULL DEFAULT 'Default',
    duration_ms     INTEGER,
    chapters_json   TEXT,
    intro_start_s   REAL,
    intro_end_s     REAL,
    credits_start_s REAL,
    credits_end_s   REAL,
    is_default      INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL
);
CREATE INDEX editions_title ON editions(title_id);

CREATE TABLE files (
    id             TEXT PRIMARY KEY,
    edition_id     TEXT NOT NULL REFERENCES editions(id) ON DELETE CASCADE,
    identity_key   TEXT NOT NULL UNIQUE,
    filename       TEXT NOT NULL,
    size_bytes     INTEGER NOT NULL DEFAULT 0,
    duration_ms    INTEGER,
    mediainfo_json TEXT,
    manifest_json  TEXT,
    thumb_count    INTEGER NOT NULL DEFAULT 0,
    added_at       INTEGER NOT NULL
);
CREATE INDEX files_edition ON files(edition_id);

CREATE TABLE storage_locations (
    id                INTEGER PRIMARY KEY,
    file_id           TEXT NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    kind              TEXT NOT NULL CHECK (kind IN
                        ('local_permanent', 'torbox_remote', 'managed_sparse_cache', 'device_offline')),
    local_path        TEXT,
    rel_path          TEXT,
    infohash          TEXT,
    torbox_torrent_id INTEGER,
    torbox_file_id    INTEGER,
    cache_key         TEXT,
    cached_bytes      INTEGER,
    -- '' for every kind but device_offline, so the upsert key below is never NULL.
    device_id         TEXT NOT NULL DEFAULT '',
    available         INTEGER NOT NULL DEFAULT 1,
    updated_at        INTEGER NOT NULL,
    UNIQUE (file_id, kind, device_id)
);
CREATE INDEX storage_file ON storage_locations(file_id);
-- A path in the library holds one file.
CREATE UNIQUE INDEX storage_local_rel ON storage_locations(rel_path)
    WHERE kind = 'local_permanent' AND rel_path IS NOT NULL;
CREATE INDEX storage_torbox ON storage_locations(torbox_torrent_id, torbox_file_id)
    WHERE kind = 'torbox_remote';

CREATE TABLE v1_aliases (
    v1_id      TEXT PRIMARY KEY,
    title_id   TEXT NOT NULL REFERENCES titles(id) ON DELETE CASCADE,
    edition_id TEXT REFERENCES editions(id) ON DELETE SET NULL,
    file_id    TEXT REFERENCES files(id) ON DELETE CASCADE,
    -- movie/episode name a file; show/season a title; legacy is an old `tb_<torrent>_<file>`.
    kind       TEXT NOT NULL CHECK (kind IN ('movie', 'show', 'season', 'episode', 'legacy')),
    rel_path   TEXT
);
CREATE INDEX v1_aliases_title ON v1_aliases(title_id);
CREATE INDEX v1_aliases_file ON v1_aliases(file_id);

CREATE TABLE watch_state (
    profile_id   TEXT NOT NULL,
    edition_id   TEXT NOT NULL REFERENCES editions(id) ON DELETE CASCADE,
    title_id     TEXT NOT NULL REFERENCES titles(id) ON DELETE CASCADE,
    pos_ms       INTEGER NOT NULL DEFAULT 0,
    dur_ms       INTEGER NOT NULL DEFAULT 0,
    watched      INTEGER NOT NULL DEFAULT 0,
    plays        INTEGER NOT NULL DEFAULT 0,
    audio_pref   TEXT,
    sub_pref     TEXT,
    last_file_id TEXT REFERENCES files(id) ON DELETE SET NULL,
    updated_at   REAL NOT NULL,
    PRIMARY KEY (profile_id, edition_id),
    -- Not started, part-way or finished: never finished *and* part-way.
    CHECK (NOT (watched = 1 AND pos_ms > 0))
);
CREATE INDEX watch_title ON watch_state(profile_id, title_id);
CREATE INDEX watch_recent ON watch_state(profile_id, updated_at);

CREATE TABLE watch_sequences (
    profile_id TEXT NOT NULL,
    edition_id TEXT NOT NULL REFERENCES editions(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL,
    last_seq   INTEGER NOT NULL,
    updated_at REAL NOT NULL,
    PRIMARY KEY (profile_id, edition_id, session_id)
);
"#;

pub fn current_version(conn: &Connection) -> rusqlite::Result<i64> {
    let has_table: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if has_table.is_none() {
        return Ok(0);
    }
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |r| r.get(0),
    )
}

/// Runs every migration the database hasn't seen.
pub fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version    INTEGER PRIMARY KEY,
             applied_at INTEGER NOT NULL
         )",
    )?;
    let have = current_version(conn)?;
    for &(version, sql) in MIGRATIONS.iter().filter(|(v, _)| *v > have) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
            (version, crate::unix_now()),
        )?;
        tx.commit()?;
    }
    Ok(())
}
