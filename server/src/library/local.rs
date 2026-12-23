//! The library folder, as the database has it: its videos, its films and shows, and what was
//! found out about each file (its details, and the intro and credits heard in it).

use super::media_info::named_in_chapters;
use super::model::{json_col, json_text, StorageKind, TitleKind};
use super::store::{get_file, update_timeline, Timeline};
use super::{Library, Result, Span};
use crate::library::folder::{path_id, title_folder};
use crate::library::markers;
use rusqlite::{params, Connection, OptionalExtension, Row};
use shared::json::Value;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// What a file's container and first packets say (`MInfo`), as `media_info` read them.
#[derive(Clone, Debug, PartialEq)]
pub struct Details {
    pub info: Value,
    /// `media_info::MI_VERSION` when it was read.
    pub version: i64,
    /// `media_info::AR_VERSION` when the shape of its picture was measured (0: not yet).
    pub shape_version: i64,
}

/// What listening to an episode found (`markers`), in seconds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Heard {
    /// How many other episodes it was compared with.
    pub peers: usize,
    pub intro: Option<Span>,
    pub credits: Option<Span>,
}

/// A film or episode in the library folder.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalVideo {
    pub file_id: String,
    pub kind: TitleKind,
    /// The film's, or the episode's show's.
    pub title: String,
    pub year: i32,
    pub season: i32,
    pub episode: i32,
    /// Inside the library, `/`-separated.
    pub rel: String,
    pub path: PathBuf,
    pub size: i64,
    pub details: Option<Details>,
    pub heard: Option<Heard>,
}

impl LocalVideo {
    /// The id the apps know it by.
    pub fn app_id(&self) -> String {
        path_id(&self.rel)
    }

    /// The film's or show's folder inside the library.
    pub fn folder(&self) -> &str {
        title_folder(&self.rel)
    }

    /// The intro and credits its own chapters name.
    pub fn named_marks(&self) -> (Option<Span>, Option<Span>) {
        named_in_chapters(self.details.as_ref().map(|d| &d.info))
    }
}

/// A film or show in the library folder.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalTitle {
    /// The id the apps know it by.
    pub app_id: String,
    pub kind: TitleKind,
    pub title: String,
    pub year: i32,
    /// Inside the library. TMDB's matches are kept by it.
    pub folder: String,
    pub size: i64,
    /// A show's, as (season, episode).
    pub episodes: Vec<(i32, i32)>,
}

impl LocalTitle {
    pub fn seasons(&self) -> Vec<i32> {
        let seasons: BTreeSet<i32> = self.episodes.iter().map(|e| e.0).collect();
        seasons.into_iter().collect()
    }

    /// How many things this is to the apps: a film, or a show with its seasons and episodes.
    pub fn items(&self) -> usize {
        1 + self.seasons().len() + self.episodes.len()
    }
}

fn span(r: &Row, at: usize) -> rusqlite::Result<Option<Span>> {
    let (start, end): (Option<f64>, Option<f64>) = (r.get(at)?, r.get(at + 1)?);
    Ok(start.zip(end))
}

fn local_video(r: &Row) -> rusqlite::Result<LocalVideo> {
    let kind: String = r.get(1)?;
    let version: i64 = r.get(9)?;
    let info = json_col(r, 11)?.filter(|_| version > 0);
    let shape_version = r.get(10)?;
    let peers: Option<i64> = r.get(12)?;
    let (intro, credits) = (span(r, 13)?, span(r, 15)?);
    Ok(LocalVideo {
        file_id: r.get(0)?,
        kind: TitleKind::parse(&kind).unwrap_or(TitleKind::Movie),
        title: r.get(2)?,
        year: r.get(3)?,
        season: r.get(4)?,
        episode: r.get(5)?,
        rel: r.get(6)?,
        path: PathBuf::from(r.get::<_, String>(7)?),
        size: r.get(8)?,
        details: info.map(|info| Details {
            info,
            version,
            shape_version,
        }),
        heard: peers.map(|peers| Heard {
            peers: peers.max(0) as usize,
            intro,
            credits,
        }),
    })
}

pub(super) fn heard_in(c: &Connection, file_id: &str) -> Result<Option<Heard>> {
    let mut st = c.prepare_cached(
        "SELECT peers, intro_start_s, intro_end_s, credits_start_s, credits_end_s
         FROM heard WHERE file_id = ?1 AND version = ?2",
    )?;
    let heard = st.query_row(params![file_id, markers::VERSION], |r| {
        Ok(Heard {
            peers: r.get::<_, i64>(0)?.max(0) as usize,
            intro: span(r, 1)?,
            credits: span(r, 3)?,
        })
    });
    Ok(heard.optional()?)
}

/// The details of a file on this disk, if any version read it.
pub(super) fn details_of(c: &Connection, file_id: &str) -> Result<Option<Details>> {
    let mut st = c.prepare_cached(
        "SELECT mediainfo_json, info_version, shape_version FROM files
         WHERE id = ?1 AND info_version > 0",
    )?;
    let found = st.query_row([file_id], |r| Ok((json_col(r, 0)?, r.get(1)?, r.get(2)?)));
    let found = found.optional()?;
    Ok(found.and_then(|(info, version, shape_version)| {
        Some(Details {
            info: info?,
            version,
            shape_version,
        })
    }))
}

pub(super) fn save_details(c: &Connection, file_id: &str, d: &Details) -> Result<()> {
    c.execute(
        "UPDATE files SET mediainfo_json = ?2, info_version = ?3, shape_version = ?4,
             duration_ms = COALESCE(?5, duration_ms)
         WHERE id = ?1",
        params![
            file_id,
            json_text(Some(&d.info)),
            d.version,
            d.shape_version,
            Timeline::of(Some(&d.info)).duration_ms,
        ],
    )?;
    Ok(())
}

