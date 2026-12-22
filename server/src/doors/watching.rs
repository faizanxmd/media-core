//! What the apps ask for: the shelves, a film's page, the film itself, and where they got to.

use crate::app::App;
use crate::doors::ask::{done, done_with, list, not_found, refuse, say, say_value, Answer, Ask};
use crate::doors::http::{serve_file, serve_source, Response};
use crate::json::Value;
use crate::library::names::norm_title;
use crate::library::{self, StorageKind, Title, TitleKind};
use crate::pictures::showing::{count_in, showing, Showing};
use crate::playing::activity::StreamKind;
use shared::bytes::Who;
use std::path::Path;
use std::sync::Arc;

// The shelves.

/// Looks for what changed in the folder and at TorBox, without waiting for it.
fn look_for_news(app: &App) {
    app.catalog();
    app.sync_torbox_if_due();
}

fn shelf(ask: &Ask, kind: TitleKind, named: Option<&str>) -> library::Result<Vec<Value>> {
    let profile = ask.profile();
    let mut items = ask.app.library.v1_list(profile.as_deref(), kind, named)?;
    items.iter_mut().for_each(|i| count_in(ask.app, i));
    Ok(items)
}

pub fn movies(ask: &Ask) -> Answer {
    look_for_news(ask.app);
    say(vec![("items", shelf(ask, TitleKind::Movie, None)?.into())])
}

pub fn shows(ask: &Ask) -> Answer {
    look_for_news(ask.app);
    say(vec![("items", shelf(ask, TitleKind::Show, None)?.into())])
}

pub fn home(ask: &Ask) -> Answer {
    look_for_news(ask.app);
    let movies = shelf(ask, TitleKind::Movie, None)?;
    let shows = shelf(ask, TitleKind::Show, None)?;
    let mut going_on = match ask.profile() {
        Some(p) => ask.app.library.v1_continue_watching(&p, 40)?,
        None => vec![],
    };
    going_on.iter_mut().for_each(|i| count_in(ask.app, i));
    let mut recent: Vec<_> = movies.iter().chain(&shows).collect();
    recent.sort_by(|a, b| b.n("added").total_cmp(&a.n("added")));
    let recent: Vec<Value> = recent.into_iter().take(20).cloned().collect();
    say(vec![
        ("continue", going_on.into()),
        ("recent", recent.into()),
        ("movies", movies.into()),
        ("shows", shows.into()),
        ("downloading", Value::Null),
    ])
}

pub fn search(ask: &Ask) -> Answer {
    look_for_news(ask.app);
    let q = norm_title(ask.query("q").unwrap_or(""));
    let mut items = shelf(ask, TitleKind::Movie, Some(&q))?;
    items.extend(shelf(ask, TitleKind::Show, Some(&q))?);
    // That a search happened, and whether it found anything: never what was typed.
    browsed(ask, "search", "", !items.is_empty());
    say(vec![("items", items.into())])
}

/// Notes what a viewer looked through, for a profile with viewing history on. The manager's
/// own look-ups aren't browsing.
fn browsed(ask: &Ask, what: &str, title: &str, found: bool) {
    if ask.from_viewer_app() {
        if let Some(p) = ask.profile() {
            ask.app.telemetry.browse(&p, what, title, found);
        }
    }
}

// One title.

/// A title's page. Its film is made ready meanwhile, so Play starts at once.
pub fn item(ask: &Ask) -> Answer {
    let (app, id) = (ask.app, ask.parts[0]);
    app.catalog();
    let page = match in_library(ask, id) {
        Some(page) => page,
        None => at_torbox(ask, id)?,
    };
    browsed(ask, "page", id, true);
    say(page)
}

/// A film TorBox has, that isn't in the library yet.
fn at_torbox(ask: &Ask, id: &str) -> Result<Vec<(&'static str, Value)>, (u16, &'static str)> {
    let tb = ask.app.torbox.as_ref();
    let Some((tb, film)) = tb.and_then(|tb| Some((tb, tb.library_item(id)?))) else {
        return Err((404, "not in the library (rescanned?)"));
    };
    let key = crate::torbox::stream_key(film.torrent_id, film.file_id);
    ask.core.make_ready(&key);
    let watch = ask.app.watch_for(ask.viewer());
    let known = tb.enrich_for(&film);
    Ok(vec![(
        "item",
        film.to_api_json(&watch, false, &known, false),
    )])
}

