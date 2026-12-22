//! The TorBox account and choosing a release, for the manager.

use crate::app::App;
use crate::doors::ask::{done, done_with, refuse, say, say_value, Answer, Ask, Refusal};
use crate::json::Value;
use crate::library::catalog::Kind;
use crate::saving::filing::NewJob;
use crate::torbox::releases::{self as rel, Prefs};
use crate::torbox::{finding, taking, TorBox};
use std::sync::Arc;

fn torbox(app: &App) -> Result<&Arc<TorBox>, Refusal> {
    let missing = (503, "TorBox is not configured (set TORBOX_KEY)");
    Ok(app.torbox.as_ref().ok_or(missing)?)
}

fn at_fault(status: u16) -> impl Fn(String) -> (u16, String) {
    move |why| (status, why)
}

pub fn account(ask: &Ask) -> Answer {
    let (deepseek, torrents) = match &ask.app.torbox {
        Some(tb) => (tb.has_deepseek(), tb.my_list().map_err(at_fault(502))?),
        None => (false, vec![]),
    };
    let torrents: Vec<Value> = torrents.iter().map(|t| t.to_json()).collect();
    say(vec![
        ("configured", ask.app.torbox.is_some().into()),
        ("deepseek", deepseek.into()),
        ("torrents", torrents.into()),
    ])
}

pub fn add(ask: &Ask) -> Answer {
    let tb = torbox(ask.app)?;
    let b = ask.json()?;
    let made = tb.create_torrent(b.s("magnet")).map_err(at_fault(400))?;
    done_with(vec![("torrent", made.to_json())])
}

fn torrent_id(b: &Value) -> Result<u64, (u16, &'static str)> {
    match b.n("torrent_id") as u64 {
        0 => Err((400, "torrent_id is required")),
        id => Ok(id),
    }
}

/// Copies a file of the account into the library folder.
pub fn download(ask: &Ask) -> Answer {
    let tb = torbox(ask.app)?;
    let b = ask.json()?;
    let (torrent, file) = (torrent_id(&b)?, b.n("file_id") as u64);
    let url = tb.request_dl(torrent, file).map_err(at_fault(502))?;
    let job = NewJob::asked(&b, url, format!("torbox:{torrent}:{file}"));
    done_with(vec![("job", ask.app.filing.add_job(job)?.to_json())])
}

pub fn delete(ask: &Ask) -> Answer {
    let tb = torbox(ask.app)?;
    let id = torrent_id(&ask.json()?)?;
    taking::give_up(ask.app, tb, id).map_err(at_fault(502))?;
    done()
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
        let kind = if show { Kind::Show } else { Kind::Movie };
        tmdb.imdb_id(kind, id).ok_or(none)?
    } else {
        return refuse(400, "Pass tmdb or imdb query parameter");
    };
    let found = tb
        .discover(show, &imdb, number("season"), number("episode"))
        .map_err(at_fault(502))?;
    let found: Vec<Value> = found.iter().map(|r| r.to_json()).collect();
    say(vec![("imdb", imdb.into()), ("releases", found.into())])
}

/// Takes a release, to stream it (`mode: "stream"`) or to download it too.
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
    let file = taken.file;
    let (torrent, id) = (file.torrent_id, file.file_id);
    let mut out = vec![
        ("ready", true.into()),
        ("torrent_id", (torrent as i64).into()),
        ("file_id", (id as i64).into()),
        ("core_path", crate::torbox::stream_key(torrent, id).into()),
        ("title_id", taken.title_id.into()),
        ("edition_id", taken.edition_id.into()),
    ];
    if b.s("mode") == "stream" {
        out.push(("file_name", file.file_name.into()));
        return done_with(out);
    }
    let Some(url) = file.download_url else {
        return refuse(502, "TorBox did not return a download link");
    };
    let mut job = NewJob::asked(&b, url, format!("torbox:{torrent}:{id}"));
    if job.title.is_empty() {
        job.title = file.file_name;
    }
    out.push(("job", ask.app.filing.add_job(job)?.to_json()));
    done_with(out)
}

// Which release is best.

pub fn find(ask: &Ask) -> Answer {
    let Some(tb) = ask.app.torbox.as_ref() else {
        return refuse(503, "TorBox is not set up");
    };
    say_value(&finding::find(ask.app, tb, &ask.json()?)?)
}

/// Turns a written instruction into criteria. The AI reads only the instruction itself;
/// without it (switched off, not set up or failing) a local reader does the job.
pub fn interpret(ask: &Ask) -> Answer {
    let b = ask.json()?;
    let ai = ask.app.torbox.as_ref();
    let ai = ai.filter(|tb| ask.app.release_prefs.ai_allowed() && tb.has_deepseek());
    let read = ai.map(|tb| move |sys: &str, user: &str| tb.ask_deepseek(sys, user, false));
    let out = rel::interpret(b.s("text"), read.as_ref().map(|r| r as &rel::Ask));
    say_value(&out.to_json())
}

pub fn prefs(ask: &Ask) -> Answer {
    say_value(&prefs_json(ask.app, ask.query("key")))
}

fn prefs_json(app: &App, key: Option<&str>) -> Value {
    let store = &app.release_prefs;
    let key = key.filter(|k| rel::valid_key(k));
    let mut o = Value::obj();
    o.push("defaults", store.defaults().to_json());
    if let Some(k) = key {
        let own = store.title(k).map(|p| p.to_json());
        o.push("key", k);
        o.push("title", own.unwrap_or(Value::Null));
    }
    o.push("effective", store.effective(key).to_json());
    o.push("ai", store.ai_allowed());
    let ready = app.torbox.as_ref().is_some_and(|tb| tb.has_deepseek());
    o.push("ai_ready", ready);
    let overridden = store.overridden().into_iter().map(Value::from);
    o.push("overridden", overridden.collect::<Vec<_>>());
    let criteria = rel::CRITERIA.iter().map(|(k, values)| {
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
    let store = &ask.app.release_prefs;
    let read = |v: &Value| Prefs::from_json(v).map_err(at_fault(400));
    if let Some(d) = b.get("defaults") {
        store.set_defaults(read(d)?).map_err(at_fault(500))?;
    }
    let key = Some(b.s("key").trim()).filter(|k| !k.is_empty());
    if let Some(key) = key {
        if !rel::valid_key(key) {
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
