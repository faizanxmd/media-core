//! What the apps ask for: the shelves, a film's page, the film itself, and where they got to.

use crate::app::{is_item_id, App};
use crate::doors::ask::{done, done_with, list, not_found, refuse, say, say_value, Answer, Ask};
use crate::doors::http::{serve_file, serve_source, Response};
use crate::doors::packing::from_library;
use crate::library::names::norm_title;
use crate::library::{self, StorageKind, Title, TitleKind};
use crate::pictures::showing::{showing, Showing};
use crate::playing::activity::Over;
use shared::bytes::Who;
use shared::json::Value;
use std::path::Path;
use std::sync::Arc;

// The shelves.

/// Looks for what changed in the folder and at TorBox, without waiting for it.
fn look_for_news(app: &App) {
    app.look_for_changes();
    app.sync_torbox_if_due();
}

fn shelf(ask: &Ask, kind: TitleKind) -> library::Result<Vec<Value>> {
    ask.app.library.shelf(ask.profile().as_deref(), kind)
}

pub fn movies(ask: &Ask) -> Answer {
    look_for_news(ask.app);
    from_library(ask, "movies", || {
        Ok(vec![("items", shelf(ask, TitleKind::Movie)?.into())])
    })
}

pub fn shows(ask: &Ask) -> Answer {
    look_for_news(ask.app);
    from_library(ask, "shows", || {
        Ok(vec![("items", shelf(ask, TitleKind::Show)?.into())])
    })
}

/// How many of the films under "continue watching" are made ready while someone is at Home.
const READY_AT_HOME: usize = 2;

pub fn home(ask: &Ask) -> Answer {
    look_for_news(ask.app);
    from_library(ask, "home", || {
        let movies = shelf(ask, TitleKind::Movie)?;
        let shows = shelf(ask, TitleKind::Show)?;
        let going_on = match ask.profile() {
            Some(p) => ask.app.library.continue_watching_for_app(&p, 40)?,
            None => vec![],
        };
        // Most likely played next, and straight from here: Play then has nothing to fetch first.
        for film in going_on.iter().take(READY_AT_HOME) {
            ask.core.make_ready(film.s("id"));
        }
        let mut recent: Vec<_> = movies.iter().chain(&shows).collect();
        recent.sort_by(|a, b| b.n("added").total_cmp(&a.n("added")));
        let recent: Vec<Value> = recent.into_iter().take(20).cloned().collect();
        Ok(vec![
            ("continue", going_on.into()),
            ("recent", recent.into()),
            ("movies", movies.into()),
            ("shows", shows.into()),
            ("downloading", Value::Null),
        ])
    })
}

pub fn search(ask: &Ask) -> Answer {
    look_for_news(ask.app);
    let q = norm_title(ask.query("q").unwrap_or(""));
    let (lib, profile) = (&ask.app.library, ask.profile());
    let mut items = lib.search(profile.as_deref(), TitleKind::Movie, &q)?;
    items.extend(lib.search(profile.as_deref(), TitleKind::Show, &q)?);
    say(vec![("items", items.into())])
}

// One title.

/// A title's page. Its film is made ready meanwhile, so Play starts at once.
pub fn item(ask: &Ask) -> Answer {
    let (app, id) = (ask.app, ask.parts[0]);
    app.look_for_changes();
    let mut page = page(ask, id);
    if page.is_none() && app.torbox.is_some() {
        // Perhaps it was only just added at TorBox.
        app.sync_torbox_library();
        page = self::page(ask, id);
    }
    let Some(page) = page else {
        return refuse(404, "not in the library (rescanned?)");
    };
    say(page)
}