fn in_library(ask: &Ask, id: &str) -> Option<Vec<(&'static str, Value)>> {
    let (app, lib) = (ask.app, &ask.app.library);
    let profile = ask.profile();
    let p = profile.as_deref();
    let mut r = lib.resolve_v1_id(id).ok().flatten();
    if r.is_none() && app.torbox.is_some() {
        app.sync_torbox_library();
        r = lib.resolve_v1_id(id).ok().flatten();
    }
    let r = r?;
    let can_play = |l: &library::StorageLocation| {
        l.available
            && matches!(
                l.kind,
                StorageKind::LocalPermanent | StorageKind::TorBoxRemote
            )
    };
    if r.file.is_some() && !r.locations.iter().any(can_play) {
        return None;
    }
    let item_of = |id: &str| {
        let mut v = lib.v1_item(p, id).ok().flatten()?;
        count_in(app, &mut v);
        Some(v)
    };
    let page_of = |t: Title| item_of(&lib.v1_id_of(p, &t.id).ok()?);

    let mut out = vec![("item", item_of(id)?)];
    let title = &r.title;
    match title.kind {
        TitleKind::Movie | TitleKind::Episode => {
            if title.kind == TitleKind::Episode {
                let next = lib.episode_after(&title.id).ok().flatten();
                out.extend(next.and_then(page_of).map(|v| ("next", v)));
            }
            ask.core.make_ready(id);
        }
        TitleKind::Show | TitleKind::Season => {
            let show = title.show_id.as_ref().unwrap_or(&title.id);
            let season = (title.kind == TitleKind::Season).then_some(title.id.as_str());
            let pick = lib.episode_pick(p.unwrap_or_default(), show, season, true);
            if let Some(v) = pick.ok().flatten().and_then(page_of) {
                ask.core.make_ready(v.s("id"));
                out.push(("up_next", v));
            }
        }
    }
    Some(out)
}

pub fn copies(ask: &Ask) -> Answer {
    let profile = ask.profile();
    let id = ask.parts[0];
    let mut copies = ask.app.library.v1_copies(profile.as_deref(), id)?;
    copies.iter_mut().for_each(|c| count_in(ask.app, c));
    list("copies", &copies, Value::clone)
}

// What was watched.

const NO_PROFILE: (u16, &str) = (409, "Profile no longer exists. Choose a profile.");

/// Writes down what `profile` watched. A film only just added may not be in the library
/// yet, so that is brought up to date before giving up.
fn write_down<T>(
    app: &App,
    profile: &str,
    id: &str,
    write: impl Fn() -> library::Result<T>,
) -> Result<T, (u16, String)> {
    let once = || {
        let gone = || (409, "Profile no longer exists".to_string());
        app.profiles.with_viewer(profile, &write).ok_or_else(gone)
    };
    let mut res = once()?;
    if matches!(res, Err(library::Error::NotFound(_))) {
        if app.catalog().get(id).is_some() {
            app.sync_library();
        } else if app.torbox.is_some() {
            app.sync_torbox_library();
        }
        res = once()?;
    }
    res.map_err(|e| match e {
        library::Error::NotFound(_) | library::Error::Invalid(_) => (404, "unknown item".into()),
        e => (500, e.to_string()),
    })
}

