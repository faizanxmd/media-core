//! Library, catalog, watch progress, editions, artwork, subtitles, and thumbnails endpoints.

use super::{err, inside_root, json, json_body, library_err, map, not_found, selected_profile};
use crate::app::App;
use crate::catalog::{Catalog, Kind};
use crate::http::{serve_file, Request, Response};
use crate::json::Value;
use crate::library::{self, StorageKind, TitleKind};
use crate::names::norm_title;
use crate::thumbs::{self, Thumbs};
use crate::watch::Watch;
use crate::Handle;
use std::path::Path;

const IMG_SIZES: &[&str] = &[
    "w92", "w154", "w185", "w300", "w342", "w500", "w780", "w1280", "original",
];

fn watch_for(app: &App, req: &Request) -> std::sync::Arc<Watch> {
    app.watch_for(selected_profile(req))
}

/// Scrub strip sizes: a v2 strip's (by v1 id) where one was made, else a v1 strip's.
struct ThumbIndex<'a> {
    v1: &'a Thumbs,
    v2: std::collections::HashMap<String, usize>,
}

impl ThumbIndex<'_> {
    fn count(&self, id: &str) -> usize {
        self.v2
            .get(id)
            .copied()
            .unwrap_or_else(|| self.v1.count(id))
    }
}

fn thumb_index(app: &App) -> ThumbIndex<'_> {
    ThumbIndex {
        v1: &app.thumbs,
        v2: app.library.v1_thumb_counts().unwrap_or_default(),
    }
}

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

/// What a response holds of an item.
#[derive(Clone, Copy, Default)]
struct Shape {
    deep: bool,
    with_show: bool,
    slim: bool,
    no_chapters: bool,
}

fn item_json(c: &Catalog, w: &Watch, thumbs: &ThumbIndex, i: usize, shape: Shape) -> Value {
    let it = c.item(i);
    let mut meta = it.meta.clone();
    let mut show = it.show.clone();
    if shape.with_show && it.kind == Kind::Episode {
        if let Some(sm) = c.get(&it.show_id).and_then(|s| s.meta.as_ref()) {
            let mut m = meta.take().unwrap_or_else(Value::obj);
            for k in ["backdrop", "poster", "cert"] {
                if m.s(k).is_empty() && !sm.s(k).is_empty() {
                    m.set(k, sm.s(k));
                }
            }
            match sm.s("logo") {
                "" => m.remove("logo"),
                l => m.set("logo", l),
            }
            meta = Some(crate::catalog::tmeta(&m));
            show = sm.s("title").to_string();
        }
    }
    if shape.slim {
        if let Some(m) = meta.as_mut() {
            m.remove("cast");
        }
    }
    let mut info = it.info.clone();
    if shape.no_chapters {
        if let Some(i) = info.as_mut() {
            i.remove("chapters");
        }
    }
    let mut v = Value::obj();
    v.push("id", it.id.as_str());
    v.push("type", it.kind.name());
    v.push("source", "local");
    v.push("title", it.title.as_str());
    if it.year != 0 {
        v.push("year", it.year);
    }
    if !it.show_id.is_empty() {
        v.push("show_id", it.show_id.as_str());
    }
    if !show.is_empty() {
        v.push("show", show);
    }
    if it.season != 0 {
        v.push("season", it.season);
    }
    if it.episode != 0 {
        v.push("episode", it.episode);
    }
    v.push("added", it.added);
    if it.size != 0 {
        v.push("size", it.size);
    }
    if let Some(i) = info {
        v.push("info", i);
    }
    if !it.subs.is_empty() {
        let subs = it
            .subs
            .iter()
            .map(|s| {
                let mut o = Value::obj();
                if !s.lang.is_empty() {
                    o.push("lang", s.lang.as_str());
                }
                o.push("label", s.label.as_str());
                o.push("mime", s.mime);
                if s.forced {
                    o.push("forced", true);
                }
                o
            })
            .collect::<Vec<_>>();
        v.push("subs", subs);
    }
    let span = |(a, b): (f64, f64)| map(vec![("start", a.into()), ("end", b.into())]);
    if let Some(s) = it.intro {
        v.push("intro", span(s));
    }
    if let Some(s) = it.credits {
        v.push("credits", span(s));
    }
    if it.playable() {
        let n = thumbs.count(&it.id);
        if n > 0 {
            v.push("thumbs", n as i64);
        }
    }
    if it.count != 0 {
        v.push("count", it.count);
    }
    if let Some(m) = meta {
        v.push("meta", m);
    }
    if let Some(s) = w.get(&it.id) {
        v.push("watch", s.to_json());
    }
    if matches!(it.kind, Kind::Show | Kind::Season) {
        let unseen = c
            .episodes_of(i)
            .iter()
            .filter(|&&e| w.get(&c.item(e).id).is_none_or(|s| !s.watched))
            .count();
        if unseen != 0 {
            v.push("unseen", unseen);
        }
        if shape.deep && it.kind == Kind::Show && !it.seasons.is_empty() {
            let deep = Shape {
                deep: true,
                ..Shape::default()
            };
            let s: Vec<Value> = it
                .seasons
                .iter()
                .map(|&s| item_json(c, w, thumbs, s, deep))
                .collect();
            v.push("seasons", s);
        }
        if shape.deep && it.kind == Kind::Season && !it.eps.is_empty() {
            let e: Vec<Value> = it
                .eps
                .iter()
                .map(|&e| item_json(c, w, thumbs, e, Shape::default()))
                .collect();
            v.push("episodes", e);
        }
    }
    v
}

