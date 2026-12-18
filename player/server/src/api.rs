//! The HTTP API (`/api/v1/*` for apps, `/api/*` for admin).
//!
//! Every route needs a device key except `open_route`, and every request must come from
//! the home network. Opening an item's page parses its film ahead on the `core://` side, so
//! Play starts on a film already in memory.

use crate::auth::{home_addr, home_host, tailnet_addr, Who};
use crate::catalog::{Catalog, Kind};
use crate::http::{serve_file, Request, Response};
use crate::json::{self, Value};
use crate::names::norm_title;
use crate::pair::PollResult;
use crate::thumbs::{self, Thumbs};
use crate::watch::Watch;
use crate::Handle;
use std::net::{IpAddr, SocketAddr, UdpSocket};

/// Every route (method, pattern), for the docs and the tests.
pub const ROUTES: &[(&str, &str)] = &[
    ("GET", "/api/v1/hello"),
    ("GET", "/api/v1/prove"),
    ("GET", "/api/v1/speedtest"),
    ("GET", "/api/v1/app"),
    ("GET", "/api/v1/app.apk"),
    ("GET", "/api/v1/phone-app"),
    ("GET", "/api/v1/phone-app.apk"),
    ("POST", "/api/v1/pair/start"),
    ("POST", "/api/v1/pair/poll"),
    ("GET", "/api/setup/state"),
    ("POST", "/api/setup/claim"),
    ("GET", "/api/v1/me"),
    ("GET", "/api/v1/profiles"),
    ("GET", "/api/v1/home"),
    ("GET", "/api/v1/movies"),
    ("GET", "/api/v1/shows"),
    ("GET", "/api/v1/search"),
    ("GET", "/api/v1/item/{id}"),
    ("POST", "/api/v1/progress"),
    ("POST", "/api/v1/watched"),
    ("GET", "/api/v1/sub/{id}/{n}"),
    ("GET", "/api/v1/thumbs/{id}"),
    ("GET", "/api/v1/stream/{id}"),
    ("GET", "/api/v1/img/{size}/{file}"),
    ("POST", "/api/profiles"),
    ("POST", "/api/profiles/{id}/rename"),
    ("POST", "/api/profiles/{id}/delete"),
    ("GET", "/api/devices"),
    ("GET", "/api/pair/{code}"),
    ("POST", "/api/pair/approve"),
    ("POST", "/api/pair/deny"),
    ("POST", "/api/devices/{id}/revoke"),
    ("POST", "/api/tmdb/sync"),
    ("GET", "/api/tmdb/search"),
    ("POST", "/api/library/match"),
    ("GET", "/api/playing"),
    ("GET", "/api/events"),
    ("POST", "/api/events/clear"),
    ("POST", "/api/probe"),
    ("GET", "/api/jobs"),
    ("POST", "/api/jobs"),
    ("POST", "/api/jobs/{id}/{action}"),
    ("POST", "/api/clear"),
    ("GET", "/api/torbox"),
    ("GET", "/api/torbox/discover"),
    ("POST", "/api/torbox/curate"),
    ("POST", "/api/torbox/pick"),
    ("POST", "/api/torbox/grab"),
    ("POST", "/api/torbox/add"),
    ("POST", "/api/torbox/download"),
    ("POST", "/api/torbox/delete"),
    ("GET", "/api/library"),
    ("POST", "/api/library/delete"),
    ("POST", "/api/library/rescan"),
    ("GET", "/api/system"),
    ("GET", "/api/tools"),
];

/// Reachable without a key (still home network only): web shell, finding the server,
/// checking it, pairing a new device, and claiming first-time setup.
pub fn open_route(path: &str) -> bool {
    matches!(
        path,
        "/" | "/index.html"
            | "/api/v1/hello"
            | "/api/v1/prove"
            | "/api/v1/app"
            | "/api/v1/app.apk"
            | "/api/v1/phone-app"
            | "/api/v1/phone-app.apk"
            | "/api/v1/pair/start"
            | "/api/v1/pair/poll"
            | "/api/setup/state"
            | "/api/setup/claim"
    )
}

/// Kept to the home network even when Tailscale devices may manage the server: the video
/// itself, its subtitles, and claiming a server nobody has set up yet.
fn home_only_route(path: &str) -> bool {
    path.starts_with("/api/v1/stream/")
        || path.starts_with("/api/v1/sub/")
        || path == "/api/setup/claim"
}

// The manager remains a single self-contained response, including before pairing.
static WEB_HTML: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    include_str!("web.html")
        .replace(
            "<!-- palette -->",
            include_str!("../../../brand/palette.json"),
        )
        .replace(
            "<!-- horizon -->",
            include_str!("../../../brand/horizon.svg"),
        )
        .replace("<!-- studio -->", include_str!("../../../brand/studio.svg"))
});

const IMG_SIZES: &[&str] = &[
    "w92", "w154", "w185", "w300", "w342", "w500", "w780", "w1280", "original",
];

fn json(status: u16, v: &Value) -> Response {
    let mut body = v.to_json().into_bytes();
    body.push(b'\n');
    Response::new(status, "application/json", body).header("Cache-Control", "no-store")
}