/// Where a viewer got to. Newer apps number their reports, so a late one can't undo a
/// newer one.
pub fn progress(ask: &Ask) -> Answer {
    ask.library_can_change()?;
    let (app, lib) = (ask.app, &ask.app.library);
    let b = ask.object()?;
    let id = b.s("id");
    let profile = ask.profile().ok_or(NO_PROFILE)?;
    let order = match (b.get("session"), b.get("seq")) {
        (None, None) => None,
        (Some(Value::Str(session)), Some(Value::Num(seq)))
            if (1..=64).contains(&session.len())
                && (1.0..=9_007_199_254_740_991.0).contains(seq)
                && seq.fract() == 0.0 =>
        {
            Some((session.clone(), *seq as i64))
        }
        _ => return refuse(400, "invalid progress sequence"),
    };
    let session = order.as_ref().map_or("", |(s, _)| s).to_string();
    let report = library::Report {
        pos_ms: b.n("pos") as i64,
        dur_ms: b.n("dur") as i64,
        ended: b.get("ended").and_then(Value::bool).unwrap_or(false),
        at: b.n("at"),
        order,
        ..library::Report::default()
    };
    let write = || lib.report_progress_v1(&profile, id, &report);
    let state = write_down(app, &profile, id, write)?;

    let (pos, dur) = (report.pos_ms, report.dur_ms);
    let history = &app.telemetry;
    history.progress(&profile, &session, id, pos, dur, report.ended);
    // The next-episode prefetch rule, in shadow mode: scored, never acted on.
    history.prefetch(&profile, id, pos, dur, || {
        let t = lib.resolve_v1_id(id).ok().flatten()?.title;
        if t.kind != TitleKind::Episode {
            return None;
        }
        let next = lib.episode_after(&t.id).ok().flatten()?;
        lib.v1_id_of(Some(&profile), &next.id).ok()
    });
    say_value(&state.to_wstate().to_json())
}

pub fn watched(ask: &Ask) -> Answer {
    ask.library_can_change()?;
    let (app, lib) = (ask.app, &ask.app.library);
    let b = ask.object()?;
    let id = b.s("id");
    let on = b.get("watched").and_then(Value::bool).unwrap_or(false);
    let profile = ask.profile().ok_or(NO_PROFILE)?;
    write_down(app, &profile, id, || {
        lib.set_watched_v1(&profile, &[id], on)
    })?;
    let Some(mut item) = lib.v1_item(Some(&profile), id)? else {
        return not_found();
    };
    count_in(app, &mut item);
    done_with(vec![("item", item)])
}

/// How playing is going, from the player itself.
pub fn report(ask: &Ask) -> Answer {
    if ask.req.body.len() > 64 << 10 {
        return refuse(413, "report too large");
    }
    let app = ask.app;
    let b = ask.object()?;
    let heard = app
        .diag
        .report(ask.device(), &b)
        .map_err(|why| (400, why))?;
    if let Some(row) = heard.health {
        app.telemetry.attempt(row);
    }
    app.record_unfinished();
    // Sound and subtitle choices: kept only for a profile with viewing history on.
    if let Some(p) = ask.profile() {
        for (kind, what, picked) in heard.choices {
            app.telemetry.choice(&p, &heard.title, &kind, &what, picked);
        }
    }
    done()
}

// The film and what goes with it.

fn video_mime(ext: &str) -> &'static str {
    match ext {
        "mkv" => "video/x-matroska",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" => "video/mp2t",
        _ => "application/octet-stream",
    }
}