/// Select files and episodes exactly once, in the library.
pub(super) fn listing(app: &App, req: &Request, page: &str) -> library::Result<Response> {
    let lib = &app.library;
    let profile = app.profile_id(selected_profile(req));
    let p = profile.as_deref();
    let query = (page == "search").then(|| norm_title(req.query("q").unwrap_or("")));
    let mut movies = if page == "shows" {
        vec![]
    } else {
        lib.v1_list(p, TitleKind::Movie, query.as_deref())?
    };
    let shows = if page == "movies" {
        vec![]
    } else {
        lib.v1_list(p, TitleKind::Show, query.as_deref())?
    };
    if page == "home" {
        let cont = match p {
            Some(p) => lib.v1_continue_watching(p, 40)?,
            None => vec![],
        };
        let mut recent: Vec<_> = movies.iter().chain(&shows).collect();
        recent.sort_by(|a, b| b.n("added").total_cmp(&a.n("added")));
        let recent = recent.into_iter().take(20).cloned().collect();
        return Ok(json(
            200,
            &map(vec![
                ("continue", Value::Arr(cont)),
                ("recent", Value::Arr(recent)),
                ("movies", Value::Arr(movies)),
                ("shows", Value::Arr(shows)),
                ("downloading", Value::Null),
            ]),
        ));
    }
    movies.extend(shows);
    Ok(json(200, &map(vec![("items", Value::Arr(movies))])))
}

fn legacy_thumbs(app: &App, v: &mut Value) {
    if matches!(v.s("type"), "movie" | "episode") && v.get("thumbs").is_none() {
        let partial = app.partial_thumb_count_v1(v.s("id"));
        if partial > 0 {
            v.push("thumbs", partial as i64);
            v.push("thumbs_partial", true);
        } else if v.s("source") == "local" {
            let count = app.legacy_thumb_count(v.s("id"));
            if count > 0 {
                v.push("thumbs", count);
            }
        }
    }
    if let Value::Obj(fields) = v {
        for (key, val) in fields {
            if matches!(key.as_str(), "seasons" | "episodes") {
                if let Value::Arr(items) = val {
                    for item in items {
                        legacy_thumbs(app, item);
                    }
                }
            }
        }
    }
}

pub(super) fn item(core: &Handle, req: &Request, id: &str) -> Response {
    let app = core.app();
    app.catalog();
    if let Some(r) = library_item(core, req, id) {
        return r;
    }
    if let Some(tb_client) = app.torbox.as_ref() {
        if let Some(tb) = tb_client.library_item(id) {
            core.prewarm(&crate::torbox::stream_key(tb.torrent_id, tb.file_id));
            let enriched = tb_client.enrich_for(&tb);
            return json(
                200,
                &map(vec![(
                    "item",
                    tb.to_api_json(&watch_for(app, req), false, &enriched, false),
                )]),
            );
        }
    }
    err(404, "not in the library (rescanned?)")
}

