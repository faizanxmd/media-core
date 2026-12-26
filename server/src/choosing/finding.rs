//! Finding the best release of a film or an episode: looks up what there is, judges all of it
//! by the preferences and by what was typed, looks into the few best that are ready at
//! TorBox, and recommends one with a short reason, or says honestly that nothing will do.

use crate::app::App;
use crate::choosing::advising::{keep, recommend, REASON_MAX};
use crate::choosing::cap;
use crate::choosing::index::Release;
use crate::choosing::instructions::Understood;
use crate::choosing::judging::{judge, rank, Judged, Title};
use crate::choosing::looking::{Before, Inspection, Look, Looks};
use crate::choosing::preferences::{valid_key, Prefs};
use crate::choosing::wishes::{self, Order, Wish};
use crate::refused::{Refused, Why};
use crate::torbox::TorBox;
use shared::json::Value;
use std::sync::Arc;

/// The most releases listed.
const LISTED: usize = 60;
/// Releases looked into for one search.
const LOOKED_INTO: usize = 3;
/// The longest a reason says what couldn't be understood.
const NOT_APPLIED: usize = 70;

/// One search: what there is, and what is wanted of it.
struct Search<'a> {
    app: &'a App,
    found: Vec<Release>,
    title: Title,
    wishes: Vec<Wish>,
    order: Option<Order>,
}

/// `asked`: `kind`, `tmdb` or `imdb`, `season` and `episode`; `key` for the title's saved
/// preferences, unsaved `prefs` and a typed `note` on top of them; `current` for the copy
/// they have. `probe: false` only ranks known facts. `background: true` returns
/// the filenames to follow with `progress` while the files are inspected.
pub fn find(app: &App, tb: &Arc<TorBox>, asked: &Value) -> Result<Value, Refused> {
    let show = asked.s("kind") == "show";
    let tmdb = app.tmdb.as_ref();
    let details = tmdb.and_then(|t| t.details(show, asked.n("tmdb") as i64));
    let details = details.unwrap_or(Value::Null);
    let imdb = match asked.s("imdb").trim() {
        given if given.starts_with("tt") => given,
        _ => details.s("imdb"),
    };
    if imdb.is_empty() {
        let why = "No IMDb id is known for this title, so its releases can't be looked up";
        return Why::Missing.say(why);
    }
    let given = |k| asked.get(k).filter(|v| !matches!(v, Value::Null));
    let (choosing, key) = (&app.choosing, Some(asked.s("key")));
    let mut prefs = choosing.preferences.effective(key.filter(|k| valid_key(k)));
    if let Some(p) = given("prefs") {
        prefs = prefs.with(Some(
            &Prefs::from_json(p).map_err(|why| Why::Senseless.because(why))?,
        ));
    }
    let episode = show.then(|| (asked.n("season") as i32, asked.n("episode") as i32));
    let found = choosing.index.releases(&tb.account, imdb, episode);
    let found = found.map_err(|_| {
        let why = "The release index couldn't be reached. Try again later.";
        Why::OutOfReach.because(why)
    })?;
    let note = asked.s("note").trim();
    let typed = (!note.is_empty()).then(|| choosing.readings.read(note, app.ai_that_may_read()));
    let reading = typed.as_ref().map(|t| &t.reading);
    let search = Search {
        app,
        found,
        title: Title {
            language: details.s("language").into(),
            runtime: details.n("runtime") as i64,
        },
        wishes: wishes::all(&prefs, reading.map_or(&[], |r| &r.wishes)),
        order: reading.and_then(|r| r.order),
    };

    let mut ranked = search.ranked();
    let background = asked.get("background").and_then(Value::bool) == Some(true);
    let framing = background || search.wishes.iter().any(Wish::about_framing);
    let to_see = worth_a_look(&ranked, framing);
    let may_look = asked.get("probe").and_then(Value::bool).unwrap_or(true);
    let looks = &choosing.looks;
    let waiting = !may_look && !to_see.is_empty();
    let mut seen = 0;
    let mut pending = Vec::new();
    if may_look {
        let work: Vec<_> = to_see
            .into_iter()
            .filter_map(|r| looks.reserve(r))
            .collect();
        if background {
            for j in ranked.iter().take(LISTED) {
                let r = &j.release;
                if looks.active(&r.hash) {
                    let mut item = Value::obj();
                    item.push("hash", r.hash.as_str());
                    item.push("filename", r.filename.as_str());
                    pending.push(item);
                }
            }
            if !work.is_empty() {
                let (tb, looks) = (tb.clone(), looks.clone());
                let _ = std::thread::Builder::new()
                    .name("release-check".into())
                    .spawn(move || {
                        look_into(&tb, &looks, work, true);
                    });
            }
        } else if !work.is_empty() {
            seen = look_into(tb, looks, work, framing);
            ranked = search.ranked();
        }
    }

    let not_applied = typed.as_ref().and_then(not_applied);
    let room = not_applied.as_ref().map_or(0, |n| n.chars().count() + 1);
    let (mut best, mut why) = recommend(&ranked, search.order, REASON_MAX - room);
    let current = given("current").and_then(|c| search.current(c, &ranked));
    let kept = current.and_then(|c| keep(&c, best.map(|i| &ranked[i]), search.order));
    if let Some(reason) = kept {
        (best, why) = (None, cap(reason, REASON_MAX - room));
    }
    if let Some(not_applied) = not_applied {
        why = format!("{why} {not_applied}");
    }

    let mut o = Value::obj();
    o.push("imdb", imdb);
    o.push("prefs", prefs.to_json());
    o.push("needs_probe", waiting);
    if background {
        o.push("pending", pending);
    }
    if let Some(typed) = &typed {
        o.push("note", note);
        o.push("asked", typed.as_asked());
    }
    o.push("probed", seen);
    o.push("total", ranked.len());
    let listed = ranked.iter().take(LISTED).map(Judged::to_json);
    o.push("recommended", best);
    o.push("keep_current", kept.is_some());
    o.push("reason", why);
    o.push("releases", listed.collect::<Vec<_>>());
    Ok(o)
}