/// A JSON object from pairs, keys sorted (as Go writes a map).
fn map(mut pairs: Vec<(&str, Value)>) -> Value {
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    Value::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn err(status: u16, msg: &str) -> Response {
    json(
        status,
        &map(vec![("ok", false.into()), ("error", msg.into())]),
    )
}

fn not_found() -> Response {
    Response::text(404, "404 page not found")
}

/// One request: the network, the key, then the route.
pub fn handle(core: &Handle, local: SocketAddr, req: &Request) -> Response {
    if !home_addr(req.peer) {
        let remote_ok =
            core.app().tailnet_admin && tailnet_addr(req.peer) && !home_only_route(&req.path);
        if !remote_ok {
            return Response::text(403, "This server is only open to its home network");
        }
    }
    if !req.header("host").is_none_or(home_host) {
        return Response::text(
            421,
            "Open this server by its address or its name on the home network",
        );
    }
    // CSRF guard on all mutations: reject cross-site fetches and require `application/json`
    // (forces a CORS preflight that this server never grants).
    if req.method == "POST" {
        if req
            .header("sec-fetch-site")
            .is_some_and(|s| s.eq_ignore_ascii_case("cross-site"))
        {
            return err(403, "cross-site request refused");
        }
        let ct = req.header("content-type").unwrap_or("");
        if !ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json")
        {
            return err(415, "Content-Type must be application/json");
        }
    }
    let app = core.app();
    let who = if open_route(&req.path) {
        None
    } else {
        let auth = req.header("authorization").unwrap_or("");
        let cookie = req.header("cookie").unwrap_or("");
        match app.auth.check_with_cookie(auth, cookie, req.peer) {
            Some(w) => Some(w),
            None => {
                return json(
                    401,
                    &map(vec![
                        ("ok", false.into()),
                        ("error", "pair".into()),
                        (
                            "message",
                            "This device isn't paired with the server.".into(),
                        ),
                    ]),
                )
            }
        }
    };
    let method = if req.method == "HEAD" {
        "GET"
    } else {
        &req.method
    };
    let parts: Vec<&str> = req.path.trim_start_matches('/').split('/').collect();
    let known = |m: &str| {
        if method == m {
            None
        } else {
            Some(err(405, "method not allowed").header("Allow", m))
        }
    };
    macro_rules! only {
        ($m:expr) => {
            if let Some(r) = known($m) {
                return r;
            }
        };
    }
    match parts[..] {
        [""] | ["index.html"] => {
            only!("GET");
            Response::new(
                200,
                "text/html; charset=utf-8",
                WEB_HTML.as_bytes().to_vec(),
            )
            .header("Cache-Control", "no-store")
        }
        ["api", "v1", "hello"] => {
            only!("GET");
            json(200, &hello(core, local))
        }
        ["api", "v1", "prove"] => {
            only!("GET");
            let (k, n) = (req.query("k").unwrap_or(""), req.query("n").unwrap_or(""));
            match app.auth.prove(k, n) {
                Ok(mac) => json(200, &map(vec![("mac", mac.into())])),
                Err((404, m)) => json(404, &map(vec![("ok", false.into()), ("error", m.into())])),
                Err((s, m)) => err(s, m),
            }
        }
        ["api", "v1", "speedtest"] => {
            only!("GET");
            speedtest(req)
        }
        ["api", "v1", "app"] => {
            only!("GET");
            app_file(app, req, "media-core.json", "application/json")
        }
        ["api", "v1", "app.apk"] => {
            only!("GET");
            app_file(
                app,
                req,
                "media-core.apk",
                "application/vnd.android.package-archive",
            )
        }
        ["api", "v1", "phone-app"] => {
            only!("GET");
            app_file(app, req, "media-core-phone.json", "application/json")
        }
        ["api", "v1", "phone-app.apk"] => {
            only!("GET");
            app_file(
                app,
                req,
                "media-core-phone.apk",
                "application/vnd.android.package-archive",
            )
        }
        ["api", "v1", "pair", "start"] => {
            only!("POST");
            pair_start(core, req)
        }
        ["api", "v1", "pair", "poll"] => {
            only!("POST");
            pair_poll(core, req)
        }
        ["api", "setup", "state"] => {
            only!("GET");
            setup_state(core, req)
        }
        ["api", "setup", "claim"] => {
            only!("POST");
            setup_claim(core, req)
        }
        ["api", "devices"] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            let devs: Vec<Value> = app
                .auth
                .list_devices()
                .iter()
                .map(|d| d.to_public_json())
                .collect();
            let waiting: Vec<Value> = app.pairing.waiting().iter().map(|p| p.to_json()).collect();
            json(
                200,
                &map(vec![
                    ("devices", Value::Arr(devs)),
                    ("waiting", Value::Arr(waiting)),
                ]),
            )
        }
        ["api", "pair", "approve"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            pair_approve(core, req)
        }
        ["api", "pair", "deny"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            pair_deny(core, req)
        }
        ["api", "pair", code] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            match app.pairing.info(code) {
                Some(pp) => json(200, &pp.to_json()),
                None => err(
                    404,
                    "No device is waiting with that code. Codes last 10 minutes.",
                ),
            }
        }
        ["api", "devices", id, "revoke"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            match app.auth.revoke_device(id) {
                Ok(true) => {
                    core.disconnect_device(id);
                    json(200, &map(vec![("ok", true.into())]))
                }
                Ok(false) => err(404, "device not found"),
                Err(e) => err(400, &e.to_string()),
            }
        }
        ["api", "tmdb", "sync"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            let updated = app.sync_tmdb();
            json(
                200,
                &map(vec![
                    ("ok", true.into()),
                    ("updated", (updated as i64).into()),
                ]),
            )
        }
        ["api", "probe"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            let b = match read_json_body(req) {
                Ok(v) => v,
                Err(r) => return r,
            };
            match crate::probe::probe(b.s("url")) {
                Ok(v) => json(200, &v),
                Err((s, m)) => err(s, &m),
            }
        }
        ["api", "jobs"] => {
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            match method {
                "GET" => {
                    if let Some(e) = app.ingest.load_error() {
                        return err(503, e);
                    }
                    let jobs: Vec<Value> = app.ingest.list().iter().map(|j| j.to_json()).collect();
                    json(200, &map(vec![("jobs", Value::Arr(jobs))]))
                }
                "POST" => jobs_add(core, req),
                _ => err(405, "method not allowed").header("Allow", "GET, POST"),
            }
        }
        ["api", "jobs", id, action] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            match app.ingest.action(id, action) {
                Ok(job) => json(200, &map(vec![("ok", true.into()), ("job", job.to_json())])),
                Err((s, m)) => err(s, &m),
            }
        }
        ["api", "clear"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            let cleared = match app.ingest.clear_finished() {
                Ok(n) => n,
                Err((s, m)) => return err(s, &m),
            };
            json(
                200,
                &map(vec![
                    ("ok", true.into()),
                    ("cleared", (cleared as i64).into()),
                ]),
            )
        }
        ["api", "torbox"] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            torbox_list(core)
        }
        ["api", "torbox", "discover"] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            torbox_discover(core, req)
        }
        ["api", "torbox", "curate"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            torbox_curate(core, req)
        }
        ["api", "torbox", "pick"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            torbox_pick(core, req)
        }
        ["api", "torbox", "grab"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            torbox_grab(core, req)
        }
        ["api", "torbox", "add"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            torbox_add(core, req)
        }
        ["api", "torbox", "download"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            torbox_download(core, req)
        }
        ["api", "torbox", "delete"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            torbox_delete(core, req)
        }
        ["api", "library"] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            json(200, &admin_library(core, req))
        }
        ["api", "library", "match"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            library_match(core, req)
        }
        ["api", "tmdb", "search"] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            tmdb_search(core, req)
        }
        ["api", "playing"] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            json(200, &map(vec![("playing", playing(core))]))
        }
        ["api", "events"] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            let evs: Vec<Value> = app.events.list().iter().map(|e| e.to_json()).collect();
            json(200, &map(vec![("events", Value::Arr(evs))]))
        }
        ["api", "events", "clear"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            app.events.clear();
            json(200, &map(vec![("ok", true.into())]))
        }
        ["api", "library", "delete"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            library_delete(core, req)
        }
        ["api", "library", "rescan"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            core.prune_cache();
            app.refresh(true);
            let c = app.catalog();
            json(
                200,
                &map(vec![
                    ("ok", true.into()),
                    ("items", (c.len() as i64).into()),
                ]),
            )
        }
        ["api", "system"] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            core.prune_cache();
            let c = app.catalog();
            let st = core.stats();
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
            let size: i64 = c
                .movies
                .iter()
                .chain(&c.shows)
                .map(|&i| c.item(i).size)
                .sum();
            json(
                200,
                &map(vec![
                    ("name", app.name.as_str().into()),
                    ("version", crate::VERSION.into()),
                    ("update", update),
                    ("uptime", (app.started.elapsed().as_secs() as i64).into()),
                    ("machine", crate::system::machine(&app.root, &app.cpu)),
                    ("movies", (c.movies.len() as i64).into()),
                    ("shows", (c.shows.len() as i64).into()),
                    ("library_bytes", size.into()),
                    ("playing", (core.playing().len() as i64).into()),
                    ("problems", (app.events.list().len() as i64).into()),
                    ("core_port", core.addr().port().into()),
                    ("items", (c.len() as i64).into()),
                    ("jobs_active", (app.ingest.active_count() as i64).into()),
                    ("connections", (core.open_connections() as i64).into()),
                    ("cached_films", (core.cached_films() as i64).into()),
                    ("bytes_out", (st.bytes_out as i64).into()),
                    ("aria2_ok", app.ingest.aria2_ok().into()),
                    (
                        "tmdb_ok",
                        app.tmdb.as_ref().is_some_and(|t| t.configured()).into(),
                    ),
                ]),
            )
        }
        ["api", "tools"] => {
            only!("GET");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            let tool_obj = |id: &str, feature: &str| {
                map(vec![
                    ("id", id.into()),
                    ("feature", feature.into()),
                    ("installed", crate::aria2::tool_installed(id).into()),
                ])
            };
            let tools = Value::Arr(vec![
                tool_obj("aria2c", "Downloading HTTP links and torrents"),
                tool_obj("7z", "Unpacking zip, rar and 7z archives"),
                tool_obj(
                    "ffmpeg",
                    "In-flight audio decoding (TrueHD / DTS-HD MA → PCM)",
                ),
            ]);
            json(200, &map(vec![("tools", tools)]))
        }
        ["api", "profiles"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            let b = match read_json_body(req) {
                Ok(v) => v,
                Err(r) => return r,
            };
            match app.profiles.create(b.s("name")) {
                Ok(p) => json(200, &p.to_json()),
                Err((s, e)) => err(s, &e),
            }
        }
        ["api", "profiles", id, "rename"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            let b = match read_json_body(req) {
                Ok(v) => v,
                Err(r) => return r,
            };
            match app.profiles.rename(id, b.s("name")) {
                Ok(p) => json(200, &p.to_json()),
                Err((s, e)) => err(s, &e),
            }
        }
        ["api", "profiles", id, "delete"] => {
            only!("POST");
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
            }
            match app.profiles.delete(id) {
                Ok(()) => json(200, &map(vec![("ok", true.into())])),
                Err((s, e)) => err(s, &e),
            }
        }
        ["api", "v1", "me"] => {
            only!("GET");
            json(200, &who.unwrap_or(Who::Local).to_json())
        }
        ["api", "v1", "profiles"] => {
            only!("GET");
            let list: Vec<Value> = app.profiles.list().iter().map(|p| p.to_json()).collect();
            json(200, &map(vec![("profiles", Value::Arr(list))]))
        }
        ["api", "v1", "home"] => {
            only!("GET");
            let w = watch_for(app, req);
            home(&app.catalog(), &w, &app.thumbs, app.torbox.as_ref())
        }
        ["api", "v1", "movies"] => {
            only!("GET");
            let c = app.catalog();
            let w = watch_for(app, req);
            let mut items = list_vec(&c, &w, &app.thumbs, &c.movies);
            if let Some(tb) = app.torbox.as_ref() {
                for t in tb.library_items() {
                    let enriched = tb.enrich_for(&t);
                    items.push(t.to_api_json(&w, false, &enriched, true));
                }
            }
            json(200, &map(vec![("items", Value::Arr(items))]))
        }
        ["api", "v1", "shows"] => {
            only!("GET");
            let c = app.catalog();
            let w = watch_for(app, req);
            json(
                200,
                &map(vec![("items", list(&c, &w, &app.thumbs, &c.shows))]),
            )
        }
        ["api", "v1", "search"] => {
            only!("GET");
            let c = app.catalog();
            let w = watch_for(app, req);
            let q = req.query("q").unwrap_or("");
            let hits = search(&c, q);
            let mut items = list_vec(&c, &w, &app.thumbs, &hits);
            let nq = norm_title(q);
            if !nq.is_empty() {
                if let Some(tb) = app.torbox.as_ref() {
                    for t in tb.library_items() {
                        let enriched = tb.enrich_for(&t);
                        let hay =
                            format!("{} {}", t.title, enriched.title.as_deref().unwrap_or(""));
                        if norm_title(&hay).contains(&nq) {
                            items.push(t.to_api_json(&w, false, &enriched, true));
                        }
                    }
                }
            }
            json(200, &map(vec![("items", Value::Arr(items))]))
        }
        ["api", "v1", "item", id] => {
            only!("GET");
            item(core, req, id)
        }
        ["api", "v1", "progress"] => {
            only!("POST");
            progress(core, req)
        }
        ["api", "v1", "watched"] => {
            only!("POST");
            watched(core, req)
        }
        ["api", "v1", "thumbs", id] => {
            only!("GET");
            match app.thumbs.file_of(id) {
                // Apps that read only `MCT1` (they don't ask for `v=2`) get it made on the fly.
                Some(p) if req.query("v") != Some("2") && !thumbs::is_mct1(&p) => {
                    match std::fs::read(&p).ok().and_then(|b| thumbs::as_mct1(&b)) {
                        Some(v1) => Response::new(200, "application/octet-stream", v1)
                            .header("Cache-Control", "public, max-age=31536000, immutable"),
                        None => not_found(),
                    }
                }
                Some(p) => {
                    let mut r = serve_file(req, &p, "application/octet-stream");
                    if r.status < 300 {
                        r = r.header("Cache-Control", "public, max-age=31536000, immutable");
                    }
                    r
                }
                None => not_found(),
            }
        }
        ["api", "v1", "sub", id, n] => {
            only!("GET");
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
        ["api", "v1", "stream", id] | ["api", "v1", "stream", id, _] => {
            only!("GET");
            stream(core, req, id)
        }
        ["api", "v1", "img", size, file] => {
            only!("GET");
            let (Some(state), true) = (&app.state, IMG_SIZES.contains(&size) && img_name(file))
            else {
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
        _ => not_found(),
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

/// This machine's home-network address the way out goes (no packet is sent to find it).
fn lan_ip(local: SocketAddr) -> Option<IpAddr> {
    let ip = local.ip();
    if !ip.is_unspecified() && !ip.is_loopback() {
        return Some(ip);
    }
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?; // a documentation address: only picks a route
    Some(s.local_addr().ok()?.ip())
}

/// `hello`, and what UDP discovery answers: name, addresses, API version, and the port of
/// the `core://` stream.
pub fn hello(core: &Handle, local: SocketAddr) -> Value {
    let lan: Vec<Value> = lan_ip(local)
        .filter(|ip| matches!(ip, IpAddr::V4(v) if v.is_private()))
        .map(|ip| Value::from(format!("http://{}", SocketAddr::new(ip, local.port()))))
        .into_iter()
        .collect();
    map(vec![
        ("name", core.app().name.as_str().into()),
        ("lan", lan.into()),
        ("api", 1i32.into()),
        ("pair", core.app().auth.required().into()),
        ("version", crate::VERSION.into()),
        ("core_port", core.addr().port().into()),
    ])
}

/// What a response holds of an item.
#[derive(Clone, Copy, Default)]
struct Shape {
    /// Seasons and episodes inside (`decorate(it, true)`).
    deep: bool,
    /// Episodes carry their show's artwork and logo (`withShow`).
    with_show: bool,
    /// No cast (`slimCast`).
    slim: bool,
    /// No chapters (poster rows and grids).
    no_chapters: bool,
}

fn selected_profile(req: &Request) -> Option<&str> {
    req.header("x-media-core-profile")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| req.query("profile").filter(|s| !s.trim().is_empty()))
}

fn watch_for(app: &crate::app::App, req: &Request) -> std::sync::Arc<Watch> {
    app.watch_for(selected_profile(req))
}

fn item_json(c: &Catalog, w: &Watch, thumbs: &Thumbs, i: usize, shape: Shape) -> Value {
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

/// Poster rows and grids: no chapters, no cast.
fn list_vec(c: &Catalog, w: &Watch, thumbs: &Thumbs, xs: &[usize]) -> Vec<Value> {
    let shape = Shape {
        slim: true,
        no_chapters: true,
        ..Shape::default()
    };
    xs.iter()
        .map(|&i| item_json(c, w, thumbs, i, shape))
        .collect()
}

fn list(c: &Catalog, w: &Watch, thumbs: &Thumbs, xs: &[usize]) -> Value {
    Value::Arr(list_vec(c, w, thumbs, xs))
}

fn home(
    c: &Catalog,
    w: &Watch,
    thumbs: &Thumbs,
    torbox: Option<&std::sync::Arc<crate::torbox::TorBox>>,
) -> Response {
    let cont: Vec<Value> = w
        .continue_row(c)
        .into_iter()
        .map(|i| {
            let shape = Shape {
                with_show: true,
                ..Shape::default()
            };
            item_json(c, w, thumbs, i, shape)
        })
        .collect();
    // Recently added: films by file date, shows by their newest episode.
    let mut recent: Vec<usize> = c.movies.iter().chain(&c.shows).copied().collect();
    recent.sort_by_key(|&i| std::cmp::Reverse(c.item(i).added));
    recent.truncate(20);
    let slim = Shape {
        slim: true,
        ..Shape::default()
    };
    let mut recent: Vec<Value> = recent
        .iter()
        .map(|&i| item_json(c, w, thumbs, i, slim))
        .collect();
    let mut movies = list_vec(c, w, thumbs, &c.movies);
    if let Some(tb) = torbox {
        for t in tb.library_items() {
            let enriched = tb.enrich_for(&t);
            let j = t.to_api_json(w, false, &enriched, true);
            if recent.len() < 24 {
                recent.push(j.clone());
            }
            movies.push(j);
        }
    }
    json(
        200,
        &map(vec![
            ("continue", cont.into()),
            ("recent", recent.into()),
            ("movies", Value::Arr(movies)),
            ("shows", list(c, w, thumbs, &c.shows)),
            // Nothing downloads here; Go writes its empty list as null.
            ("downloading", Value::Null),
        ]),
    )
}

/// Films and shows whose title, TMDB title or cast holds the words asked for.
fn search(c: &Catalog, q: &str) -> Vec<usize> {
    let q = norm_title(q);
    if q.is_empty() {
        return Vec::new();
    }
    c.movies
        .iter()
        .chain(&c.shows)
        .copied()
        .filter(|&i| {
            let it = c.item(i);
            let mut t = norm_title(&it.title);
            if let Some(m) = &it.meta {
                t += " ";
                t += &norm_title(m.s("title"));
                for p in m.get("cast").map(Value::arr).unwrap_or_default() {
                    t += " ";
                    t += &norm_title(p.s("name"));
                }
            }
            t.contains(&q)
        })
        .collect()
}

fn item(core: &Handle, req: &Request, id: &str) -> Response {
    let app = core.app();
    let c = app.catalog();
    let w = watch_for(app, req);
    let Some(i) = c.index(id) else {
        if let Some(tb_client) = app.torbox.as_ref() {
            if let Some(tb) = tb_client.library_item(id) {
                core.prewarm(&crate::torbox::stream_key(tb.torrent_id, tb.file_id));
                let enriched = tb_client.enrich_for(&tb);
                return json(
                    200,
                    &map(vec![("item", tb.to_api_json(&w, false, &enriched, false))]),
                );
            }
        }
        return err(404, "not in the library (rescanned?)");
    };
    let it = c.item(i);
    let full = Shape {
        deep: true,
        with_show: true,
        ..Shape::default()
    };
    let small = Shape {
        with_show: true,
        ..Shape::default()
    };
    let mut out = vec![("item", item_json(&c, &w, &app.thumbs, i, full))];
    // What Play would start: parse its film now, so it's in memory when Play is pressed.
    let mut play = it.playable().then_some(i);
    if it.kind == Kind::Episode {
        if let Some(n) = c.next_episode(i) {
            out.push(("next", item_json(&c, &w, &app.thumbs, n, small)));
        }
    }
    if matches!(it.kind, Kind::Show | Kind::Season) {
        // The big Play button: the episode in progress, or the next one not seen.
        let eps = c.episodes_of(i);
        let pick = w
            .carry_on(&c, &eps)
            .map(|p| p.0)
            .or_else(|| {
                eps.iter()
                    .copied()
                    .find(|&e| w.get(&c.item(e).id).is_none_or(|s| !s.watched))
            })
            .or_else(|| eps.first().copied());
        if let Some(p) = pick {
            out.push(("up_next", item_json(&c, &w, &app.thumbs, p, small)));
            play = Some(p);
        }
    }
    if let Some(p) = play {
        core.prewarm(&c.item(p).id);
    }
    json(200, &map(out))
}

/// The JSON body of a POST (`readJSON` in Go).
fn body(req: &Request) -> Result<Value, Response> {
    if !req
        .header("content-type")
        .is_some_and(|t| t.starts_with("application/json"))
    {
        return Err(err(415, "send JSON (Content-Type: application/json)"));
    }
    let s = std::str::from_utf8(&req.body).map_err(|_| err(400, "bad JSON: not UTF-8"))?;
    match json::parse(s) {
        Ok(v @ Value::Obj(_)) => Ok(v),
        Ok(_) => Err(err(400, "bad JSON: expected an object")),
        Err(e) => Err(err(400, &format!("bad JSON: {e}"))),
    }
}

fn progress(core: &Handle, req: &Request) -> Response {
    let b = match body(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let app = core.app();
    let id = b.s("id");
    if !app.catalog().get(id).is_some_and(|it| it.playable()) {
        return err(404, "unknown item");
    }
    let ended = b.get("ended").and_then(Value::bool).unwrap_or(false);
    let Some(w) = app.profiles.resolve(selected_profile(req)) else {
        return err(409, "Profile no longer exists. Choose a profile.");
    };
    let order = match (b.get("session"), b.get("seq")) {
        (None, None) => None, // older clients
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
    let s = w.report(
        id,
        b.n("pos") as i64,
        b.n("dur") as i64,
        ended,
        b.n("at"),
        order,
    );
    json(200, &s.to_json())
}

fn watched(core: &Handle, req: &Request) -> Response {
    let b = match body(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let app = core.app();
    let c = app.catalog();
    let Some(i) = c.index(b.s("id")) else {
        return err(404, "unknown item");
    };
    let ids: Vec<&str> = c
        .episodes_of(i)
        .iter()
        .map(|&e| c.item(e).id.as_str())
        .collect();
    let on = b.get("watched").and_then(Value::bool).unwrap_or(false);
    let Some(w) = app.profiles.resolve(selected_profile(req)) else {
        return err(409, "Profile no longer exists. Choose a profile.");
    };
    w.set_watched(&ids, on);
    let full = Shape {
        deep: true,
        with_show: true,
        ..Shape::default()
    };
    json(
        200,
        &map(vec![
            ("ok", true.into()),
            ("item", item_json(&c, &w, &app.thumbs, i, full)),
        ]),
    )
}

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

/// The original file, with byte ranges: the plain HTTP way to play, beside `core://`.
fn stream(core: &Handle, req: &Request, id: &str) -> Response {
    let app = core.app();
    let Some(file) = app.catalog().get(id).and_then(|it| it.file.clone()) else {
        return not_found();
    };
    if !inside_root(&app.root, &file) {
        return not_found();
    }
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ext = crate::catalog::ext(name);
    let mut r = serve_file(req, &file, video_mime(&ext));
    if r.status < 300 {
        if req.method != "HEAD" {
            r = r.with_guard(app.track_http_stream());
        }
        if req.query("dl").is_some_and(|d| !d.is_empty()) {
            let n = name.replace('"', "");
            r = r.header(
                "Content-Disposition",
                &format!("attachment; filename=\"{n}\""),
            );
        }
    }
    r
}

fn speedtest(req: &Request) -> Response {
    static BLOCK: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let chunk: &'static [u8] = BLOCK.get_or_init(|| {
        // 1 MiB incompressible pseudo-random payload so nothing on the path can compress it.
        let mut out = vec![0u8; 1 << 20];
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        for c in out.as_chunks_mut::<8>().0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            *c = s.to_le_bytes();
        }
        out
    });
    let n = req
        .query("bytes")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1 << 20)
        .clamp(1 << 20, 50 << 20);
    Response {
        status: 200,
        headers: vec![
            ("Content-Type".into(), "application/octet-stream".into()),
            ("Cache-Control".into(), "no-store".into()),
        ],
        body: crate::http::Body::Repeat { chunk, len: n },
        _guard: None,
    }
}

fn app_file(app: &crate::app::App, req: &Request, name: &str, mime: &str) -> Response {
    let Some(state) = &app.state else {
        return not_found();
    };
    let p = state.join("app").join(name);
    let mut r = serve_file(req, &p, mime);
    if r.status < 300 {
        r = r.header("Cache-Control", "no-store");
    }
    r
}

fn inside_root(root: &std::path::Path, file: &std::path::Path) -> bool {
    let (Ok(r), Ok(f)) = (root.canonicalize(), file.canonicalize()) else {
        return false;
    };
    f.starts_with(&r)
}

fn read_json_body(req: &Request) -> Result<Value, Response> {
    let text = std::str::from_utf8(&req.body).map_err(|_| err(400, "invalid utf-8 body"))?;
    json::parse(text).map_err(|_| err(400, "invalid json"))
}

fn session_cookie_header(tok: &str) -> String {
    format!("mc_session={tok}; HttpOnly; SameSite=Strict; Path=/; Max-Age=31536000")
}

fn pair_start(core: &Handle, req: &Request) -> Response {
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let host = req.header("host").unwrap_or("localhost");
    match core
        .app()
        .pairing
        .start(b.s("kind"), b.s("name"), req.peer, host)
    {
        Ok(v) => json(200, &v),
        Err((s, m)) => err(s, m),
    }
}

fn pair_poll(core: &Handle, req: &Request) -> Response {
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let app = core.app();
    match app.pairing.poll(b.s("poll"), &app.auth) {
        Ok(PollResult::Pending) => json(200, &map(vec![("state", "pending".into())])),
        Ok(PollResult::Denied) => json(200, &map(vec![("state", "denied".into())])),
        Ok(PollResult::Expired) => json(404, &map(vec![("state", "expired".into())])),
        Ok(PollResult::Approved {
            token,
            role,
            name,
            kind,
        }) => {
            if kind == "web" {
                let out = map(vec![
                    ("state", "approved".into()),
                    ("role", role.into()),
                    ("name", name.into()),
                ]);
                json(200, &out).header("Set-Cookie", &session_cookie_header(&token))
            } else {
                let out = map(vec![
                    ("state", "approved".into()),
                    ("role", role.into()),
                    ("name", name.into()),
                    ("token", token.into()),
                ]);
                json(200, &out)
            }
        }
        Err((s, m)) => err(s, &m),
    }
}

fn pair_approve(core: &Handle, req: &Request) -> Response {
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match core
        .app()
        .pairing
        .approve(b.s("code"), b.s("name"), b.s("role"))
    {
        Ok(pp) => json(
            200,
            &map(vec![("ok", true.into()), ("device", pp.to_json())]),
        ),
        Err(m) => err(404, m),
    }
}

fn pair_deny(core: &Handle, req: &Request) -> Response {
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if core.app().pairing.deny(b.s("code")) {
        json(200, &map(vec![("ok", true.into())]))
    } else {
        err(
            404,
            "No device is waiting with that code. Codes last 10 minutes.",
        )
    }
}

fn setup_state(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    let locked = app.pairing.setup_locked_s(req.peer);
    let mut pairs = vec![
        ("claimed", app.auth.claimed().into()),
        ("name", app.name.as_str().into()),
    ];
    if locked > 0 {
        pairs.push(("locked_s", locked.into()));
    }
    json(200, &map(pairs))
}

fn setup_claim(core: &Handle, req: &Request) -> Response {
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let app = core.app();
    match app
        .pairing
        .claim(b.s("code"), b.s("name"), req.peer, &app.auth)
    {
        Ok((tok, out)) => json(200, &out).header("Set-Cookie", &session_cookie_header(&tok)),
        Err((s, m)) => err(s, &m),
    }
}

fn jobs_add(core: &Handle, req: &Request) -> Response {
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let new_job = crate::ingest::NewJob {
        url: b.s("url").to_string(),
        kind: b.s("kind").to_string(),
        title: b.s("title").to_string(),
        year: b.n("year") as i32,
        season: b.n("season") as i32,
        episode: b.n("episode") as i32,
    };
    match core.app().ingest.add_job(new_job) {
        Ok(job) => json(200, &map(vec![("ok", true.into()), ("job", job.to_json())])),
        Err((s, m)) => err(s, &m),
    }
}

fn torbox_list(core: &Handle) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return json(
            200,
            &map(vec![
                ("configured", false.into()),
                ("deepseek", false.into()),
                ("torrents", Value::Arr(Vec::new())),
            ]),
        );
    };
    match tb.my_list() {
        Ok(list) => json(
            200,
            &map(vec![
                ("configured", true.into()),
                ("deepseek", tb.has_deepseek().into()),
                (
                    "torrents",
                    Value::Arr(list.iter().map(|t| t.to_json()).collect()),
                ),
            ]),
        ),
        Err(e) => err(502, &e),
    }
}

