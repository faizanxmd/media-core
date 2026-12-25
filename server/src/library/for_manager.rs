//! The library as the manager's page sees it: every title with its editions, their files and
//! where each is kept.

use super::model::{json_col, MergeSuggestion, StorageKind, StorageLocation, Title, TitleKind};
use super::progress::{get_state, states_by_title, title_summary, StatesByTitle};
use super::store::{
    best_storage, children_of, edition_available, editions_of, episodes_of, files_of, locations_of,
    merge_suggestions, need_title, title_available, titles_of_kind,
};
use super::{Library, Result};
use rusqlite::Connection;
use shared::json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

/// What a title holds, added up over its files.
#[derive(Default)]
struct Tally {
    editions: usize,
    files: usize,
    bytes: i64,
    quality: QualitySummary,
    /// How many of the files are kept where.
    places: BTreeMap<String, usize>,
}

impl Tally {
    fn add(&mut self, bytes: i64, info: Option<&Value>, is_default: bool, new_edition: bool) {
        self.editions += usize::from(new_edition);
        self.files += 1;
        self.bytes += bytes;
        self.quality.add(info, is_default);
    }
}

/// What each film and show holds: the files the server can play now, or all of them when it
/// can play none.
fn tallies(c: &Connection) -> Result<HashMap<String, Tally>> {
    let mut st = c.prepare_cached(
        "SELECT COALESCE(t.show_id, t.id), e.id, e.is_default, f.size_bytes,
             CASE WHEN json_valid(f.mediainfo_json) THEN json_object(
                 'res', f.mediainfo_json ->> 'res', 'hdr', f.mediainfo_json ->> 'hdr',
                 'audio', f.mediainfo_json ->> 'audio', 'ar', f.mediainfo_json ->> 'ar') END,
             (SELECT kind FROM storage_locations WHERE file_id = f.id AND available = 1
                 AND kind IN ('local_permanent', 'torbox_remote')
                 ORDER BY kind = 'torbox_remote', id LIMIT 1)
         FROM titles t JOIN editions e ON e.title_id = t.id JOIN files f ON f.edition_id = e.id
         ORDER BY t.season_num = 0, t.season_num, t.episode_num, t.sort_key, t.rowid,
             e.is_default DESC, e.created_at, e.rowid, f.added_at, f.rowid",
    )?;
    let mut both: HashMap<String, (Tally, Tally)> = HashMap::new();
    let mut before = (String::new(), String::new());
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let (title, edition, is_default): (String, String, bool) =
            (r.get(0)?, r.get(1)?, r.get(2)?);
        let (bytes, info, place): (i64, _, Option<String>) =
            (r.get(3)?, json_col(r, 4)?, r.get(5)?);
        let (now, all) = both.entry(title).or_default();
        all.add(bytes, info.as_ref(), is_default, before.0 != edition);
        if let Some(place) = place {
            now.add(bytes, info.as_ref(), is_default, before.1 != edition);
            *now.places.entry(place).or_default() += 1;
            before.1.clone_from(&edition);
        }
        before.0 = edition;
    }
    let played = |(now, all): (Tally, Tally)| if now.files == 0 { all } else { now };
    Ok(both.into_iter().map(|(id, t)| (id, played(t))).collect())
}

impl Library {
    /// Every film and show: what it has, where that is kept, and (with a profile) how far
    /// that profile is.
    pub fn titles_for_manager(&self, profile_id: Option<&str>) -> Result<Vec<Value>> {
        let c = self.read()?;
        let mut held = tallies(&c)?;
        let mut titles = titles_of_kind(&c, TitleKind::Movie)?;
        titles.extend(titles_of_kind(&c, TitleKind::Show)?);
        let forgotten = forgotten(&c)?;
        let states = profile_id.map(|p| states_by_title(&c, p)).transpose()?;
        titles
            .iter()
            .filter(|t| !forgotten.contains(&t.id))
            .map(|t| {
                title_row(
                    &c,
                    t,
                    &forgotten,
                    held.remove(&t.id).unwrap_or_default(),
                    states.as_ref(),
                )
            })
            .collect()
    }