fn library_item(core: &Handle, req: &Request, id: &str) -> Option<Response> {
    let app = core.app();
    let profile = app.profile_id(selected_profile(req));
    let p = profile.as_deref();
    let lib = &app.library;
    let mut r = lib.resolve_v1_id(id).ok().flatten();
    if r.is_none() && app.torbox.is_some() {
        app.sync_torbox_library();
        r = lib.resolve_v1_id(id).ok().flatten();
    }
    let r = r?;
    if r.file.is_some()
        && !r.locations.iter().any(|l| {
            l.available
                && matches!(
                    l.kind,
                    StorageKind::LocalPermanent | StorageKind::TorBoxRemote
                )
        })
    {
        return None;
    }
    let mut item = lib.v1_item(p, id).ok().flatten()?;
    legacy_thumbs(app, &mut item);
    let mut out = vec![("item", item)];
    let mut play: Option<String> = None;
    let item_of = |t: &library::Title| -> Option<Value> {
        let v1 = lib.v1_id_of(p, &t.id).ok()?;
        let mut v = lib.v1_item(p, &v1).ok().flatten()?;
        legacy_thumbs(app, &mut v);
        Some(v)
    };
    match r.title.kind {
        TitleKind::Movie => play = Some(id.to_string()),
        TitleKind::Episode => {
            play = Some(id.to_string());
            if let Some(n) = lib.episode_after(&r.title.id).ok().flatten() {
                if let Some(v) = item_of(&n) {
                    out.push(("next", v));
                }
            }
        }
        TitleKind::Show | TitleKind::Season => {
            let show = r
                .title
                .show_id
                .clone()
                .unwrap_or_else(|| r.title.id.clone());
            let season = (r.title.kind == TitleKind::Season).then_some(r.title.id.as_str());
            let pick = lib
                .episode_pick(p.unwrap_or_default(), &show, season, true)
                .ok()
                .flatten();
            if let Some(e) = pick {
                if let Some(v) = item_of(&e) {
                    play = Some(v.s("id").to_string());
                    out.push(("up_next", v));
                }
            }
        }
    }
    if let Some(v1) = play {
        core.prewarm(&v1);
    }
    Some(json(200, &map(out)))
}