fn torbox_add(core: &Handle, req: &Request) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match tb.create_torrent(b.s("magnet")) {
        Ok(created) => json(
            200,
            &map(vec![("ok", true.into()), ("torrent", created.to_json())]),
        ),
        Err(e) => err(400, &e),
    }
}

fn torbox_download(core: &Handle, req: &Request) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let tid = b.n("torrent_id") as u64;
    let fid = b.n("file_id") as u64;
    if tid == 0 {
        return err(400, "torrent_id is required");
    }
    let url = match tb.request_dl(tid, fid) {
        Ok(u) => u,
        Err(e) => return err(502, &e),
    };
    let new_job = crate::ingest::NewJob {
        url,
        kind: b.s("kind").to_string(),
        title: b.s("title").to_string(),
        year: b.n("year") as i32,
        season: b.n("season") as i32,
        episode: b.n("episode") as i32,
    };
    match core.app().ingest.add_job(new_job) {
        Ok(job) => json(200, &map(vec![("ok", true.into()), ("job", job.to_json())])),
        Err((s, m)) => err(s, &m),
    }
}

fn torbox_delete(core: &Handle, req: &Request) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let tid = b.n("torrent_id") as u64;
    if tid == 0 {
        return err(400, "torrent_id is required");
    }
    match tb.delete_torrent(tid) {
        Ok(()) => json(200, &map(vec![("ok", true.into())])),
        Err(e) => err(502, &e),
    }
}

