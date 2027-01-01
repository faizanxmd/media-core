//! Where each person got to: per profile and per edition, in the library database.
//!
//! An edition is not started (pos 0, not watched), part-way (pos > 0, not watched) or
//! finished (pos 0, watched); a rewatch is part-way again and `plays` keeps the history. Past
//! 90% or a reported end counts as finished; opening and closing straight away records
//! nothing. Reports carry `(session, seq)` from the player: within a session a sequence
//! number at or below the last one seen is dropped, and any report older than what is known
//! (`at`) is dropped, so a phone uploading offline progress late can't undo what was watched
//! elsewhere since.
//!
//! Titles roll up their editions: a film is watched if any edition is, and its progress is
//! that of the edition played last, whichever copy is played next. A show is worked through
//! episode by episode the same way.

use super::for_apps::{edition_shown, need_app_id, other_copy, Found};
use super::model::{many, one, Cells, Edition, Stored, Title, TitleKind};
use super::store::{
    edition_available, episodes_of, need_edition, need_title, title_available, Episode,
};
use super::{now_f64, Error, Library, Result};
use crate::refused::{Refused, Why};
use rusqlite::{params, Connection, OptionalExtension};
use shared::json::Value;
use std::collections::{HashMap, HashSet};

/// Sessions remembered per profile and edition: plenty for a retried report after a restart
/// or a device switch, without growing for ever.
const KEEP_SESSIONS: i64 = 8;
/// Shows untouched this long drop off Continue Watching.
const CONTINUE_WINDOW_SECS: f64 = 120.0 * 86400.0;

/// One profile's progress in one edition.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchState {
    pub profile_id: String,
    pub edition_id: String,
    pub title_id: String,
    pub pos_ms: i64,
    pub dur_ms: i64,
    pub watched: bool,
    pub plays: i64,
    pub last_file_id: Option<String>,
    /// Last activity, unix seconds.
    pub updated_at: f64,
}

impl Stored for WatchState {
    const TABLE: &'static str = "watch_state";
    const COLUMNS: &'static str =
        "profile_id, edition_id, title_id, pos_ms, dur_ms, watched, plays, last_file_id, \
        updated_at";

    fn read(cells: &mut Cells) -> rusqlite::Result<Self> {
        Ok(WatchState {
            profile_id: cells.take()?,
            edition_id: cells.take()?,
            title_id: cells.take()?,
            pos_ms: cells.take()?,
            dur_ms: cells.take()?,
            watched: cells.take()?,
            plays: cells.take()?,
            last_file_id: cells.take()?,
            updated_at: cells.take()?,
        })
    }
}

impl WatchState {
    fn empty(profile_id: &str, e: &Edition) -> WatchState {
        WatchState {
            profile_id: profile_id.to_string(),
            edition_id: e.id.clone(),
            title_id: e.title_id.clone(),
            pos_ms: 0,
            dur_ms: 0,
            watched: false,
            plays: 0,
            last_file_id: None,
            updated_at: 0.0,
        }
    }

    /// Started and not finished.
    pub fn part_way(&self) -> bool {
        self.pos_ms > 0 && !self.watched
    }

    /// As the apps read it.
    pub fn for_app(&self) -> Value {
        let mut v = Value::obj();
        v.push("pos", self.pos_ms);
        if self.dur_ms != 0 {
            v.push("dur", self.dur_ms);
        }
        v.push("watched", self.watched);
        if self.plays != 0 {
            v.push("plays", self.plays);
        }
        v.push("at", self.updated_at);
        v
    }

    /// The same, plus the edition.
    pub fn to_json(&self) -> Value {
        let mut v = self.for_app();
        v.push("edition_id", self.edition_id.as_str());
        v
    }
}

/// A position report from a player.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub pos_ms: i64,
    pub dur_ms: i64,
    /// The player reached the end.
    pub ended: bool,
    /// When it happened, unix seconds (0: now). Reports saved offline carry their own time.
    pub at: f64,
    /// `(session, seq)`: the player's session and this report's number in it.
    pub order: Option<(String, i64)>,
}

