//! The TorBox account and choosing a release, for the manager.

use crate::app::App;
use crate::choosing::finding;
use crate::choosing::preferences::{valid_key, Prefs, CRITERIA};
use crate::doors::ask::{done_with, map, refuse, say, say_value, Answer, Ask, Refusal};
use crate::saving::jobs::Job;
use crate::torbox::{taking, TorBox};
use shared::json::Value;
use std::sync::Arc;

fn torbox(app: &App) -> Result<&Arc<TorBox>, Refusal> {
    let missing = (503, "TorBox is not configured (set TORBOX_KEY)");
    Ok(app.torbox.as_ref().ok_or(missing)?)
}

fn at_fault(status: u16) -> impl Fn(String) -> (u16, String) {
    move |why| (status, why)
}

pub fn account(ask: &Ask) -> Answer {
    let torrents = match &ask.app.torbox {
        Some(tb) => {
            let mut all = tb.account.torrents_now().map_err(at_fault(502))?;
            let leaving = tb.leaving.now();
            all.retain(|t| !leaving.contains(&t.hash.to_ascii_lowercase()));
            all
        }
        None => vec![],
    };
    let torrents: Vec<Value> = torrents.iter().map(|t| t.to_json()).collect();
    say(vec![
        ("configured", ask.app.torbox.is_some().into()),
        ("deepseek", ask.app.ai.is_some().into()),
        ("torrents", torrents.into()),
    ])
}

pub fn add(ask: &Ask) -> Answer {
    let tb = torbox(ask.app)?;
    let b = ask.json()?;
    let magnet = b.s("magnet");
    if let Some((_, hash)) = magnet.split_once("urn:btih:") {
        let hash = hash.split('&').next().unwrap_or_default();
        let kept = tb.keep(&ask.app.choosing.looks, hash);
        kept.map_err(at_fault(500))?;
    }
    let added = tb.account.add(magnet, false);
    let added = added.map_err(at_fault(400))?;
    let torrent = map(vec![
        ("torrent_id", (added.torrent_id as i64).into()),
        ("hash", added.hash.into()),
        ("detail", added.detail.into()),
    ]);
    done_with(vec![("torrent", torrent)])
}

fn torrent_id(b: &Value) -> Result<u64, (u16, &'static str)> {
    match b.n("torrent_id") as u64 {
        0 => Err((400, "torrent_id is required")),
        id => Ok(id),
    }
}

/// Saves a film of the account into the library folder.
pub fn download(ask: &Ask) -> Answer {
    torbox(ask.app)?;
    let b = ask.json()?;
    let film = (torrent_id(&b)?, b.n("file_id") as u64);
    let job = ask.app.jobs.add(Job::asked(&b, film))?;
    done_with(vec![("job", job.to_json())])
}

/// Every release there is of a title, as the index lists them.
pub fn discover(ask: &Ask) -> Answer {
    let tb = torbox(ask.app)?;
    let show = ask.query("kind") == Some("show");
    let number = |k| ask.query(k).and_then(|s| s.parse().ok()).unwrap_or(1);
    let imdb = if let Some(id) = ask.query("imdb").filter(|s| !s.trim().is_empty()) {
        id.trim().to_string()
    } else if let Some(id) = ask.query("tmdb").and_then(|s| s.parse().ok()) {
        let Some(tmdb) = ask.app.tmdb.as_ref() else {
            return refuse(503, "TMDB is not configured");
        };
        let none = (404, "No IMDb ID found for this title on TMDB");
        let details = tmdb.details(show, id);
        let imdb = details.map(|d| d.s("imdb").to_string());
        imdb.filter(|id| !id.is_empty()).ok_or(none)?
    } else {
        return refuse(400, "Pass tmdb or imdb query parameter");
    };
    let episode = show.then(|| (number("season"), number("episode")));
    let index = &ask.app.choosing.index;
    let found = index.releases(&tb.account, &imdb, episode);
    let found = found.map_err(at_fault(502))?;
    let found: Vec<Value> = found.iter().map(|r| r.to_json()).collect();
    say(vec![("imdb", imdb.into()), ("releases", found.into())])
}

