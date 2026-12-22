//! How the server and the playing are going, for the manager.

use crate::app::App;
use crate::doors::ask::{done, done_with, list, map, refuse, say, say_value, Answer, Ask};
use crate::journal::{problems::Problem, Journal};
use crate::json::Value;
use crate::library::folder::{Catalog, Item, Kind};
use crate::library::StorageKind;
use crate::playing::activity::{ActiveSession, StreamKind};
use crate::torbox;
use std::collections::HashMap;
use std::time::Instant;
use streaming::CacheKey;

pub fn system(ask: &Ask) -> Answer {
    let (app, core) = (ask.app, ask.core);
    let c = app.catalog();
    let (latest, checking) = app.updates.latest();
    let mut update = Value::obj();
    if let Some(l) = &latest {
        update.push("latest", l.as_str());
        update.push("available", crate::system::newer(l, crate::VERSION));
    }
    if checking {
        update.push("checking", true);
    }
    if app.updates.failed() {
        update.push("failed", true);
    }
    let titles = c.movies.iter().chain(&c.shows);
    let size: i64 = titles.map(|&i| c.item(i).size).sum();
    let deepseek = app.torbox.as_ref().is_some_and(|t| t.has_deepseek());
    let tmdb = app.tmdb.as_ref().is_some_and(|t| t.configured());
    say(vec![
        ("name", app.name.as_str().into()),
        ("version", crate::VERSION.into()),
        ("update", update),
        ("uptime", (app.started.elapsed().as_secs() as i64).into()),
        ("machine", crate::system::machine(&app.root, &app.cpu)),
        ("movies", c.movies.len().into()),
        ("shows", c.shows.len().into()),
        ("library_bytes", size.into()),
        ("playing", core.playing().len().into()),
        ("library_storage_ok", (!app.storage_failed()).into()),
        ("problems", app.journal.problems.list().len().into()),
        ("core_port", core.addr().port().into()),
        ("items", c.len().into()),
        ("jobs_active", app.jobs.active().into()),
        ("connections", (core.open_connections() as i64).into()),
        ("cached_films", (core.cached_films() as i64).into()),
        ("bytes_out", (core.stats().bytes_out as i64).into()),
        ("tmdb_ok", tmdb.into()),
        ("torbox_ok", app.torbox.is_some().into()),
        ("deepseek_ok", deepseek.into()),
    ])
}

/// The programs this server uses when they are there.
pub fn tools(_: &Ask) -> Answer {
    let tools = [(
        "ffmpeg",
        "In-flight audio decoding (TrueHD / DTS-HD MA → PCM)",
    )];
    list("tools", &tools, |&(id, feature)| {
        let paths = std::env::var_os("PATH").unwrap_or_default();
        let installed = std::env::split_paths(&paths).any(|dir| dir.join(id).is_file());
        map(vec![
            ("id", id.into()),
            ("feature", feature.into()),
            ("installed", installed.into()),
        ])
    })
}

pub fn events(ask: &Ask) -> Answer {
    list("events", &ask.app.journal.problems.list(), Problem::to_json)
}

pub fn events_clear(ask: &Ask) -> Answer {
    ask.app.journal.problems.clear();
    done()
}