/// A title's progress, rolled up over its editions (or, for a show or season, episodes).
#[derive(Clone, Debug, PartialEq)]
pub struct TitleWatch {
    pub title_id: String,
    /// A film or episode: some edition is finished. A show or season: every episode is.
    pub watched: bool,
    /// Plays over every edition (and episode).
    pub plays: i64,
    /// The edition played last, whatever its state.
    pub last: Option<WatchState>,
    /// The most recent part-way edition.
    pub active: Option<WatchState>,
    /// Shows and seasons: episodes not finished, of `total`.
    pub unseen: usize,
    pub total: usize,
}

impl TitleWatch {
    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("watched", self.watched);
        if self.plays != 0 {
            v.push("plays", self.plays);
        }
        if let Some(l) = &self.last {
            v.push("at", l.updated_at);
        }
        if let Some(a) = &self.active {
            v.push("active", a.to_json());
        }
        if self.total > 0 {
            v.push("unseen", self.unseen);
            v.push("total", self.total);
        }
        v
    }
}

/// A Continue Watching entry: a film part-way through, or where you are in a show.
#[derive(Clone, Debug, PartialEq)]
pub struct ContinueEntry {
    /// The film or episode to play.
    pub title_id: String,
    /// The edition to play it in.
    pub edition_id: String,
    /// The show, for an episode.
    pub show_id: Option<String>,
    /// Last activity, unix seconds.
    pub at: f64,
    /// How far the profile is in the film or episode, perhaps in a copy that is gone since
    /// (none for a show's next, unstarted episode).
    pub state: Option<WatchState>,
}

// ---------------------------------------------------------------------------------------

pub(super) fn get_state(
    c: &Connection,
    profile: &str,
    edition: &str,
) -> Result<Option<WatchState>> {
    one(
        c,
        "WHERE profile_id = ?1 AND edition_id = ?2",
        [profile, edition],
    )
}

fn states_of_title(c: &Connection, profile: &str, title_id: &str) -> Result<Vec<WatchState>> {
    let rest = "WHERE profile_id = ?1 AND title_id = ?2 ORDER BY updated_at DESC";
    many(c, rest, [profile, title_id])
}

/// A profile's states by title, the most recent first.
pub(super) type StatesByTitle = HashMap<String, Vec<WatchState>>;

pub(super) fn states_by_title(c: &Connection, profile: &str) -> Result<StatesByTitle> {
    let mut out = StatesByTitle::new();
    for s in many::<WatchState>(
        c,
        "WHERE profile_id = ?1 ORDER BY updated_at DESC",
        [profile],
    )? {
        out.entry(s.title_id.clone()).or_default().push(s);
    }
    Ok(out)
}

fn write_state(c: &Connection, s: &WatchState) -> Result<()> {
    debug_assert!(!(s.watched && s.pos_ms > 0));
    c.execute(
        "INSERT INTO watch_state (profile_id, edition_id, title_id, pos_ms, dur_ms, watched,
             plays, last_file_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (profile_id, edition_id) DO UPDATE SET
             title_id = excluded.title_id, pos_ms = excluded.pos_ms,
             dur_ms = excluded.dur_ms, watched = excluded.watched, plays = excluded.plays,
             last_file_id = excluded.last_file_id, updated_at = excluded.updated_at",
        params![
            s.profile_id,
            s.edition_id,
            s.title_id,
            s.pos_ms,
            s.dur_ms,
            s.watched,
            s.plays,
            s.last_file_id,
            s.updated_at,
        ],
    )?;
    Ok(())
}