/// Takes a release, to stream it (`mode: "stream"`) or to save it too.
pub fn grab(ask: &Ask) -> Answer {
    let tb = torbox(ask.app)?;
    let b = ask.json()?;
    let taken = match taking::take(ask.app, tb, &b).map_err(at_fault(502))? {
        Ok(taken) => taken,
        Err(torrent) => {
            return done_with(vec![
                ("ready", false.into()),
                ("torrent_id", (torrent as i64).into()),
            ])
        }
    };
    let film = taken.film;
    let (torrent, id) = (film.torrent, film.file);
    let mut out = vec![
        ("ready", true.into()),
        ("torrent_id", (torrent as i64).into()),
        ("file_id", (id as i64).into()),
        ("core_path", crate::torbox::stream_key(torrent, id).into()),
        ("title_id", taken.title_id.into()),
        ("edition_id", taken.edition_id.into()),
    ];
    if b.s("mode") == "stream" {
        out.push(("file_name", film.file_name.into()));
        return done_with(out);
    }
    let job = ask.app.jobs.add(Job::asked(&b, (torrent, id)))?;
    out.push(("job", job.to_json()));
    done_with(out)
}

// Which release is best.

pub fn find(ask: &Ask) -> Answer {
    let Some(tb) = ask.app.torbox.as_ref() else {
        return refuse(503, "TorBox is not set up");
    };
    say_value(&finding::find(ask.app, tb, &ask.json()?)?)
}

pub fn progress(ask: &Ask) -> Answer {
    let body = ask.json()?;
    let Some(files) = body.get("files") else {
        return refuse(400, "files required");
    };
    say_value(&finding::progress(&ask.app.choosing.looks, files))
}

/// Turns a written instruction into criteria. The AI reads only the instruction itself;
/// without it (switched off, not set up or failing) a local reader does the job.
pub fn interpret(ask: &Ask) -> Answer {
    let b = ask.json()?;
    let readings = &ask.app.choosing.readings;
    let understood = readings.read(b.s("text"), ask.app.ai_that_may_read());
    say_value(&understood.to_json())
}

pub fn prefs(ask: &Ask) -> Answer {
    say_value(&prefs_json(ask.app, ask.query("key")))
}

fn prefs_json(app: &App, key: Option<&str>) -> Value {
    let store = &app.choosing.preferences;
    let key = key.filter(|k| valid_key(k));
    let mut o = Value::obj();
    o.push("defaults", store.defaults().to_json());
    if let Some(k) = key {
        let own = store.title(k).map(|p| p.to_json());
        o.push("key", k);
        o.push("title", own.unwrap_or(Value::Null));
    }
    o.push("effective", store.effective(key).to_json());
    o.push("ai", store.ai_allowed());
    o.push("ai_ready", app.ai.is_some());
    let overridden = store.overridden().into_iter().map(Value::from);
    o.push("overridden", overridden.collect::<Vec<_>>());
    let criteria = CRITERIA.iter().map(|(k, values)| {
        let mut c = Value::obj();
        c.push("key", *k);
        let values = values.iter().map(|v| Value::from(*v));
        c.push("values", values.collect::<Vec<_>>());
        c
    });
    o.push("criteria", criteria.collect::<Vec<_>>());
    o
}

/// Saves release defaults (`defaults`), one title's overrides (`key` with `title`, or
/// `title: null` to go back to the defaults) and whether the AI may read instructions (`ai`).
pub fn prefs_save(ask: &Ask) -> Answer {
    let b = ask.json()?;
    let store = &ask.app.choosing.preferences;
    let read = |v: &Value| Prefs::from_json(v).map_err(at_fault(400));
    if let Some(d) = b.get("defaults") {
        store.set_defaults(read(d)?).map_err(at_fault(500))?;
    }
    let key = Some(b.s("key").trim()).filter(|k| !k.is_empty());
    if let Some(key) = key {
        if !valid_key(key) {
            return refuse(400, "Unknown title");
        }
        if let Some(t) = b.get("title") {
            let own = match t {
                Value::Null => None,
                v => Some(read(v)?),
            };
            store.set_title(key, own).map_err(at_fault(500))?;
        }
    }
    if let Some(on) = b.get("ai").and_then(Value::bool) {
        store.set_ai(on).map_err(at_fault(500))?;
    }
    say_value(&prefs_json(ask.app, key))
}
