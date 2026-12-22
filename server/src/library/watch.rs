//! Watch progress, per profile and per edition, in the library database.
//!
//! The rules are `crate::library::old_watch`'s: an edition is not started (pos 0, not watched), part-way
//! (pos > 0, not watched) or finished (pos 0, watched); a rewatch is part-way again and
//! `plays` keeps the history; past 90% or a reported end counts as finished; opening and
//! closing straight away records nothing. Reports carry `(session, seq)` from the player:
//! within a session a sequence number at or below the last one seen is dropped, and any
//! report older than what is known (`at`) is dropped, so a phone uploading offline progress
//! late can't undo what was watched elsewhere since.
//!
//! Titles roll up their editions: a film is watched if any edition is, and its progress is
//! that of the edition played last. A show is worked through episode by episode the same
//! way.

use super::model::{Edition, Title, TitleKind};
use super::store::{
    editions_of, episodes_of_show, get_file, need_edition, need_title, title_available,
};
use super::{now_f64, Error, Library, Result};
use crate::json::Value;
use crate::library::old_watch::WState;
use rusqlite::{params, Connection, OptionalExtension, Row};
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
    pub audio_pref: Option<String>,
    pub sub_pref: Option<String>,
    pub last_file_id: Option<String>,
    /// Last activity, unix seconds.
    pub updated_at: f64,
}

impl WatchState {
    const COLS: &'static str = "profile_id, edition_id, title_id, pos_ms, dur_ms, watched, plays, \
         audio_pref, sub_pref, last_file_id, updated_at";

    fn from_row(r: &Row) -> rusqlite::Result<WatchState> {
        Ok(WatchState {
            profile_id: r.get(0)?,
            edition_id: r.get(1)?,
            title_id: r.get(2)?,
            pos_ms: r.get(3)?,
            dur_ms: r.get(4)?,
            watched: r.get(5)?,
            plays: r.get(6)?,
            audio_pref: r.get(7)?,
            sub_pref: r.get(8)?,
            last_file_id: r.get(9)?,
            updated_at: r.get(10)?,
        })
    }

    fn empty(profile_id: &str, e: &Edition) -> WatchState {
        WatchState {
            profile_id: profile_id.to_string(),
            edition_id: e.id.clone(),
            title_id: e.title_id.clone(),
            pos_ms: 0,
            dur_ms: 0,
            watched: false,
            plays: 0,
            audio_pref: None,
            sub_pref: None,
            last_file_id: None,
            updated_at: 0.0,
        }
    }

    /// Started and not finished.
    pub fn part_way(&self) -> bool {
        self.pos_ms > 0 && !self.watched
    }

    /// The v1 record (`crate::library::old_watch::WState`).
    pub fn to_wstate(&self) -> WState {
        WState {
            pos: self.pos_ms,
            dur: self.dur_ms,
            watched: self.watched,
            plays: self.plays,
            at: self.updated_at,
        }
    }