/// The original file, with byte ranges: the plain HTTP way to play or, with `dl`, to
/// download, beside `core://`. It counts as playing until the last byte is written.
pub fn stream(ask: &Ask) -> Answer {
    let (app, req, id) = (ask.app, ask.req, ask.parts[0]);
    let place = app.place_of_id(id).or_else(|| {
        // Perhaps it was only just added at TorBox.
        app.sync_torbox_library();
        app.place_of_id(id)
    });
    let Some(place) = place.filter(|p| !p.is_torbox() || app.torbox.is_some()) else {
        return not_found();
    };
    let film = app.film(place);
    let from_torbox = film.place.is_torbox();
    let copying = ask.query("dl").is_some_and(|d| !d.is_empty());
    let who = if copying { Who::Copying } else { Who::Watching };
    let bytes = match app.open(&film.place, who) {
        Ok(b) => b,
        Err(e) if from_torbox => return refuse(502, e.to_string()),
        Err(_) => return not_found(),
    };
    let src = bytes.src.clone();
    let Some(size) = src.len() else {
        src.cancel();
        return refuse(502, "TorBox didn't say how big the file is");
    };
    let mime = video_mime(&library::catalog::ext(&film.name));
    let mut r = if req.method == "HEAD" {
        src.cancel();
        serve_source(req, src, size, mime, None)
    } else {
        let playing = Arc::new(app.activity.register_with(
            StreamKind::HttpStream,
            from_torbox,
            film.key.clone(),
            film.label.clone(),
            ask.device(),
        ));
        let at = playing.clone();
        let progress = move |off| at.update_position(None, Some(off));
        let note = app.stored_note(&film, &bytes);
        serve_source(req, src, size, mime, Some(Box::new(progress))).with_guard((
            playing,
            bytes.stored,
            note,
        ))
    };
    if copying {
        let name = film.name.replace('"', "");
        let save_as = format!("attachment; filename=\"{name}\"");
        return Ok(r.header_if_served("Content-Disposition", &save_as));
    }
    if r.status < 300 && req.method == "GET" {
        // In diagnostics, one record a film.
        let cloud = app.catalog().get(id).is_none();
        let kept = app
            .diag
            .http_request(ask.device(), &req.path, r.len(), cloud);
        let before = r._guard.take();
        r = r.with_guard((before, kept));
    }
    Ok(r)
}

pub fn subtitles(ask: &Ask) -> Answer {
    let inside = |file: &Path| match (ask.app.root.canonicalize(), file.canonicalize()) {
        (Ok(root), Ok(file)) => file.starts_with(root),
        _ => false,
    };
    let c = ask.app.catalog();
    let n = ask.parts[1].parse::<usize>().ok();
    let film = c.get(ask.parts[0]);
    match film.zip(n).and_then(|(film, n)| film.subs.get(n)) {
        Some(s) if inside(&s.file) => {
            let mime = format!("{}; charset=utf-8", s.mime);
            Ok(serve_file(ask.req, &s.file, &mime))
        }
        _ => not_found(),
    }
}

pub fn scrub_pictures(ask: &Ask) -> Answer {
    let new_app = ask.query("v") == Some("2");
    let bin = "application/octet-stream";
    let r = match showing(ask.app, ask.parts[0], new_app, ask.query("have")) {
        Some(Showing::File(file)) => {
            serve_file(ask.req, &file, bin).header_if_served("Cache-Control", "private, no-cache")
        }
        Some(Showing::Rewritten(strip)) => {
            Response::new(200, bin, strip).header("Cache-Control", "private, no-cache")
        }
        Some(Showing::Partial(strip)) => Response::new(200, bin, strip)
            .header("Cache-Control", "private, no-store")
            .header("X-Thumbs-Partial", "1"),
        Some(Showing::NothingNew) => Response::new(204, bin, Vec::new()),
        None => return not_found(),
    };
    Ok(r)
}

const IMG_SIZES: &[&str] = &[
    "w92", "w154", "w185", "w300", "w342", "w500", "w780", "w1280", "original",
];

/// A TMDB image file name: `[A-Za-z0-9_-]{5,64}\.(jpg|png)`.
fn img_name(f: &str) -> bool {
    let Some((stem, ext)) = f.rsplit_once('.') else {
        return false;
    };
    (ext == "jpg" || ext == "png")
        && (5..=64).contains(&stem.len())
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Posters and other artwork, kept here after the first time.
pub fn poster(ask: &Ask) -> Answer {
    let (size, file) = (ask.parts[0], ask.parts[1]);
    let Some(state) = &ask.app.state else {
        return not_found();
    };
    if !IMG_SIZES.contains(&size) || !img_name(file) {
        return not_found();
    }
    let mut kept = state.join("tmdb/img").join(format!("{size}_{file}"));
    if !kept.is_file() {
        let tmdb = ask.app.tmdb.as_ref();
        if let Some(fetched) = tmdb.and_then(|t| t.fetch_image(size, file)) {
            kept = fetched;
        }
    }
    let png = file.ends_with(".png");
    let mime = if png { "image/png" } else { "image/jpeg" };
    let r = serve_file(ask.req, &kept, mime);
    Ok(r.header_if_served("Cache-Control", "public, max-age=31536000, immutable"))
}