fn torbox_discover(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    let Some(tb) = app.torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let kind_str = req.query("kind").unwrap_or("movie");
    let is_show = kind_str == "show";
    let season = req
        .query("season")
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1);
    let episode = req
        .query("episode")
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1);
    let imdb_id = if let Some(im) = req.query("imdb").filter(|s| !s.trim().is_empty()) {
        im.trim().to_string()
    } else if let Some(tid) = req.query("tmdb").and_then(|s| s.parse::<i64>().ok()) {
        let Some(tmdb) = app.tmdb.as_ref() else {
            return err(503, "TMDB is not configured");
        };
        let k = if is_show { Kind::Show } else { Kind::Movie };
        match tmdb.imdb_id(k, tid) {
            Some(id) => id,
            None => return err(404, "No IMDb ID found for this title on TMDB"),
        }
    } else {
        return err(400, "Pass tmdb or imdb query parameter");
    };
    match tb.discover(is_show, &imdb_id, season, episode) {
        Ok(list) => json(
            200,
            &map(vec![
                ("imdb", imdb_id.into()),
                (
                    "releases",
                    Value::Arr(list.iter().map(|r| r.to_json()).collect()),
                ),
            ]),
        ),
        Err(e) => err(502, &e),
    }
}

fn torbox_grab(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    let Some(tb) = app.torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let hash = b.s("hash");
    let filename = b.s("filename");
    let mode = b.s("mode");
    let grabbed = match tb.grab_hash(hash, filename) {
        Ok(g) => g,
        Err(e) => return err(502, &e),
    };
    if !grabbed.ready {
        return json(
            200,
            &map(vec![
                ("ok", true.into()),
                ("ready", false.into()),
                ("torrent_id", (grabbed.torrent_id as i64).into()),
            ]),
        );
    }
    let core_path = format!("torbox/{}/{}", grabbed.torrent_id, grabbed.file_id);
    let item_id = format!("tb_{}_{}", grabbed.torrent_id, grabbed.file_id);
    let tmdb_id = b.n("tmdb") as i64;
    tb.ensure_enriched(
        &item_id,
        grabbed.torrent_id,
        grabbed.file_id,
        if b.s("title").is_empty() {
            &grabbed.file_name
        } else {
            b.s("title")
        },
        &grabbed.file_name,
        b.n("year") as i32,
        (tmdb_id > 0).then_some(tmdb_id),
    );
    if mode == "stream" {
        return json(
            200,
            &map(vec![
                ("ok", true.into()),
                ("ready", true.into()),
                ("torrent_id", (grabbed.torrent_id as i64).into()),
                ("file_id", (grabbed.file_id as i64).into()),
                ("file_name", grabbed.file_name.into()),
                ("core_path", core_path.into()),
            ]),
        );
    }
    let Some(url) = grabbed.download_url else {
        return err(502, "TorBox did not return a download link");
    };
    let new_job = crate::ingest::NewJob {
        url,
        kind: b.s("kind").to_string(),
        title: if b.s("title").is_empty() {
            grabbed.file_name.clone()
        } else {
            b.s("title").to_string()
        },
        year: b.n("year") as i32,
        season: b.n("season") as i32,
        episode: b.n("episode") as i32,
    };
    match app.ingest.add_job(new_job) {
        Ok(job) => json(
            200,
            &map(vec![
                ("ok", true.into()),
                ("ready", true.into()),
                ("torrent_id", (grabbed.torrent_id as i64).into()),
                ("file_id", (grabbed.file_id as i64).into()),
                ("core_path", core_path.into()),
                ("job", job.to_json()),
            ]),
        ),
        Err((s, m)) => err(s, &m),
    }
}