/// What's streaming now: the device, the title, since when, and how far in.
pub fn playing(ask: &Ask) -> Answer {
    let c = ask.app.catalog();
    let devices = ask.app.auth.list_devices();
    let by_rel: HashMap<&str, &Item> = c
        .items()
        .iter()
        .filter(|it| !it.rel.is_empty())
        .map(|it| (it.rel.as_str(), it))
        .collect();
    list("playing", &ask.core.playing(), |p| {
        let mut v = Value::obj();
        match devices.iter().find(|d| Some(&d.id) == p.device.as_ref()) {
            Some(d) => {
                v.push("device", d.name.as_str());
                v.push("device_kind", d.kind.as_str());
            }
            None => v.push("device", "This computer"),
        }
        match by_rel.get(p.rel.as_str()) {
            Some(it) => {
                say_title(&mut v, &c, it);
                if let Ok(Some(w)) = ask.app.library.latest_progress(&it.id) {
                    v.push("pos", w.pos_ms);
                    if w.dur_ms > 0 {
                        v.push("dur", w.dur_ms);
                    }
                }
            }
            None if p.cloud || !p.label.is_empty() => {
                v.push("title", p.label.as_str());
                v.push("source", if p.cloud { "torbox" } else { "local" });
                if let Some(pos) = p.pos_ms {
                    v.push("pos", pos);
                }
            }
            None => v.push("title", p.rel.rsplit('/').next().unwrap_or("")),
        }
        v.push("since", p.since);
        v
    })
}

/// What a library film or episode is called, by TMDB's name when it has one.
fn say_title(v: &mut Value, c: &Catalog, it: &Item) {
    let known = |it: &Item| {
        let name = it.meta.as_ref()?.s("title").to_string();
        (!name.is_empty()).then_some(name)
    };
    v.push("id", it.id.as_str());
    v.push("type", it.kind.name());
    if it.kind == Kind::Episode {
        let show = c.get(&it.show_id).and_then(known);
        v.push("title", it.title.as_str());
        v.push("show", show.unwrap_or_else(|| it.show.clone()));
        v.push("season", it.season);
        v.push("episode", it.episode);
    } else {
        v.push("title", known(it).unwrap_or_else(|| it.title.clone()));
    }
}

/// The film store, and the streams open now.
pub fn cache(ask: &Ask) -> Answer {
    let mut v = Value::obj();
    match &ask.app.cache {
        Some(c) => {
            let cfg = c.config();
            v.push("enabled", true);
            v.push("punch_hole_supported", c.punch_hole_supported());
            v.push("disk_ok", c.disk_ok());
            v.push("disk_usage", c.disk_usage() as i64);
            v.push("max_bytes", cfg.max_bytes as i64);
            v.push("min_free_bytes", cfg.min_free_bytes as i64);
        }
        None => v.push("enabled", false),
    }
    let activity = &ask.app.activity;
    v.push("playing", activity.is_playing());
    let open: Vec<Value> = activity.active_sessions().iter().map(session).collect();
    v.push("sessions", open);
    say_value(&v)
}

fn session(s: &ActiveSession) -> Value {
    let mut o = Value::obj();
    o.push("session_id", s.session_id as i64);
    let kind = match s.kind {
        StreamKind::LocalCore => "local_core",
        StreamKind::CloudCore => "cloud_core",
        StreamKind::HttpStream => "http",
    };
    o.push("kind", kind);
    o.push("cloud", s.cloud);
    o.push("file", s.file_key.as_str());
    o.push("label", s.label.as_str());
    if let Some(d) = &s.device {
        o.push("device", d.as_str());
    }
    o.push("secs", s.started_at.elapsed().as_secs() as i64);
    if let Some(p) = s.play_pos_ms {
        o.push("pos", p);
    }
    if let Some(b) = s.play_byte_offset {
        o.push("byte", b as i64);
    }
    if s.kind != StreamKind::HttpStream {
        o.push("media_bytes", s.media_bytes as i64);
    }
    o
}