/// What of the typed words made no difference, for whoever sees only the reason.
fn not_applied(typed: &Understood) -> Option<String> {
    let parts = &typed.reading.unsupported;
    (!parts.is_empty()).then(|| cap(&format!("Not applied: {}", parts.join("; ")), NOT_APPLIED))
}

impl Search<'_> {
    fn ranked(&self) -> Vec<Judged> {
        let looks = &self.app.choosing.looks;
        let judge = |r: &Release| {
            judge(
                r.clone(),
                looks.at(&r.hash, &r.filename),
                &self.wishes,
                &self.title,
            )
        };
        let mut all: Vec<Judged> = self.found.iter().map(judge).collect();
        rank(&mut all, self.order);
        all
    }

    /// The copy they have, judged like the others: by what the library read of its file, or
    /// as one of the releases found. None when neither tells anything.
    fn current(&self, said: &Value, ranked: &[Judged]) -> Option<Judged> {
        let hash = said.s("hash").trim();
        if said.s("res").is_empty() {
            let is_it = |j: &&Judged| j.release.hash.eq_ignore_ascii_case(hash);
            return ranked.iter().find(is_it).cloned();
        }
        let size = said.n("size_bytes").max(0.0) as u64;
        let file = Release::owned(hash, said.s("filename"), size);
        let look = Look {
            media: Some(said.clone()),
            ..Look::default()
        };
        Some(judge(file, Some(look), &self.wishes, &self.title))
    }
}

/// A progress check reads only memory. It never asks the index, AI or TorBox again.
pub fn progress(looks: &Looks, files: &Value) -> Value {
    let mut reading = false;
    let mut measurements = Vec::new();
    for file in files.arr().iter().take(LISTED) {
        let (hash, filename) = (file.s("hash"), file.s("filename"));
        reading |= looks.active(hash);
        let Some(look) = looks.at(hash, filename) else {
            continue;
        };
        let Some(media) = look.media else { continue };
        let mut item = Value::obj();
        item.push("hash", hash);
        item.push("filename", filename);
        for name in ["w", "h", "dar"] {
            if let Some(value) = media.get(name) {
                item.push(name, value.clone());
            }
        }
        if let Some(spot) = look.spot {
            item.push("spot", spot.to_json());
        }
        measurements.push(item);
    }
    let mut out = Value::obj();
    out.push("reading", reading);
    out.push("measurements", measurements);
    out
}

fn look_into(tb: &TorBox, looks: &Looks, work: Vec<Inspection>, framing: bool) -> usize {
    // Never borrow a torrent unless we know which ones belong to the owner.
    let Ok(before) = Before::now(&tb.account) else {
        return 0;
    };
    let look = |job: Inspection| {
        let read = looks.take(tb, &job.release, &before, framing);
        if read.media.is_some() {
            // Persist this result even if another file is still waiting on the network.
            looks.save();
        }
        read.media.is_some()
    };
    std::thread::scope(|threads| {
        let jobs: Vec<_> = work
            .into_iter()
            .map(|job| threads.spawn(move || look(job)))
            .collect();
        jobs.into_iter()
            .filter_map(|j| j.join().ok())
            .filter(|read| *read)
            .count()
    })
}

/// A new framing preference can need a sample that the first search didn't take.
fn worth_a_look(ranked: &[Judged], framing: bool) -> Vec<Release> {
    let wanted = ranked
        .iter()
        .filter(|j| j.release.cached && !j.excluded())
        .filter(|j| {
            j.look.as_ref().is_none_or(|look| {
                framing
                    && !look.tried_spot
                    && j.facts
                        .frame
                        .is_some_and(|(w, h)| w as f64 / h as f64 <= 1.86)
            })
        });
    wanted
        .take(LOOKED_INTO)
        .map(|j| j.release.clone())
        .collect()
}