/// The page of a title that can be played, with what comes next.
fn page(ask: &Ask, id: &str) -> Option<Vec<(&'static str, Value)>> {
    let lib = &ask.app.library;
    let profile = ask.profile();
    let p = profile.as_deref();
    let r = lib.by_app_id(id).ok().flatten()?;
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
    let item_of = |id: &str| lib.item_for_app(p, id).ok().flatten();
    let page_of = |t: Title| item_of(&lib.app_id_of(p, &t.id).ok()?);

    let item = item_of(id)?;
    // The copy asked for may be gone, and this another.
    let shown = item.s("id").to_string();
    let mut out = vec![("item", item)];
    let title = &r.title;
    match title.kind {
        TitleKind::Movie | TitleKind::Episode => {
            if title.kind == TitleKind::Episode {
                let next = lib.episode_after(&title.id).ok().flatten();
                out.extend(next.and_then(page_of).map(|v| ("next", v)));
            }
            ask.core.make_ready(&shown);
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
    let copies = ask.app.library.copies_for_app(profile.as_deref(), id)?;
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
        if is_item_id(id) {
            app.look_again();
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
    let report = library::Report {
        pos_ms: b.n("pos") as i64,
        dur_ms: b.n("dur") as i64,
        ended: b.get("ended").and_then(Value::bool).unwrap_or(false),
        at: b.n("at"),
        order,
    };
    let write = || lib.report_progress(&profile, id, &report);
    let state = write_down(app, &profile, id, write)?;
    say_value(&state.for_app())
}

pub fn watched(ask: &Ask) -> Answer {
    ask.library_can_change()?;
    let (app, lib) = (ask.app, &ask.app.library);
    let b = ask.object()?;
    let id = b.s("id");
    let on = b.get("watched").and_then(Value::bool).unwrap_or(false);
    let profile = ask.profile().ok_or(NO_PROFILE)?;
    write_down(app, &profile, id, || lib.set_watched(&profile, id, on))?;
    let Some(item) = lib.item_for_app(Some(&profile), id)? else {
        return not_found();
    };
    done_with(vec![("item", item)])
}

/// How playing is going, from the player itself.
pub fn report(ask: &Ask) -> Answer {
    if ask.req.body.len() > 64 << 10 {
        return refuse(413, "report too large");
    }
    let b = ask.object()?;
    let journal = &ask.app.journal;
    let heard = journal.heard(ask.device(), &b);
    heard.map_err(|why| (400, why))?;
    done()
}

/// Why an app crashed or froze the last time, told when it is opened again.
pub fn crash(ask: &Ask) -> Answer {
    if ask.req.body.len() > 256 << 10 {
        return refuse(413, "report too large");
    }
    ask.app.journal.crashed(&ask.object()?)?;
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
    let mime = video_mime(&library::folder::ext(&film.name));
    let mut r = if req.method == "HEAD" {
        src.cancel();
        serve_source(req, src, size, mime, None)
    } else {
        let playing = Arc::new(app.activity.register(
            Over::Http,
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
        let plays = &app.journal.plays;
        let kept = plays.asked(ask.device(), &req.path, r.len(), from_torbox);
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
    let known = ask.app.library.by_app_id(ask.parts[0])?;
    let beside = known.and_then(|f| f.file?.manifest);
    let subs = beside.as_ref().and_then(|m| m.get("subs"));
    let n = ask.parts[1].parse::<usize>().ok();
    let sub = subs.zip(n).and_then(|(subs, n)| subs.arr().get(n));
    match sub.map(|s| (Path::new(s.s("file")), s.s("mime"))) {
        Some((file, mime)) if inside(file) => {
            let mime = format!("{mime}; charset=utf-8");
            Ok(serve_file(ask.req, file, &mime))
        }
        _ => not_found(),
    }
}

pub fn scrub_pictures(ask: &Ask) -> Answer {
    let bin = "application/octet-stream";
    let r = match showing(ask.app, ask.parts[0], ask.query("have")) {
        Some(Showing::File(file)) => {
            serve_file(ask.req, &file, bin).header_if_served("Cache-Control", "private, no-cache")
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
    "w92", "w154", "w185", "w300", "w342", "w500", "w780", "w1280", "w1920", "original",
];

/// A TMDB image file name: `[A-Za-z0-9_-]{5,64}\.(jpg|png|svg)`.
fn img_name(f: &str) -> bool {
    let Some((stem, ext)) = f.rsplit_once('.') else {
        return false;
    };
    matches!(ext, "jpg" | "png" | "svg")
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
    // The apps can't draw an SVG. TMDB has each of those as a PNG too, under the same name.
    let as_png = file.strip_suffix(".svg").map(|name| format!("{name}.png"));
    let file = as_png.as_deref().unwrap_or(file);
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