/// The state after a report (and whether anything was written).
pub(super) fn apply_report(
    c: &Connection,
    profile: &str,
    e: &Edition,
    file_id: &str,
    r: &Report,
) -> Result<WatchState> {
    let existing = get_state(c, profile, &e.id)?.unwrap_or_else(|| WatchState::empty(profile, e));
    if let Some((session, seq)) = &r.order {
        let last: Option<i64> = c
            .query_row(
                "SELECT last_seq FROM watch_sequences
                 WHERE profile_id = ?1 AND edition_id = ?2 AND session_id = ?3",
                params![profile, e.id, session],
                |row| row.get(0),
            )
            .optional()?;
        if last.is_some_and(|l| l >= *seq) {
            return Ok(existing);
        }
        let t = now_f64();
        c.execute(
            "INSERT INTO watch_sequences (profile_id, edition_id, session_id, last_seq, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (profile_id, edition_id, session_id) DO UPDATE SET
                 last_seq = excluded.last_seq, updated_at = excluded.updated_at",
            params![profile, e.id, session, seq, t],
        )?;
        c.execute(
            "DELETE FROM watch_sequences WHERE profile_id = ?1 AND edition_id = ?2
               AND session_id NOT IN (SELECT session_id FROM watch_sequences
                   WHERE profile_id = ?1 AND edition_id = ?2
                   ORDER BY updated_at DESC, rowid DESC LIMIT ?3)",
            params![profile, e.id, KEEP_SESSIONS],
        )?;
    }
    if r.at > 0.0 && r.at < existing.updated_at {
        return Ok(existing);
    }
    let pos = r.pos_ms.max(0);
    let next_dur = existing.dur_ms.max(r.dur_ms.max(0));
    let past_90 = next_dur > 0 && (pos as i128) * 10 >= (next_dur as i128) * 9;
    if !r.ended && !past_90 && pos < 20_000 && existing.pos_ms == 0 {
        // Opened and closed straight away: nothing to remember.
        return Ok(existing);
    }
    let mut s = existing;
    s.dur_ms = next_dur;
    s.updated_at = if r.at <= 0.0 { now_f64() } else { r.at };
    if r.ended || past_90 {
        if !s.watched {
            s.plays += 1; // once per viewing
        }
        s.watched = true;
        s.pos_ms = 0;
    } else {
        s.watched = false;
        s.pos_ms = pos;
    }
    s.last_file_id = Some(file_id.to_string());
    write_state(c, &s)?;
    Ok(s)
}

/// Marks editions watched or not, by hand.
fn mark(c: &Connection, profile: &str, e: &Edition, watched: bool, at: f64) -> Result<()> {
    let mut s = get_state(c, profile, &e.id)?.unwrap_or_else(|| WatchState::empty(profile, e));
    if watched && !s.watched {
        s.plays += 1;
    }
    s.watched = watched;
    s.pos_ms = 0;
    s.updated_at = at;
    write_state(c, &s)
}

fn rollup(title_id: &str, states: &[WatchState]) -> TitleWatch {
    // `states` are most recent first.
    TitleWatch {
        title_id: title_id.to_string(),
        watched: states.iter().any(|s| s.watched),
        plays: states.iter().map(|s| s.plays).sum(),
        last: states.first().cloned(),
        active: states.iter().find(|s| s.part_way()).cloned(),
        unseen: 0,
        total: 0,
    }
}

/// A title's states, the most recent first.
fn states_of<'a>(states: &'a StatesByTitle, title_id: &str) -> &'a [WatchState] {
    states.get(title_id).map_or(&[], Vec::as_slice)
}

fn finished(states: &StatesByTitle, title_id: &str) -> bool {
    states_of(states, title_id).iter().any(|s| s.watched)
}

/// Where a profile, whose `states` these are, is in a title.
pub(super) fn title_summary(
    c: &Connection,
    states: &StatesByTitle,
    t: &Title,
) -> Result<TitleWatch> {
    if t.kind.playable() {
        return Ok(rollup(&t.id, states_of(states, &t.id)));
    }
    let eps = episodes_of(c, &t.id)?;
    let of_eps = eps.iter().flat_map(|e| states_of(states, &e.id));
    let mut all: Vec<WatchState> = of_eps.cloned().collect();
    all.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at));
    let mut out = rollup(&t.id, &all);
    out.total = eps.len();
    out.unseen = eps.iter().filter(|e| !finished(states, &e.id)).count();
    out.watched = out.total > 0 && out.unseen == 0;
    Ok(out)
}