fn torbox_curate(core: &Handle, req: &Request) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return err(503, "TorBox is not configured");
    };
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let title = b.s("title");
    let year = b.n("year") as i32;
    let note = b.s("note");
    let releases = parse_releases_from_json(&b);
    match tb.curate_releases(title, year, note, &releases) {
        Ok(res) => json(200, &res.to_json()),
        Err(e) => err(502, &e),
    }
}

fn parse_releases_from_json(b: &Value) -> Vec<crate::torbox::Release> {
    b.get("releases")
        .map(Value::arr)
        .unwrap_or(&[])
        .iter()
        .filter_map(|r| {
            let hash = r.s("hash").trim().to_ascii_lowercase();
            if hash.is_empty() {
                return None;
            }
            Some(crate::torbox::Release {
                hash,
                title: r.s("title").to_string(),
                filename: r.s("filename").to_string(),
                resolution: r.s("resolution").to_string(),
                hdr: r.s("hdr").to_string(),
                size_text: r.s("size_text").to_string(),
                size_bytes: r.n("size_bytes").max(0.0) as u64,
                seeders: r.n("seeders").max(0.0) as u32,
                source: r.s("source").to_string(),
                cached: r.get("cached").and_then(Value::bool).unwrap_or(false),
            })
        })
        .collect()
}