/// Forgets what is stored of one TorBox film that nobody is watching, to test starting it
/// from nothing. What was watched of it stays.
pub fn cache_evict(ask: &Ask) -> Answer {
    let (app, lib) = (ask.app, &ask.app.library);
    let b = ask.object()?;
    if b.get("confirm").and_then(Value::bool) != Some(true) {
        return refuse(400, "confirm: true is required");
    }
    let id = b.s("file_id").trim();
    if id.is_empty() {
        return refuse(400, "file_id is required");
    }
    let Some(cache) = app.cache.as_ref() else {
        return refuse(400, "Cloud cache is not enabled");
    };
    let Some(file) = lib.get_file(id)? else {
        return refuse(404, "No such file");
    };
    let places = lib.locations(id)?;
    let at_torbox = places
        .iter()
        .filter(|l| l.kind == StorageKind::TorBoxRemote)
        .find_map(|l| Some((l.torbox_torrent_id?, l.torbox_file_id?)))
        .filter(|&(torrent, file)| torrent > 0 && file >= 0)
        .map(|(torrent, file)| torbox::stream_key(torrent as u64, file as u64));
    let open = app.activity.all_sessions();
    let is_open = |key: &str| key == id || at_torbox.as_deref() == Some(key);
    if open.iter().any(|s| is_open(&s.file_key)) {
        return refuse(
            409,
            "Cannot clear cache while this file is active or playing",
        );
    }
    let stored = places
        .iter()
        .find(|l| l.kind == StorageKind::ManagedSparseCache)
        .and_then(|l| l.cache_key.clone())
        .filter(|k| !k.is_empty() && file.size_bytes > 0)
        .map(|k| CacheKey::new(k, file.size_bytes as u64));
    let Some(key) = stored.or_else(|| torbox::cache_key(&file.identity_key)) else {
        return refuse(400, "File has no cloud cache key");
    };
    let before = cache.cached_bytes(&key);
    let evicted = match cache.evict_inactive(&key) {
        Ok(Some(changed)) => changed,
        Ok(None) => {
            return refuse(
                409,
                "Cannot clear cache while this file is open in the cache",
            )
        }
        Err(_) => return refuse(500, "Could not clear the cache files"),
    };
    lib.remove_sparse_cache(id)?;
    let freed = if evicted { before } else { 0 };
    done_with(vec![
        ("file_id", id.into()),
        ("evicted", evicted.into()),
        ("freed_bytes", (freed as i64).into()),
    ])
}

// What the Journal says.

/// Takes in the playings that went quiet, so that what is read next has them.
fn up_to_date(app: &App) -> &Journal {
    if app.journal.write_lost(Instant::now()) {
        app.journal.book.catch_up();
    }
    &app.journal
}

pub fn diagnostics(ask: &Ask) -> Answer {
    let mut v = up_to_date(ask.app).plays.to_json();
    v.push("thumbs", ask.app.scrub.report());
    say_value(&v)
}

pub fn telemetry(ask: &Ask) -> Answer {
    say_value(&up_to_date(ask.app).book.health())
}

pub fn attempts(ask: &Ask) -> Answer {
    let num = |k: &str, def: u32| ask.query(k).and_then(|v| v.parse().ok()).unwrap_or(def);
    let (days, limit) = (num("days", 30), num("limit", 500));
    say_value(&up_to_date(ask.app).book.attempts(days, limit))
}

pub fn viewing(ask: &Ask) -> Answer {
    let Some(p) = ask.query("profile").filter(|p| !p.is_empty()) else {
        return refuse(400, "profile is needed");
    };
    say_value(&ask.app.journal.habits.to_json(p, ask.query("title")))
}

pub fn telemetry_settings(ask: &Ask) -> Answer {
    let (app, book) = (ask.app, &ask.app.journal.book);
    let b = ask.object()?;
    let p = b.s("profile");
    if !p.is_empty() && app.profile_id(Some(p)).as_deref() != Some(p) {
        return refuse(404, "no such profile");
    }
    book.change(&b).map_err(|why| (400, why))?;
    say_value(&book.health())
}

pub fn telemetry_delete(ask: &Ask) -> Answer {
    let b = ask.object()?;
    let (plays, habits) = match b.s("what") {
        "diagnostics" => (true, false),
        "viewing" => (false, true),
        "all" => (true, true),
        _ => return refuse(400, "what must be diagnostics, viewing or all"),
    };
    let profile = Some(b.s("profile")).filter(|p| !p.is_empty());
    let forgotten = ask.app.journal.forget(plays, habits, profile);
    forgotten.map_err(|why| (500, why))?;
    done()
}