/// Where a profile is in these episodes (in viewing order): the episode played last if it's
/// part-way, else the next one not finished; with when it was last there and the part-way
/// state. An episode is finished if any edition is; its activity is its latest edition's.
fn where_in_show(
    eps: &[Episode],
    states: &StatesByTitle,
) -> Option<(usize, f64, Option<WatchState>)> {
    let activity = eps.iter().enumerate().filter_map(|(n, ep)| {
        let mut of_ep = states_of(states, &ep.id).iter();
        Some((n, of_ep.find(|s| s.watched || s.pos_ms > 0)?))
    });
    let (n, last) = activity.max_by(|a, b| a.1.updated_at.total_cmp(&b.1.updated_at))?;
    if last.part_way() {
        return Some((n, last.updated_at, Some(last.clone())));
    }
    let mut after = eps.iter().skip(n + 1);
    let next = after.position(|ep| !finished(states, &ep.id))?;
    Some((n + 1 + next, last.updated_at, None))
}

/// The episodes of a show the server can play now, in viewing order.
fn playable_episodes(c: &Connection, show_id: &str) -> Result<Vec<Episode>> {
    let mut eps = Vec::new();
    for e in episodes_of(c, show_id)? {
        if title_available(c, &e.id)? {
            eps.push(e);
        }
    }
    Ok(eps)
}