    /// The v1 record's JSON, plus the edition and track choices.
    pub fn to_json(&self) -> Value {
        let mut v = self.to_wstate().to_json();
        v.push("edition_id", self.edition_id.as_str());
        if let Some(a) = &self.audio_pref {
            v.push("audio", a.as_str());
        }
        if let Some(s) = &self.sub_pref {
            v.push("sub", s.as_str());
        }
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
    /// The file that was playing.
    pub file_id: Option<String>,
    pub audio_pref: Option<String>,
    pub sub_pref: Option<String>,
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
    /// The title in the three-state v1 shape: the most recent activity decides (a rewatch
    /// under way is part-way), plays add up. `None` when nothing was ever played.
    pub fn v1_state(&self) -> Option<WState> {
        let last = self.last.as_ref()?;
        Some(WState {
            pos: if last.part_way() { last.pos_ms } else { 0 },
            dur: last.dur_ms,
            watched: !last.part_way() && (last.watched || self.watched),
            plays: self.plays,
            at: last.updated_at,
        })
    }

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
    /// Progress in that edition, if any (none for a show's next, unstarted episode).
    pub state: Option<WatchState>,
}

// ---------------------------------------------------------------------------------------

pub(super) fn get_state(
    c: &Connection,
    profile: &str,
    edition: &str,
) -> Result<Option<WatchState>> {
    let mut st = c.prepare_cached(
        "SELECT profile_id, edition_id, title_id, pos_ms, dur_ms, watched, plays, \
         audio_pref, sub_pref, last_file_id, updated_at FROM watch_state \
         WHERE profile_id = ?1 AND edition_id = ?2",
    )?;
    Ok(st
        .query_row([profile, edition], WatchState::from_row)
        .optional()?)
}

fn states_of_title(c: &Connection, profile: &str, title_id: &str) -> Result<Vec<WatchState>> {
    let mut st = c.prepare_cached(
        "SELECT profile_id, edition_id, title_id, pos_ms, dur_ms, watched, plays, \
         audio_pref, sub_pref, last_file_id, updated_at FROM watch_state \
         WHERE profile_id = ?1 AND title_id = ?2 ORDER BY updated_at DESC",
    )?;
    let rows = st.query_map([profile, title_id], WatchState::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Every state of a profile, by title, most recent first.
fn states_by_title(c: &Connection, profile: &str) -> Result<HashMap<String, Vec<WatchState>>> {
    let mut st = c.prepare_cached(
        "SELECT profile_id, edition_id, title_id, pos_ms, dur_ms, watched, plays, \
         audio_pref, sub_pref, last_file_id, updated_at FROM watch_state \
         WHERE profile_id = ?1 ORDER BY updated_at DESC",
    )?;
    let mut out: HashMap<String, Vec<WatchState>> = HashMap::new();
    for s in st.query_map([profile], WatchState::from_row)? {
        let s = s?;
        out.entry(s.title_id.clone()).or_default().push(s);
    }
    Ok(out)
}

/// Films and episodes this profile has finished (in any edition).
pub(super) fn watched_titles(c: &Connection, profile: &str) -> Result<HashSet<String>> {
    let mut st = c.prepare_cached(
        "SELECT DISTINCT title_id FROM watch_state WHERE profile_id = ?1 AND watched = 1",
    )?;
    let rows = st.query_map([profile], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Films and episodes the server can play now.
pub(super) fn available_titles(c: &Connection) -> Result<HashSet<String>> {
    let mut st = c.prepare_cached(
        "SELECT DISTINCT e.title_id FROM storage_locations l
           JOIN files f ON f.id = l.file_id
           JOIN editions e ON e.id = f.edition_id
         WHERE l.available = 1 AND l.kind IN ('local_permanent', 'torbox_remote')",
    )?;
    let rows = st.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn write_state(c: &Connection, s: &WatchState) -> Result<()> {
    debug_assert!(!(s.watched && s.pos_ms > 0));
    c.execute(
        "INSERT INTO watch_state (profile_id, edition_id, title_id, pos_ms, dur_ms, watched,
             plays, audio_pref, sub_pref, last_file_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT (profile_id, edition_id) DO UPDATE SET
             title_id = excluded.title_id, pos_ms = excluded.pos_ms,
             dur_ms = excluded.dur_ms, watched = excluded.watched, plays = excluded.plays,
             audio_pref = excluded.audio_pref, sub_pref = excluded.sub_pref,
             last_file_id = excluded.last_file_id, updated_at = excluded.updated_at",
        params![
            s.profile_id,
            s.edition_id,
            s.title_id,
            s.pos_ms,
            s.dur_ms,
            s.watched,
            s.plays,
            s.audio_pref,
            s.sub_pref,
            s.last_file_id,
            s.updated_at,
        ],
    )?;
    Ok(())
}

/// The state after a report (and whether anything was written).
fn apply_report(c: &Connection, profile: &str, e: &Edition, r: &Report) -> Result<WatchState> {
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
    // Only a file of this edition can be recorded as the one played; without one named, an
    // edition of a single file can only have played that.
    let file = match &r.file_id {
        Some(f) => get_file(c, f)?
            .filter(|f| f.edition_id == e.id)
            .map(|f| f.id),
        None => {
            let files = super::store::files_of(c, &e.id)?;
            match &files[..] {
                [only] => Some(only.id.clone()),
                _ => None,
            }
        }
    };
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
    s.last_file_id = file.or(s.last_file_id);
    s.audio_pref = r.audio_pref.clone().or(s.audio_pref);
    s.sub_pref = r.sub_pref.clone().or(s.sub_pref);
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

/// The edition a profile should see for a title: the one it played last if the server can
/// play it, else the default one it can play, else any it can play, else the default.
pub(super) fn display_edition(
    c: &Connection,
    profile: Option<&str>,
    title_id: &str,
) -> Result<Option<Edition>> {
    let eds = editions_of(c, title_id)?;
    if eds.is_empty() {
        return Ok(None);
    }
    if eds.len() == 1 {
        return Ok(eds.into_iter().next());
    }
    let mut avail = Vec::with_capacity(eds.len());
    for e in &eds {
        avail.push(super::store::edition_available(c, &e.id)?);
    }
    if let Some(p) = profile {
        for s in states_of_title(c, p, title_id)? {
            if let Some(i) = eds.iter().position(|e| e.id == s.edition_id) {
                if avail[i] {
                    return Ok(Some(eds[i].clone()));
                }
            }
        }
    }
    // Editions come default first.
    if let Some(i) = avail.iter().position(|&a| a) {
        return Ok(Some(eds[i].clone()));
    }
    Ok(eds.into_iter().next())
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

pub(super) fn title_summary(c: &Connection, profile: &str, t: &Title) -> Result<TitleWatch> {
    if t.kind.playable() {
        return Ok(rollup(&t.id, &states_of_title(c, profile, &t.id)?));
    }
    let eps: Vec<Title> = if t.kind == TitleKind::Show {
        episodes_of_show(c, &t.id)?
    } else {
        super::store::children_of(c, &t.id)?
    };
    let by_title = states_by_title(c, profile)?;
    let mut all: Vec<WatchState> = Vec::new();
    let mut unseen = 0;
    for ep in &eps {
        let st = by_title.get(&ep.id).map(Vec::as_slice).unwrap_or(&[]);
        if !st.iter().any(|s| s.watched) {
            unseen += 1;
        }
        all.extend(st.iter().cloned());
    }
    all.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at));
    let mut out = rollup(&t.id, &all);
    out.watched = !eps.is_empty() && unseen == 0;
    out.unseen = unseen;
    out.total = eps.len();
    Ok(out)
}

/// Where a profile is in these episodes (in viewing order): the episode played last if it's
/// part-way, else the next one not finished; with when it was last there and the part-way
/// state. An episode is finished if any edition is; its activity is its latest edition's.
fn where_in_show(
    eps: &[Title],
    by_title: &HashMap<String, Vec<WatchState>>,
) -> Option<(usize, f64, Option<WatchState>)> {
    let get = |t: &Title| by_title.get(&t.id).map(Vec::as_slice).unwrap_or(&[]);
    let mut last: Option<(usize, &WatchState)> = None;
    for (n, ep) in eps.iter().enumerate() {
        // The episode's most recent state that counts as activity.
        if let Some(s) = get(ep).iter().find(|s| s.watched || s.pos_ms > 0) {
            if last.is_none_or(|(_, l)| s.updated_at >= l.updated_at) {
                last = Some((n, s));
            }
        }
    }
    let (n, s) = last?;
    if s.part_way() {
        return Some((n, s.updated_at, Some(s.clone())));
    }
    let at = s.updated_at;
    eps.iter()
        .enumerate()
        .skip(n + 1)
        .find(|(_, ep)| !get(ep).iter().any(|s| s.watched))
        .map(|(i, _)| (i, at, None))
}

impl Library {
    /// A position report for an edition. Returns the edition's state after it (unchanged
    /// when the report was stale or too short to count).
    pub fn report_progress(
        &self,
        profile_id: &str,
        edition_id: &str,
        r: &Report,
    ) -> Result<WatchState> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let e = need_edition(&tx, edition_id)?;
        let s = apply_report(&tx, profile_id, &e, r)?;
        tx.commit()?;
        Ok(s)
    }

    /// A position report for a file: recorded against the file's edition.
    pub fn report_file_progress(
        &self,
        profile_id: &str,
        file_id: &str,
        r: &Report,
    ) -> Result<WatchState> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let f = super::store::need_file(&tx, file_id)?;
        let e = need_edition(&tx, &f.edition_id)?;
        let mut r = r.clone();
        r.file_id = Some(f.id);
        let s = apply_report(&tx, profile_id, &e, &r)?;
        tx.commit()?;
        Ok(s)
    }

    pub fn watch_state(&self, profile_id: &str, edition_id: &str) -> Result<Option<WatchState>> {
        get_state(&self.lock(), profile_id, edition_id)
    }

    /// Marks editions finished or not started, by hand.
    pub fn set_watched(&self, profile_id: &str, edition_ids: &[&str], watched: bool) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let at = now_f64();
        for id in edition_ids {
            let e = need_edition(&tx, id)?;
            mark(&tx, profile_id, &e, watched, at)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Marks a film or episode, or every episode of a show or season, finished or not, by
    /// hand. Finishing marks the edition the profile sees; unfinishing clears every edition.
    pub fn set_title_watched(&self, profile_id: &str, title_id: &str, watched: bool) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let t = need_title(&tx, title_id)?;
        let targets: Vec<Title> = match t.kind {
            TitleKind::Movie | TitleKind::Episode => vec![t],
            TitleKind::Show => episodes_of_show(&tx, &t.id)?,
            TitleKind::Season => super::store::children_of(&tx, &t.id)?,
        };
        let at = now_f64();
        for t in &targets {
            if watched {
                if let Some(e) = display_edition(&tx, Some(profile_id), &t.id)? {
                    mark(&tx, profile_id, &e, true, at)?;
                }
            } else {
                for s in states_of_title(&tx, profile_id, &t.id)? {
                    let e = need_edition(&tx, &s.edition_id)?;
                    mark(&tx, profile_id, &e, false, at)?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// A title's progress rolled up over its editions (or episodes).
    pub fn title_watch_summary(&self, profile_id: &str, title_id: &str) -> Result<TitleWatch> {
        let c = self.lock();
        let t = need_title(&c, title_id)?;
        title_summary(&c, profile_id, &t)
    }

    /// The edition a profile should see and play for a title.
    pub fn display_edition(
        &self,
        profile_id: Option<&str>,
        title_id: &str,
    ) -> Result<Option<Edition>> {
        display_edition(&self.lock(), profile_id, title_id)
    }

    /// Continue Watching: films whose latest activity is part-way, and where the profile is in
    /// each show it's working through (shows untouched for four months drop off), newest
    /// first. Only what the server can play now.
    pub fn continue_watching(&self, profile_id: &str, limit: usize) -> Result<Vec<ContinueEntry>> {
        let c = self.lock();
        let by_title = states_by_title(&c, profile_id)?;
        let avail = available_titles(&c)?;
        let mut out: Vec<ContinueEntry> = Vec::new();
        let mut shows: HashSet<String> = HashSet::new();
        for (title_id, states) in &by_title {
            let Some(last) = states.first() else { continue };
            let t = need_title(&c, title_id)?;
            match t.kind {
                TitleKind::Movie => {
                    if last.part_way() && avail.contains(title_id) {
                        let s = states
                            .iter()
                            .find(|s| {
                                s.part_way()
                                    && super::store::edition_available(&c, &s.edition_id)
                                        .unwrap_or(false)
                            })
                            .cloned();
                        if let Some(s) = s {
                            out.push(ContinueEntry {
                                title_id: t.id.clone(),
                                edition_id: s.edition_id.clone(),
                                show_id: None,
                                at: s.updated_at,
                                state: Some(s),
                            });
                        }
                    }
                }
                TitleKind::Episode => {
                    if let Some(sh) = t.show_id {
                        shows.insert(sh);
                    }
                }
                _ => {}
            }
        }
        let now = now_f64();
        for show_id in shows {
            let eps: Vec<Title> = episodes_of_show(&c, &show_id)?
                .into_iter()
                .filter(|e| avail.contains(&e.id))
                .collect();
            let Some((n, at, state)) = where_in_show(&eps, &by_title) else {
                continue;
            };
            if now - at > CONTINUE_WINDOW_SECS {
                continue;
            }
            let ep = &eps[n];
            let edition = match &state {
                Some(s) => Some(s.edition_id.clone()),
                None => display_edition(&c, Some(profile_id), &ep.id)?.map(|e| e.id),
            };
            let Some(edition_id) = edition else { continue };
            out.push(ContinueEntry {
                title_id: ep.id.clone(),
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

    /// What to play next in a show: where the profile is in it (`continue_watching`'s rule),
    /// or its first episode if it hasn't started. `None` once it's caught up.
    pub fn next_episode(&self, profile_id: &str, show_id: &str) -> Result<Option<Title>> {
        self.episode_pick(profile_id, show_id, None, false)
    }

    /// The Play button stays usable for a finished show and respects the selected season.
    pub(crate) fn episode_pick(
        &self,
        profile_id: &str,
        show_id: &str,
        season: Option<&str>,
        replay: bool,
    ) -> Result<Option<Title>> {
        let c = self.lock();
        let show = need_title(&c, show_id)?;
        if show.kind != TitleKind::Show {
            return Err(Error::Invalid(format!("{show_id} is not a show")));
        }
        let by_title = states_by_title(&c, profile_id)?;
        let mut eps = Vec::new();
        for e in episodes_of_show(&c, show_id)? {
            if season.is_some() && e.parent_id.as_deref() != season {
                continue;
            }
            if title_available(&c, &e.id)? {
                eps.push(e);
            }
        }
        let started = eps.iter().any(|e| {
            by_title
                .get(&e.id)
                .is_some_and(|st| st.iter().any(|s| s.watched || s.pos_ms > 0))
        });
        if !started {
            return Ok(eps.into_iter().next());
        }
        let next = where_in_show(&eps, &by_title).map(|(n, _, _)| &eps[n]);
        Ok(next
            .or_else(|| {
                if !replay {
                    return None;
                }
                eps.iter()
                    .find(|e| {
                        !by_title
                            .get(&e.id)
                            .is_some_and(|states| states.iter().any(|w| w.watched))
                    })
                    .or_else(|| eps.first())
            })
            .cloned())
    }

    /// The episode after this one in its show (autoplay), the server can play.
    pub fn episode_after(&self, episode_id: &str) -> Result<Option<Title>> {
        let c = self.lock();
        let ep = need_title(&c, episode_id)?;
        let Some(show) = ep.show_id.as_deref() else {
            return Ok(None);
        };
        let eps = episodes_of_show(&c, show)?;
        let Some(at) = eps.iter().position(|e| e.id == ep.id) else {
            return Ok(None);
        };
        for e in &eps[at + 1..] {
            if title_available(&c, &e.id)? {
                return Ok(Some(e.clone()));
            }
        }
        Ok(None)
    }
}

/// Folds one edition's progress into another's (`merge_editions`): where a profile has both,
/// the more recent wins and plays add up.
pub(super) fn merge_watch(c: &Connection, keep: &str, absorb: &str) -> Result<()> {
    let sql = format!(
        "SELECT {} FROM watch_state WHERE edition_id = ?1",
        WatchState::COLS
    );
    let moving: Vec<WatchState> = {
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map([absorb], WatchState::from_row)?;
        rows.collect::<rusqlite::Result<_>>()?
    };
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
                    audio_pref: newer.audio_pref.clone().or(older.audio_pref),
                    sub_pref: newer.sub_pref.clone().or(older.sub_pref),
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
    let sql = format!(
        "SELECT {} FROM watch_state WHERE edition_id = ?1 AND last_file_id = ?2",
        WatchState::COLS
    );
    let on_file: Vec<WatchState> = {
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map([old, file_id], WatchState::from_row)?;
        rows.collect::<rusqlite::Result<_>>()?
    };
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