fn torbox_pick(core: &Handle, req: &Request) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return err(503, "TorBox is not configured");
    };
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let title = b.s("title");
    let year = b.n("year") as i32;
    let pref = b.s("preference");
    let releases = parse_releases_from_json(&b);
    match tb.smart_pick(title, year, pref, &releases) {
        Ok(picks) => json(
            200,
            &map(vec![(
                "picks",
                Value::Arr(picks.iter().map(|p| p.to_json()).collect()),
            )]),
        ),
        Err(e) => err(502, &e),
    }
}

/// The library for the admin page: each film and show as the apps see it, plus whether
/// TMDB matched it (`match`: `ok`, `none` when nothing fitted, `pending` before the first
/// lookup, `off` without a TMDB key), whether that was set by hand, a film's file name
/// (`file`, no folders), and a show's aired episodes that aren't here (`missing`).
fn admin_library(core: &Handle, req: &Request) -> Value {
    let app = core.app();
    let w = watch_for(app, req);
    let c = app.catalog();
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
        let mut v = item_json(&c, &w, &app.thumbs, i, shape);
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
fn library_match(core: &Handle, req: &Request) -> Response {
    let b = match read_json_body(req) {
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
        .map(|i| item_json(&c, &w, &app.thumbs, i, Shape::default()))
        .unwrap_or(Value::Null);
    json(200, &map(vec![("ok", true.into()), ("item", item)]))
}

/// `?q=&kind=movie|show&year=`, or `?id=` for an item's own title and kind: TMDB's
/// candidates.
fn tmdb_search(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    let Some(tmdb) = app.tmdb.as_ref().filter(|t| t.configured()) else {
        return err(503, "TMDB has no key");
    };
    let cat = app.catalog();
    let of = req.query("id").and_then(|id| cat.get(id));
    let kind = match (req.query("kind"), of) {
        (Some("movie"), _) => Kind::Movie,
        (Some("show"), _) => Kind::Show,
        (_, Some(it)) => it.kind,
        _ => Kind::Movie,
    };
    let q = req
        .query("q")
        .filter(|q| !q.trim().is_empty())
        .map(str::to_string)
        .or_else(|| of.map(|it| it.title.clone()))
        .unwrap_or_default();
    let year = req.query("year").and_then(|y| y.parse().ok()).unwrap_or(0);
    if q.trim().is_empty() {
        return err(400, "q is required");
    }
    match tmdb.search(kind, &q, year) {
        Some(results) => json(
            200,
            &map(vec![
                ("kind", kind.name().into()),
                ("query", q.as_str().into()),
                ("results", Value::Arr(results)),
            ]),
        ),
        None => err(502, "TMDB didn't answer; try again"),
    }
}

/// What's streaming now: the device, the title, since when, and how far in.
fn playing(core: &Handle) -> Value {
    let app = core.app();
    let c = app.catalog();
    let devices = app.auth.list_devices();
    let by_rel: std::collections::HashMap<&str, usize> = c
        .items()
        .iter()
        .enumerate()
        .filter(|(_, it)| !it.rel.is_empty())
        .map(|(i, it)| (it.rel.as_str(), i))
        .collect();
    let out: Vec<Value> = core
        .playing()
        .into_iter()
        .map(|p| {
            let mut v = Value::obj();
            match p
                .device
                .as_deref()
                .and_then(|d| devices.iter().find(|x| x.id == d))
            {
                Some(d) => {
                    v.push("device", d.name.as_str());
                    v.push("device_kind", d.kind.as_str());
                }
                None => v.push("device", "This computer"),
            }
            match by_rel.get(p.rel.as_str()).map(|&i| c.item(i)) {
                Some(it) => {
                    v.push("id", it.id.as_str());
                    v.push("type", it.kind.name());
                    v.push("title", it.title.as_str());
                    if it.kind == Kind::Episode {
                        let show = c
                            .get(&it.show_id)
                            .and_then(|s| s.meta.as_ref().map(|m| m.s("title").to_string()))
                            .filter(|t| !t.is_empty())
                            .unwrap_or_else(|| it.show.clone());
                        v.push("show", show);
                        v.push("season", it.season);
                        v.push("episode", it.episode);
                    } else if let Some(t) = it
                        .meta
                        .as_ref()
                        .map(|m| m.s("title"))
                        .filter(|t| !t.is_empty())
                    {
                        v.set("title", t);
                    }
                    if let Some(w) = app.profiles.latest_watch(&it.id) {
                        v.push("pos", w.pos);
                        if w.dur > 0 {
                            v.push("dur", w.dur);
                        }
                    }
                }
                None => v.push("title", p.rel.rsplit('/').next().unwrap_or("")),
            }
            v.push("since", p.since);
            v
        })
        .collect();
    Value::Arr(out)
}

fn library_delete(core: &Handle, req: &Request) -> Response {
    let b = match read_json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = b.s("id");
    let app = core.app();
    let cat = app.catalog();
    match crate::ingest::delete_item(&app.root, &cat, id) {
        Ok(()) => {
            core.prune_cache();
            app.thumbs.remove(id);
            app.markers.remove(id);
            app.refresh(true);
            json(200, &map(vec![("ok", true.into())]))
        }
        Err((s, m)) => err(s, &m),
    }
}

#[cfg(test)]
mod tests {
    use super::{home_only_route, WEB_HTML};

    #[test]
    fn manager_embeds_the_brand_before_pairing() {
        for (name, data) in [
            ("palette", include_str!("../../../brand/palette.json")),
            ("studio", include_str!("../../../brand/studio.svg")),
            ("horizon", include_str!("../../../brand/horizon.svg")),
        ] {
            assert!(WEB_HTML.contains(&format!(r#"id="{name}">{data}</script>"#)));
        }
    }

    #[test]
    fn video_and_claiming_stay_home_only() {
        for p in [
            "/api/v1/stream/abc",
            "/api/v1/sub/abc/0",
            "/api/setup/claim",
        ] {
            assert!(home_only_route(p), "{p}");
        }
        for p in [
            "/",
            "/api/library",
            "/api/jobs",
            "/api/v1/img/w342/x.jpg",
            "/api/system",
        ] {
            assert!(!home_only_route(p), "{p}");
        }
    }
}