impl Library {
    /// Where a player got to in the film or episode `app_id` names: recorded against its
    /// file's edition, wherever that file is stored. Returns the edition's state after it
    /// (unchanged when the report was stale or too short to count).
    pub fn report_progress(
        &self,
        profile_id: &str,
        app_id: &str,
        r: &Report,
    ) -> Result<WatchState> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        // A player that began with a copy deleted since plays the other one (`App::place`).
        let other = other_copy(&tx, app_id)?;
        let found = need_app_id(&tx, other.as_deref().unwrap_or(app_id))?;
        let Some((file, edition)) = found.file.zip(found.edition) else {
            let why = format!("{app_id} is not a film or episode");
            return Err(Error::Invalid(why));
        };
        let s = apply_report(&tx, profile_id, &edition, &file.id, r)?;
        tx.commit()?;
        Ok(s)
    }

    pub fn watch_state(&self, profile_id: &str, edition_id: &str) -> Result<Option<WatchState>> {
        get_state(&*self.read()?, profile_id, edition_id)
    }

    /// The most recent place any profile got to in the film or episode `app_id` names.
    pub fn latest_progress(&self, app_id: &str) -> Result<Option<WatchState>> {
        one(
            &*self.read()?,
            "WHERE edition_id = (SELECT f.edition_id FROM v1_aliases a
                 JOIN files f ON f.id = a.file_id WHERE a.v1_id = ?1)
             ORDER BY updated_at DESC LIMIT 1",
            [app_id],
        )
    }

    /// Marks a film or episode, or every episode of a show or season, finished or not, by
    /// hand. Finishing marks the edition `app_id` names, or the one the profile sees;
    /// unfinishing clears every edition.
    pub fn set_watched(&self, profile_id: &str, app_id: &str, watched: bool) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let Found { title, edition, .. } = need_app_id(&tx, app_id)?;
        let targets = match title.kind.playable() {
            true => vec![title.id],
            false => episodes_of(&tx, &title.id)?
                .into_iter()
                .map(|e| e.id)
                .collect(),
        };
        let at = now_f64();
        for t in &targets {
            let editions = match (&edition, watched) {
                (_, false) => {
                    let states = states_of_title(&tx, profile_id, t)?;
                    states.into_iter().map(|s| s.edition_id).collect()
                }
                (Some(e), true) => vec![e.id.clone()],
                (None, true) => edition_shown(&tx, profile_id, t)?.into_iter().collect(),
            };
            for id in editions {
                mark(&tx, profile_id, &need_edition(&tx, &id)?, watched, at)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Continue Watching: films whose latest activity is part-way, and where the profile is in
    /// each show it's working through (shows untouched for four months drop off), newest
    /// first. Only what the server can play now.
    pub fn continue_watching(&self, profile_id: &str, limit: usize) -> Result<Vec<ContinueEntry>> {
        let c = self.read()?;
        let states = states_by_title(&c, profile_id)?;
        let mut out: Vec<ContinueEntry> = Vec::new();
        let mut shows: HashSet<String> = HashSet::new();
        let mut st = c.prepare_cached(
            "SELECT id, show_id FROM titles WHERE id IN
                 (SELECT title_id FROM watch_state WHERE profile_id = ?1)",
        )?;
        let seen = st.query_map([profile_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for title in seen {
            let (title_id, show_id): (String, Option<String>) = title?;
            if let Some(show) = show_id {
                shows.insert(show);
                continue;
            }
            let latest = states_of(&states, &title_id).first();
            let Some(s) = latest.filter(|s| s.part_way()) else {
                continue;
            };
            let Some(edition_id) = edition_shown(&c, profile_id, &title_id)? else {
                continue;
            };
            if edition_available(&c, &edition_id)? {
                out.push(ContinueEntry {
                    title_id,
                    edition_id,
                    show_id: None,
                    at: s.updated_at,
                    state: Some(s.clone()),
                });
            }
        }
        let now = now_f64();
        for show_id in shows {
            let eps = playable_episodes(&c, &show_id)?;
            let Some((n, at, state)) = where_in_show(&eps, &states) else {
                continue;
            };
            if now - at > CONTINUE_WINDOW_SECS {
                continue;
            }
            let title_id = eps[n].id.clone();
            let Some(edition_id) = edition_shown(&c, profile_id, &title_id)? else {
                continue;
            };
            out.push(ContinueEntry {
                title_id,
                edition_id,
                show_id: Some(show_id),
                at,
                state,
            });
        }
        out.sort_by(|a, b| {
            b.at.total_cmp(&a.at)
                .then_with(|| a.title_id.cmp(&b.title_id))
        });
        out.truncate(limit);
        Ok(out)
    }

    /// What to play next in a show, or in one season of it: where the profile is in it
    /// (`continue_watching`'s rule), or its first episode if it hasn't started. `None` once
    /// it's caught up, unless it's to `replay`: the Play button of a finished show still
    /// plays something.
    pub(crate) fn episode_pick(
        &self,
        profile_id: &str,
        show_id: &str,
        season: Option<&str>,
        replay: bool,
    ) -> Result<Option<Title>> {
        let c = self.read()?;
        if need_title(&c, show_id)?.kind != TitleKind::Show {
            return Err(Error::Invalid(format!("{show_id} is not a show")));
        }
        let states = states_by_title(&c, profile_id)?;
        let mut eps = playable_episodes(&c, show_id)?;
        eps.retain(|e| season.is_none() || e.season_id.as_deref() == season);
        let started = |e: &Episode| {
            let mut of_ep = states_of(&states, &e.id).iter();
            of_ep.any(|s| s.watched || s.pos_ms > 0)
        };
        let next = match where_in_show(&eps, &states) {
            Some((n, _, _)) => eps.get(n),
            None if replay || !eps.iter().any(started) => {
                let unfinished = eps.iter().find(|e| !finished(&states, &e.id));
                unfinished.or(eps.first())
            }
            None => None,
        };
        next.map(|e| need_title(&c, &e.id)).transpose()
    }

    /// The episode after this one in its show (autoplay), the server can play.
    pub fn episode_after(&self, episode_id: &str) -> Result<Option<Title>> {
        let c = self.read()?;
        let Some(show) = need_title(&c, episode_id)?.show_id else {
            return Ok(None);
        };
        let eps = episodes_of(&c, &show)?;
        for e in eps.iter().skip_while(|e| e.id != episode_id).skip(1) {
            if title_available(&c, &e.id)? {
                return need_title(&c, &e.id).map(Some);
            }
        }
        Ok(None)
    }
}

impl Library {
    /// Takes a profile's whole history out, unless `save` (writing the list of profiles
    /// without it) fails.
    pub(super) fn delete_history(
        &self,
        profile_id: &str,
        save: impl FnOnce() -> std::result::Result<(), Refused>,
    ) -> std::result::Result<(), Refused> {
        let failed = |e: rusqlite::Error| Why::Unavailable.because(e.to_string());
        let mut c = self.lock();
        let tx = c.transaction().map_err(failed)?;
        for table in ["watch_sequences", "watch_state"] {
            let sql = format!("DELETE FROM {table} WHERE profile_id = ?1");
            tx.execute(&sql, [profile_id]).map_err(failed)?;
        }
        save()?;
        tx.commit().map_err(failed)
    }
}

/// Folds one edition's progress into another's (`merge_editions`): where a profile has both,
/// the more recent wins and plays add up.
pub(super) fn merge_watch(c: &Connection, keep: &str, absorb: &str) -> Result<()> {
    let moving: Vec<WatchState> = many(c, "WHERE edition_id = ?1", [absorb])?;
    for a in moving {
        let merged = match get_state(c, &a.profile_id, keep)? {
            Some(k) => {
                let (newer, older) = if a.updated_at > k.updated_at {
                    (a.clone(), k)
                } else {
                    (k, a.clone())
                };
                WatchState {
                    edition_id: keep.to_string(),
                    plays: newer.plays + older.plays,
                    dur_ms: newer.dur_ms.max(older.dur_ms),
                    last_file_id: newer.last_file_id.clone().or(older.last_file_id),
                    ..newer
                }
            }
            None => WatchState {
                edition_id: keep.to_string(),
                ..a.clone()
            },
        };
        write_state(c, &merged)?;
    }
    c.execute("DELETE FROM watch_state WHERE edition_id = ?1", [absorb])?;
    c.execute(
        "INSERT INTO watch_sequences (profile_id, edition_id, session_id, last_seq, updated_at)
         SELECT profile_id, ?1, session_id, last_seq, updated_at FROM watch_sequences
         WHERE edition_id = ?2
         ON CONFLICT (profile_id, edition_id, session_id) DO UPDATE SET
             last_seq = MAX(last_seq, excluded.last_seq),
             updated_at = MAX(updated_at, excluded.updated_at)",
        params![keep, absorb],
    )?;
    c.execute(
        "DELETE FROM watch_sequences WHERE edition_id = ?1",
        [absorb],
    )?;
    Ok(())
}

/// A file split into its own edition (`split_file_to_new_edition`): progress last made on
/// that file is copied to the new edition; the old edition keeps its history, and drops a
/// part-way position that was on that file.
pub(super) fn split_watch(c: &Connection, old: &str, new: &str, file_id: &str) -> Result<()> {
    let on_file: Vec<WatchState> = many(
        c,
        "WHERE edition_id = ?1 AND last_file_id = ?2",
        [old, file_id],
    )?;
    // A delayed report for the split file must still respect the old sequence.
    c.execute("INSERT INTO watch_sequences(profile_id,edition_id,session_id,last_seq,updated_at)
        SELECT profile_id,?2,session_id,last_seq,updated_at FROM watch_sequences WHERE edition_id=?1",params![old,new])?;
    for s in on_file {
        write_state(
            c,
            &WatchState {
                edition_id: new.to_string(),
                ..s.clone()
            },
        )?;
        if s.part_way() {
            write_state(
                c,
                &WatchState {
                    pos_ms: 0,
                    last_file_id: None,
                    ..s
                },
            )?;
        }
    }
    Ok(())
}