    /// A title's page: its editions with their files and where each is stored, merge hints,
    /// children, and (with a profile) watch progress. `coverage` is how many bytes of a file
    /// the cache holds this moment, by file.
    pub(crate) fn title_for_manager(
        &self,
        title_id: &str,
        profile_id: Option<&str>,
        coverage: &std::collections::HashMap<String, i64>,
    ) -> Result<Value> {
        let c = self.read()?;
        let t = need_title(&c, title_id)?;
        let mut v = t.to_json();
        v.push("available", title_available(&c, &t.id)?);
        if t.kind.playable() {
            let mut eds = Vec::new();
            for e in editions_of(&c, &t.id)? {
                let mut ev = e.to_json();
                ev.push("available", edition_available(&c, &e.id)?);
                let mut files = Vec::new();
                for f in files_of(&c, &e.id)? {
                    let mut fv = f.to_json();
                    let mut locs = locations_of(&c, &f.id)?;
                    let current = coverage.get(&f.id).copied();
                    if let Some(bytes) = current {
                        for loc in locs
                            .iter_mut()
                            .filter(|l| l.kind == StorageKind::ManagedSparseCache)
                        {
                            loc.cached_bytes = Some(bytes);
                            loc.available = bytes > 0;
                        }
                    }
                    let cached = current.or_else(|| {
                        locs.iter()
                            .filter(|l| l.kind == StorageKind::ManagedSparseCache && l.available)
                            .filter_map(|l| l.cached_bytes)
                            .max()
                    });
                    if let Some(b) = cached.filter(|_| f.size_bytes > 0) {
                        let ratio = (b as f64 / f.size_bytes as f64).clamp(0.0, 1.0);
                        fv.push("cache_coverage", (ratio * 1000.0).round() / 1000.0);
                    }
                    fv.push(
                        "locations",
                        locs.iter()
                            .map(StorageLocation::to_json)
                            .collect::<Vec<_>>(),
                    );
                    if let Some(best) = best_storage(&c, &f.id)? {
                        fv.push("best", best.kind.as_str());
                    }
                    files.push(fv);
                }
                ev.push("files", files);
                if let Some(p) = profile_id {
                    if let Some(w) = get_state(&c, p, &e.id)? {
                        ev.push("watch", w.to_json());
                    }
                }
                eds.push(ev);
            }
            v.push("editions", eds);
            let hints = merge_suggestions(&c, &t.id)?;
            if !hints.is_empty() {
                v.push(
                    "merge_suggestions",
                    hints
                        .iter()
                        .map(MergeSuggestion::to_json)
                        .collect::<Vec<_>>(),
                );
            }
        } else {
            let forgotten = forgotten(&c)?;
            let mut kids = children_of(&c, &t.id)?;
            kids.retain(|t| !forgotten.contains(&t.id));
            v.push(
                "children",
                kids.iter().map(Title::to_json).collect::<Vec<_>>(),
            );
        }
        if let Some(p) = profile_id {
            v.push(
                "watch",
                title_summary(&c, &states_by_title(&c, p)?, &t)?.to_json(),
            );
        }
        Ok(v)
    }
}

/// The titles that were deleted, and are kept only for where people are in them.
fn forgotten(c: &Connection) -> Result<HashSet<String>> {
    let mut st = c.prepare_cached("SELECT id FROM titles WHERE forgotten = 1")?;
    let rows = st.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn title_row(
    c: &Connection,
    t: &Title,
    forgotten: &HashSet<String>,
    held: Tally,
    states: Option<&StatesByTitle>,
) -> Result<Value> {
    let mut v = Value::obj();
    v.push("id", t.id.as_str());
    v.push("kind", t.kind.as_str());
    v.push("title", t.title.as_str());
    if t.year != 0 {
        v.push("year", t.year);
    }
    if let Some(id) = t.tmdb_id {
        v.push("tmdb_id", id);
    }
    v.push("added_at", t.added_at);
    // The ids the apps show this title under.
    let mut st = c.prepare_cached(
        "SELECT v1_id FROM v1_aliases WHERE title_id = ?1 AND kind <> 'legacy' ORDER BY rowid",
    )?;
    let ids = st
        .query_map([&t.id], |r| Ok(Value::Str(r.get(0)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !ids.is_empty() {
        v.push("v1_ids", ids);
    }
    if let Some(p) = t.metadata.as_ref().map(|m| m.s("poster")) {
        if !p.is_empty() {
            v.push("poster", p);
        }
    }
    if t.kind == TitleKind::Show {
        let episodes = episodes_of(c, &t.id)?.into_iter();
        let there = episodes.filter(|e| !forgotten.contains(&e.id));
        v.push("episodes", there.count());
    }
    v.push("editions", held.editions);
    let mut storage = Value::obj();
    storage.push("files", held.files);
    storage.push("bytes", held.bytes);
    for (kind, n) in &held.places {
        storage.push(kind, *n);
    }
    v.push("storage", storage);
    if let Some(q) = held.quality.to_json() {
        v.push("quality", q);
    }
    v.push("available", !held.places.is_empty());
    if let Some(states) = states {
        v.push("watch", title_summary(c, states, t)?.to_json());
    }
    Ok(v)
}

/// A title's picture and sound at a glance, from its files' own details: the preferred
/// copy's where it has them, and whether other files differ (`mixed`).
#[derive(Default)]
struct QualitySummary {
    first: Option<(String, String, String, Option<f64>)>,
    from_default: bool,
    mixed: bool,
}

impl QualitySummary {
    fn add(&mut self, info: Option<&Value>, is_default: bool) {
        let Some(i) = info else { return };
        let res = i.s("res").to_string();
        if res.is_empty() {
            return;
        }
        let ar = i.get("ar").and_then(Value::num).filter(|a| *a > 0.5);
        let this = (res, i.s("hdr").to_string(), i.s("audio").to_string(), ar);
        match &self.first {
            None => {
                self.first = Some(this);
                self.from_default = is_default;
            }
            Some(f) => {
                if f.0 != this.0 || f.1 != this.1 {
                    self.mixed = true;
                }
                if is_default && !self.from_default {
                    self.first = Some(this);
                    self.from_default = true;
                }
            }
        }
    }

    fn to_json(&self) -> Option<Value> {
        let (res, hdr, audio, ar) = self.first.as_ref()?;
        let mut o = Value::obj();
        o.push("res", res.as_str());
        if !hdr.is_empty() {
            o.push("hdr", hdr.as_str());
        }
        if !audio.is_empty() {
            o.push("audio", audio.as_str());
        }
        if let Some(a) = ar {
            o.push("ar", *a);
        }
        if self.mixed {
            o.push("mixed", true);
        }
        Some(o)
    }
}