pub(super) fn progress(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    if app.storage_failed() {
        return err(503, "Library storage unavailable. Retry later.");
    }
    let b = match json_body(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let id = b.s("id");
    let ended = b.get("ended").and_then(Value::bool).unwrap_or(false);
    let Some(profile) = app.profile_id(selected_profile(req)) else {
        return err(409, "Profile no longer exists. Choose a profile.");
    };
    let order = match (b.get("session"), b.get("seq")) {
        (None, None) => None,
        (Some(Value::Str(session)), Some(Value::Num(seq)))
            if (1..=64).contains(&session.len())
                && *seq >= 1.0
                && *seq <= 9_007_199_254_740_991.0
                && seq.fract() == 0.0 =>
        {
            Some((session.as_str(), *seq as i64))
        }
        _ => return err(400, "invalid progress sequence"),
    };
    let report = library::Report {
        pos_ms: b.n("pos") as i64,
        dur_ms: b.n("dur") as i64,
        ended,
        at: b.n("at"),
        order: order.map(|(s, n)| (s.to_string(), n)),
        ..library::Report::default()
    };
    let lib = &app.library;
    let write = || {
        app.profiles
            .with_viewer(&profile, || lib.report_progress_v1(&profile, id, &report))
    };
    let Some(mut res) = write() else {
        return err(409, "Profile no longer exists");
    };
    if matches!(res, Err(library::Error::NotFound(_))) {
        if app.catalog().get(id).is_some() {
            app.sync_library();
        } else if app.torbox.is_some() {
            app.sync_torbox_library();
        }
        let Some(retry) = write() else {
            return err(409, "Profile no longer exists");
        };
        res = retry;
    }
    match res {
        Ok(s) => {
            app.telemetry.progress(
                &profile,
                order.map_or("", |(s, _)| s),
                id,
                report.pos_ms,
                report.dur_ms,
                ended,
            );
            json(200, &s.to_wstate().to_json())
        }
        Err(library::Error::NotFound(_) | library::Error::Invalid(_)) => err(404, "unknown item"),
        Err(e) => err(500, &e.to_string()),
    }
}

pub(super) fn watched(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    if app.storage_failed() {
        return err(503, "Library storage unavailable. Retry later.");
    }
    let b = match json_body(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let c = app.catalog();
    let id = b.s("id");
    let on = b.get("watched").and_then(Value::bool).unwrap_or(false);
    let Some(profile) = app.profile_id(selected_profile(req)) else {
        return err(409, "Profile no longer exists. Choose a profile.");
    };
    let lib = &app.library;
    let write = || {
        app.profiles
            .with_viewer(&profile, || lib.set_watched_v1(&profile, &[id], on))
    };
    let Some(mut res) = write() else {
        return err(409, "Profile no longer exists");
    };
    if matches!(res, Err(library::Error::NotFound(_))) && c.get(id).is_some() {
        app.sync_library();
        let Some(retry) = write() else {
            return err(409, "Profile no longer exists");
        };
        res = retry;
    }
    match res {
        Ok(()) => {}
        Err(library::Error::NotFound(_)) => return err(404, "unknown item"),
        Err(e) => return err(500, &e.to_string()),
    }
    match lib.v1_item(Some(&profile), id) {
        Ok(Some(mut item)) => {
            legacy_thumbs(app, &mut item);
            json(200, &map(vec![("ok", true.into()), ("item", item)]))
        }
        Ok(None) => not_found(),
        Err(e) => library_err(&e),
    }
}

fn serve_thumb_file(req: &Request, p: &Path) -> Response {
    if req.query("v") != Some("2") && !thumbs::is_mct1(p) {
        return match std::fs::read(p).ok().and_then(|b| thumbs::as_mct1(&b)) {
            Some(v1) => Response::new(200, "application/octet-stream", v1)
                .header("Cache-Control", "private, no-cache"),
            None => not_found(),
        };
    }
    let mut r = serve_file(req, p, "application/octet-stream");
    if r.status < 300 {
        r = r.header("Cache-Control", "private, no-cache");
    }
    r
}

pub(super) fn thumbs(app: &App, req: &Request, id: &str) -> Response {
    match app.thumb_strip_v2_or_partial(id) {
        Some(crate::app::ThumbPayload::Complete(p)) => serve_thumb_file(req, &p),
        Some(crate::app::ThumbPayload::Partial(bin)) => {
            let body = if req.query("v") != Some("2") {
                match thumbs::as_mct1(&bin) {
                    Some(v1) => v1,
                    None => return not_found(),
                }
            } else {
                bin
            };
            Response::new(200, "application/octet-stream", body)
                .header("Cache-Control", "private, no-store")
                .header("X-Thumbs-Partial", "1")
        }
        None => match app.legacy_strip(id) {
            Some(p) => serve_thumb_file(req, &p),
            None => not_found(),
        },
    }
}

pub(super) fn sub(app: &App, req: &Request, id: &str, n: &str) -> Response {
    let c = app.catalog();
    let sub = c
        .get(id)
        .zip(n.parse::<usize>().ok())
        .and_then(|(it, n)| it.subs.get(n));
    match sub {
        Some(s) if inside_root(&app.root, &s.file) => {
            serve_file(req, &s.file, &format!("{}; charset=utf-8", s.mime))
        }
        _ => not_found(),
    }
}

pub(super) fn img(app: &App, req: &Request, size: &str, file: &str) -> Response {
    let (Some(state), true) = (&app.state, IMG_SIZES.contains(&size) && img_name(file)) else {
        return not_found();
    };
    let mut p = state.join("tmdb/img").join(format!("{size}_{file}"));
    if !p.is_file() {
        if let Some(fetched) = app.tmdb.as_ref().and_then(|t| t.fetch_image(size, file)) {
            p = fetched;
        }
    }
    let mime = if file.ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    };
    let mut r = serve_file(req, &p, mime);
    if r.status < 300 {
        r = r.header("Cache-Control", "public, max-age=31536000, immutable");
    }
    r
}

/// `/api/v2/editions/{merge,split,default}`: editions changed by hand.
pub(super) fn editions(app: &App, req: &Request, action: &str) -> Response {
    if app.storage_failed() {
        return err(503, "Library storage unavailable. Retry later.");
    }
    let b = match json_body(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let lib = &app.library;
    let need = |k: &str| -> Result<&str, Response> {
        match b.s(k).trim() {
            "" => Err(err(400, &format!("{k} is needed"))),
            v => Ok(v),
        }
    };
    let res = match action {
        "merge" => {
            let (keep, absorb) = match (need("keep_edition_id"), need("absorb_edition_id")) {
                (Ok(k), Ok(a)) => (k, a),
                (Err(r), _) | (_, Err(r)) => return r,
            };
            lib.merge_editions(keep, absorb)
                .and_then(|()| lib.get_edition(keep))
                .map(|e| e.map(|e| e.title_id))
        }
        "split" => {
            let file = match need("file_id") {
                Ok(f) => f,
                Err(r) => return r,
            };
            let label = match b.s("label").trim() {
                "" => "Split",
                l => l,
            };
            lib.split_file_to_new_edition(file, label)
                .map(|e| Some(e.title_id))
        }
        "default" => {
            let (title, edition) = match (need("title_id"), need("edition_id")) {
                (Ok(t), Ok(e)) => (t, e),
                (Err(r), _) | (_, Err(r)) => return r,
            };
            match lib.get_edition(edition) {
                Ok(Some(e)) if e.title_id == title => {
                    lib.set_default_edition(edition).map(|()| Some(e.title_id))
                }
                Ok(Some(_)) => return err(400, "that edition belongs to another title"),
                Ok(None) => return err(404, "no such edition"),
                Err(e) => Err(e),
            }
        }
        _ => return not_found(),
    };
    let profile = app.profile_id(selected_profile(req));
    match res {
        Ok(Some(title)) => match app.title_v2_json(&title, profile.as_deref()) {
            Ok(v) => json(200, &map(vec![("ok", true.into()), ("title", v)])),
            Err(e) => library_err(&e),
        },
        Ok(None) => json(200, &map(vec![("ok", true.into())])),
        Err(e) => library_err(&e),
    }
}

/// Removes an unavailable title from the library database.
pub(super) fn forget_title(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    if app.storage_failed() {
        return err(503, "Library storage unavailable. Retry later.");
    }
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = b.s("title_id").trim();
    if id.is_empty() {
        return err(400, "title_id is required");
    }
    match app.library.forget_title(id) {
        Ok(_) => json(200, &map(vec![("ok", true.into())])),
        Err(e) => err(500, &e.to_string()),
    }
}

/// Deletes one file's server copy, with its own subtitles, and nothing else.
pub(super) fn remove_local_copy(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    if app.storage_failed() {
        return err(503, "Library storage unavailable. Retry later.");
    }
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let lib = &app.library;
    let file = match lib.get_file(b.s("file_id").trim()) {
        Ok(Some(f)) => f,
        Ok(None) => return err(404, "file not found"),
        Err(e) => return err(500, &e.to_string()),
    };
    let locs = match lib.locations(&file.id) {
        Ok(l) => l,
        Err(e) => return err(500, &e.to_string()),
    };
    let Some(local) = locs
        .iter()
        .find(|l| l.kind == StorageKind::LocalPermanent && l.available)
    else {
        return err(409, "This copy isn't on the server");
    };
    let in_cloud = locs
        .iter()
        .any(|l| l.kind == StorageKind::TorBoxRemote && l.available);
    if !in_cloud && b.get("last").and_then(Value::bool) != Some(true) {
        return err(
            409,
            "This is the only copy of this file. Confirm to delete it for good.",
        );
    }
    let path = match (&local.local_path, &local.rel_path) {
        (Some(p), _) if Path::new(p).is_absolute() => std::path::PathBuf::from(p),
        (_, Some(r)) => app.root.join(r),
        _ => return err(409, "This copy's place on the server isn't known"),
    };
    let cat = app.catalog();
    let canon = path.canonicalize().ok();
    let subs = cat
        .items()
        .iter()
        .find(|it| {
            it.file
                .as_ref()
                .is_some_and(|f| f.canonicalize().ok() == canon)
        })
        .map(|it| it.subs.clone())
        .unwrap_or_default();
    match crate::ingest::remove_local_file(&app.root, &path, &subs) {
        Ok(()) => {
            core.prune_cache();
            app.refresh(true);
            json(200, &map(vec![("ok", true.into())]))
        }
        Err((s, m)) => err(s, &m),
    }
}

/// The library for the admin page.
pub(super) fn admin_library(core: &Handle, req: &Request) -> Value {
    let app = core.app();
    let w = watch_for(app, req);
    let c = app.catalog();
    let thumbs = thumb_index(app);
    let (matches, missing) = match app.tmdb.as_ref().filter(|t| t.configured()) {
        Some(t) => (Some(t.matches()), t.missing(&c)),
        None => (None, Default::default()),
    };
    let shape = Shape {
        slim: true,
        no_chapters: true,
        ..Shape::default()
    };
    let one = |i: usize| {
        let it = c.item(i);
        let mut v = item_json(&c, &w, &thumbs, i, shape);
        let (state, pinned) = match &matches {
            None => ("off", false),
            Some(m) => match m.get(it.folder()) {
                Some(&(id, pinned)) if id > 0 => ("ok", pinned),
                Some(_) => ("none", false),
                None => ("pending", false),
            },
        };
        v.push("match", state);
        if let Some(name) = it.file.as_ref().and_then(|f| f.file_name()) {
            v.push("file", name.to_string_lossy().as_ref());
        }
        if pinned {
            v.push("pinned", true);
        }
        if let Some(gaps) = missing.get(&it.id) {
            let n: usize = gaps.iter().map(|(_, e)| e.len()).sum();
            let list: Vec<Value> = gaps
                .iter()
                .map(|(s, eps)| {
                    map(vec![
                        ("season", (*s).into()),
                        (
                            "episodes",
                            Value::Arr(eps.iter().map(|&e| e.into()).collect()),
                        ),
                    ])
                })
                .collect();
            v.push("missing", Value::Arr(list));
            v.push("missing_count", n as i64);
        }
        v
    };
    let mut movies: Vec<Value> = c.movies.iter().map(|&i| one(i)).collect();
    if let Some(tb) = app.torbox.as_ref() {
        for t in tb.library_items() {
            let enriched = tb.enrich_for(&t);
            movies.push(t.to_api_json(&w, true, &enriched, true));
        }
    }
    map(vec![
        ("movies", Value::Arr(movies)),
        (
            "shows",
            Value::Arr(c.shows.iter().map(|&i| one(i)).collect()),
        ),
    ])
}

/// `{id, tmdb}`: matches a film or show to the TMDB title a person picked.
pub(super) fn library_match(core: &Handle, req: &Request) -> Response {
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let app = core.app();
    let Some(tmdb) = app.tmdb.as_ref().filter(|t| t.configured()) else {
        return err(503, "TMDB has no key");
    };
    let tid = b.n("tmdb") as i64;
    let cat = app.catalog();
    let Some(it) = cat.get(b.s("id")) else {
        return err(404, "item not found");
    };
    if !matches!(it.kind, Kind::Movie | Kind::Show) {
        return err(400, "only films and shows are matched");
    }
    let seasons: Vec<i32> = it.seasons.iter().map(|&s| cat.item(s).season).collect();
    if let Err(e) = tmdb.pin(it.folder(), it.kind, tid, &seasons) {
        return err(502, &e);
    }
    let id = it.id.clone();
    drop(cat);
    app.refresh(true);
    let c = app.catalog();
    let w = watch_for(app, req);
    let item = c
        .index(&id)
        .map(|i| item_json(&c, &w, &thumb_index(app), i, Shape::default()))
        .unwrap_or(Value::Null);
    json(200, &map(vec![("ok", true.into()), ("item", item)]))
}

pub(super) fn library_delete(core: &Handle, req: &Request) -> Response {
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = b.s("id");
    let app = core.app();
    let cat = app.catalog();
    match crate::ingest::delete_item(&app.root, &cat, id) {
        Ok(()) => {
            core.prune_cache();
            app.markers.remove(id);
            app.refresh(true);
            json(200, &map(vec![("ok", true.into())]))
        }
        Err((s, m)) => err(s, &m),
    }
}