pub(super) fn save_heard(c: &Connection, file_id: &str, h: &Heard) -> Result<()> {
    c.execute(
        "INSERT OR REPLACE INTO heard (file_id, version, peers, intro_start_s, intro_end_s,
             credits_start_s, credits_end_s)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            file_id,
            markers::VERSION,
            h.peers as i64,
            h.intro.map(|s| s.0),
            h.intro.map(|s| s.1),
            h.credits.map(|s| s.0),
            h.credits.map(|s| s.1),
        ],
    )?;
    Ok(())
}

/// Brings an edition's timeline up to date with what its file says. Chapters that name the
/// intro and credits win; what listening found fills the gaps, for episodes only.
pub(super) fn retime(c: &Connection, file_id: &str, kind: TitleKind) -> Result<()> {
    let Some(file) = get_file(c, file_id)? else {
        return Ok(());
    };
    let (intro, credits) = named_in_chapters(file.mediainfo.as_ref());
    let heard = match kind {
        TitleKind::Episode => heard_in(c, file_id)?.unwrap_or_default(),
        _ => Heard::default(),
    };
    let timeline = Timeline {
        intro: intro.or(heard.intro),
        credits: credits.or(heard.credits),
        ..Timeline::of(file.mediainfo.as_ref())
    };
    let files = "SELECT COUNT(*) FROM files WHERE edition_id = ?1";
    let files: i64 = c.query_row(files, [&file.edition_id], |r| r.get(0))?;
    update_timeline(c, &file.edition_id, &timeline, files == 1)
}

fn kind_of(c: &Connection, file_id: &str) -> Result<TitleKind> {
    let kind: String = c.query_row(
        "SELECT t.kind FROM files f JOIN editions e ON e.id = f.edition_id
             JOIN titles t ON t.id = e.title_id
         WHERE f.id = ?1",
        [file_id],
        |r| r.get(0),
    )?;
    Ok(TitleKind::parse(&kind).unwrap_or(TitleKind::Movie))
}

impl Library {
    /// Every video in the library folder: films, then each show's episodes in order.
    pub fn local_videos(&self) -> Result<Vec<LocalVideo>> {
        let c = self.lock();
        let mut st = c.prepare_cached(
            "SELECT f.id, t.kind, COALESCE(s.title, t.title), COALESCE(s.year, t.year),
                 COALESCE(t.season_num, 0), COALESCE(t.episode_num, 0), l.rel_path,
                 COALESCE(l.local_path, ''), f.size_bytes, f.info_version, f.shape_version,
                 f.mediainfo_json, h.peers, h.intro_start_s, h.intro_end_s, h.credits_start_s,
                 h.credits_end_s
             FROM storage_locations l
                 JOIN files f ON f.id = l.file_id
                 JOIN editions e ON e.id = f.edition_id
                 JOIN titles t ON t.id = e.title_id
                 LEFT JOIN titles s ON s.id = t.show_id
                 LEFT JOIN heard h ON h.file_id = f.id AND h.version = ?1
             WHERE l.kind = 'local_permanent' AND l.available = 1 AND l.rel_path IS NOT NULL
             ORDER BY t.kind <> 'movie', COALESCE(s.sort_key, t.sort_key), t.show_id,
                 t.season_num, t.episode_num, l.rel_path",
        )?;
        let rows = st.query_map([markers::VERSION], local_video)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The films and shows in the library folder.
    pub fn local_titles(&self) -> Result<Vec<LocalTitle>> {
        let mut titles: Vec<LocalTitle> = Vec::new();
        for v in self.local_videos()? {
            let folder = v.folder().to_string();
            let show = v.kind == TitleKind::Episode;
            let known = titles.iter_mut().rfind(|t| show && t.folder == folder);
            if let Some(known) = known {
                known.size += v.size;
                known.episodes.push((v.season, v.episode));
                continue;
            }
            titles.push(LocalTitle {
                app_id: if show { path_id(&folder) } else { v.app_id() },
                kind: if show {
                    TitleKind::Show
                } else {
                    TitleKind::Movie
                },
                title: v.title,
                year: v.year,
                folder,
                size: v.size,
                episodes: if show {
                    vec![(v.season, v.episode)]
                } else {
                    Vec::new()
                },
            });
        }
        Ok(titles)
    }

    /// Where in the library folder the film or episode with this id is.
    pub fn local_rel(&self, app_id: &str) -> Result<Option<String>> {
        let found = self.by_app_id(app_id)?;
        let mut places = found.into_iter().flat_map(|f| f.locations);
        let here = places.find(|l| l.available && l.kind == StorageKind::LocalPermanent);
        Ok(here.and_then(|l| l.rel_path))
    }

    /// Keeps what was read out of a file, and shows it.
    pub fn save_details(&self, file_id: &str, details: &Details) -> Result<()> {
        self.learn(file_id, |c| save_details(c, file_id, details))
    }

    /// Keeps what was heard in an episode, and shows it.
    pub fn save_heard(&self, file_id: &str, heard: &Heard) -> Result<()> {
        self.learn(file_id, |c| save_heard(c, file_id, heard))
    }

    fn learn(&self, file_id: &str, save: impl FnOnce(&Connection) -> Result<()>) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        // It may have been deleted while it was looked into.
        if get_file(&tx, file_id)?.is_some() {
            save(&tx)?;
            retime(&tx, file_id, kind_of(&tx, file_id)?)?;
        }
        tx.commit()?;
        Ok(())
    }
}
