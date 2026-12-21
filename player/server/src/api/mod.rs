//! The HTTP API (`/api/v1/*` for apps, `/api/*` for admin).
//!
//! Every route needs a device key except `open_route`, and every request must come from
//! the home network. Opening an item's page parses its film ahead on the `core://` side, so
//! Play starts on a film already in memory.

mod library;
mod playback;
mod releases;
mod torbox;

use crate::auth::{home_addr, home_host, tailnet_addr, Who};
use crate::http::{Request, Response};
use crate::json::{self, Value};
use crate::library as lib;
use crate::pair::PollResult;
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
    ("POST", "/api/v1/diag"),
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
    ("GET", "/api/tmdb/details"),
    ("GET", "/api/releases/prefs"),
    ("POST", "/api/releases/prefs"),
    ("POST", "/api/releases/interpret"),
    ("POST", "/api/releases/find"),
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
    ("POST", "/api/torbox/grab"),
    ("POST", "/api/torbox/add"),
    ("POST", "/api/torbox/download"),
    ("POST", "/api/torbox/delete"),
    ("GET", "/api/library"),
    ("POST", "/api/library/delete"),
    ("POST", "/api/library/rescan"),
    ("GET", "/api/system"),
    ("GET", "/api/tools"),
    ("GET", "/api/v2/library"),
    ("GET", "/api/v2/title/{id}"),
    ("GET", "/api/v2/cache"),
    ("POST", "/api/v2/cache/evict"),
    ("GET", "/api/v2/diag"),
    ("GET", "/api/v2/telemetry"),
    ("POST", "/api/v2/telemetry/settings"),
    ("POST", "/api/v2/telemetry/delete"),
    ("GET", "/api/v2/telemetry/viewing"),
    ("GET", "/api/v2/telemetry/attempts"),
    ("POST", "/api/v2/editions/merge"),
    ("POST", "/api/v2/editions/split"),
    ("POST", "/api/v2/editions/default"),
    ("POST", "/api/v2/files/remove-local"),
    ("POST", "/api/v2/titles/forget"),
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
    include_str!("../web.html")
        .replace(
            "<!-- palette -->",
            include_str!("../../../../brand/palette.json"),
        )
        .replace(
            "<!-- horizon -->",
            include_str!("../../../../brand/horizon.svg"),
        )
        .replace(
            "<!-- studio -->",
            include_str!("../../../../brand/studio.svg"),
        )
        .replace("<!-- icons -->", &ICONS.to_json())
});

macro_rules! icon_entries {
    ($($name:literal => $path:literal),* $(,)?) => {{
        let mut o = Value::obj();
        $(o.push($name, include_str!(concat!("../../../../brand/icons/contour/", $path)).trim());)*
        o
    }};
}

/// The Contour symbols the manager draws, embedded so the page needs no other request.
static ICONS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    icon_entries!(
        "add" => "20/add.svg", "adjust" => "20/adjust.svg", "back" => "20/back.svg",
        "close" => "20/close.svg", "computer" => "20/computer.svg", "download" => "20/download.svg",
        "downloaded" => "20/downloaded.svg", "info" => "20/info.svg", "link" => "20/link.svg",
        "pause" => "20/pause.svg", "phone" => "20/phone.svg", "play" => "20/play.svg",
        "refresh" => "20/refresh.svg", "search" => "20/search.svg", "server" => "20/server.svg",
        "storage" => "20/storage.svg", "tv" => "20/tv.svg", "watched" => "20/watched.svg",
        "q-sd" => "quality/sd.svg", "q-hd" => "quality/hd.svg", "q-fhd" => "quality/fhd.svg",
        "q-qhd" => "quality/qhd.svg", "q-4k" => "quality/4k.svg", "q-8k" => "quality/8k.svg",
        "m-dv" => "quality/dolby-vision.svg", "m-atmos" => "quality/dolby-atmos.svg",
        "m-truehd" => "quality/dolby-truehd.svg", "m-ddp" => "quality/dolby-ddp.svg",
        "m-dtshdma" => "quality/dts-hd-ma.svg", "m-dts" => "quality/dts.svg",
        "m-hdr10p" => "quality/hdr10plus.svg", "m-hdr10" => "quality/hdr10.svg",
        "m-bluray" => "quality/bluray.svg", "m-imax" => "quality/imax.svg",
    )
});

pub(super) fn json(status: u16, v: &Value) -> Response {
    let mut body = v.to_json().into_bytes();
    body.push(b'\n');
    Response::new(status, "application/json", body).header("Cache-Control", "no-store")
}

pub(super) fn ok() -> Response {
    json(200, &crate::jobj! { "ok" => true })
}

pub(super) fn err(status: u16, msg: &str) -> Response {
    json(status, &crate::jobj! { "error" => msg, "ok" => false })
}

pub(super) fn not_found() -> Response {
    Response::text(404, "404 page not found")
}

pub(super) fn library_err(e: &lib::Error) -> Response {
    match e {
        lib::Error::NotFound(_) => err(404, &e.to_string()),
        lib::Error::Invalid(_) => err(400, &e.to_string()),
        _ => err(500, &e.to_string()),
    }
}

pub(super) fn json_body(req: &Request) -> Result<Value, Response> {
    let s = std::str::from_utf8(&req.body).map_err(|_| err(400, "bad JSON: not UTF-8"))?;
    match json::parse(s) {
        Ok(v @ Value::Obj(_)) => Ok(v),
        Ok(_) => Err(err(400, "bad JSON: expected an object")),
        Err(e) => Err(err(400, &format!("bad JSON: {e}"))),
    }
}

pub(super) fn selected_profile(req: &Request) -> Option<&str> {
    req.header("x-media-core-profile")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| req.query("profile").filter(|s| !s.trim().is_empty()))
}

pub(super) fn inside_root(root: &std::path::Path, file: &std::path::Path) -> bool {
    let (Ok(r), Ok(f)) = (root.canonicalize(), file.canonicalize()) else {
        return false;
    };
    f.starts_with(&r)
}

/// A request from a viewer's app, not the web manager: a device key, with no manager
/// session cookie and none of the headers a browser adds to its own fetches.
fn from_viewer_app(req: &Request, who: Option<&Who>) -> bool {
    matches!(who, Some(Who::Device(_)))
        && crate::auth::session_cookie(req.header("cookie").unwrap_or("")).is_none()
        && req.header("sec-fetch-site").is_none()
        && req.header("sec-fetch-mode").is_none()
}

/// This machine's home-network address the way out goes (no packet is sent to find it).
fn lan_ip(local: SocketAddr) -> Option<IpAddr> {
    let ip = local.ip();
    if !ip.is_unspecified() && !ip.is_loopback() {
        return Some(ip);
    }
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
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
    crate::jobj! {
        "api" => 1i32,
        "core_port" => core.addr().port(),
        "lan" => lan,
        "name" => core.app().name.as_str(),
        "pair" => core.app().auth.required(),
        "version" => crate::VERSION,
    }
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
    // CSRF guard on all mutations: reject cross-site fetches and require `application/json`.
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
                    &crate::jobj! {
                        "error" => "pair",
                        "message" => "This device isn't paired with the server.",
                        "ok" => false,
                    },
                );
            }
        }
    };
    let method = if req.method == "HEAD" {
        "GET"
    } else {
        &req.method
    };
    let parts: Vec<&str> = req.path.trim_start_matches('/').split('/').collect();
    macro_rules! only {
        ($m:expr) => {
            if method != $m {
                return err(405, "method not allowed").header("Allow", $m);
            }
        };
    }
    macro_rules! admin {
        () => {
            if !who.as_ref().is_some_and(Who::is_admin) {
                return err(403, "admin");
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
                Ok(mac) => json(200, &crate::jobj! { "mac" => mac }),
                Err((s, m)) => err(s, m),
            }
        }
        ["api", "v1", "speedtest"] => {
            only!("GET");
            playback::speedtest(req)
        }
        ["api", "v1", "app"] => {
            only!("GET");
            playback::app_file(app, req, "media-core.json", "application/json")
        }
        ["api", "v1", "app.apk"] => {
            only!("GET");
            playback::app_file(
                app,
                req,
                "media-core.apk",
                "application/vnd.android.package-archive",
            )
        }
        ["api", "v1", "phone-app"] => {
            only!("GET");
            playback::app_file(app, req, "media-core-phone.json", "application/json")
        }
        ["api", "v1", "phone-app.apk"] => {
            only!("GET");
            playback::app_file(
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
            admin!();
            let devs: Vec<Value> = app
                .auth
                .list_devices()
                .iter()
                .map(|d| d.to_public_json())
                .collect();
            let waiting: Vec<Value> = app.pairing.waiting().iter().map(|p| p.to_json()).collect();
            json(
                200,
                &crate::jobj! { "devices" => devs, "waiting" => waiting },
            )
        }
        ["api", "pair", "approve"] => {
            only!("POST");
            admin!();
            pair_approve(core, req)
        }
        ["api", "pair", "deny"] => {
            only!("POST");
            admin!();
            pair_deny(core, req)
        }
        ["api", "pair", code] => {
            only!("GET");
            admin!();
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
            admin!();
            match app.auth.revoke_device(id) {
                Ok(true) => {
                    core.disconnect_device(id);
                    ok()
                }
                Ok(false) => err(404, "device not found"),
                Err(e) => err(400, &e.to_string()),
            }
        }
        ["api", "tmdb", "sync"] => {
            only!("POST");
            admin!();
            json(
                200,
                &crate::jobj! { "ok" => true, "updated" => app.sync_tmdb() as i64 },
            )
        }
        ["api", "probe"] => {
            only!("POST");
            admin!();
            let b = match json_body(req) {
                Ok(v) => v,
                Err(r) => return r,
            };
            match crate::probe::probe(b.s("url")) {
                Ok(v) => json(200, &v),
                Err((s, m)) => err(s, &m),
            }
        }
        ["api", "jobs"] => {
            admin!();
            match method {
                "GET" => {
                    if let Some(e) = app.ingest.load_error() {
                        return err(503, e);
                    }
                    let jobs: Vec<Value> = app.ingest.list().iter().map(|j| j.to_json()).collect();
                    json(200, &crate::jobj! { "jobs" => jobs })
                }
                "POST" => torbox::jobs_add(core, req),
                _ => err(405, "method not allowed").header("Allow", "GET, POST"),
            }
        }
        ["api", "jobs", id, action] => {
            only!("POST");
            admin!();
            let done = if action == "retry" {
                torbox::retry_job(core, id)
            } else {
                app.ingest.action(id, action)
            };
            match done {
                Ok(job) => json(200, &crate::jobj! { "job" => job.to_json(), "ok" => true }),
                Err((s, m)) => err(s, &m),
            }
        }
        ["api", "clear"] => {
            only!("POST");
            admin!();
            match app.ingest.clear_finished() {
                Ok(n) => json(200, &crate::jobj! { "cleared" => n as i64, "ok" => true }),
                Err((s, m)) => err(s, &m),
            }
        }
        ["api", "torbox"] => {
            only!("GET");
            admin!();
            torbox::torbox_list(core)
        }
        ["api", "torbox", "discover"] => {
            only!("GET");
            admin!();
            torbox::torbox_discover(core, req)
        }
        ["api", "tmdb", "details"] => {
            only!("GET");
            admin!();
            releases::tmdb_details(core, req)
        }
        ["api", "releases", "prefs"] => {
            admin!();
            match method {
                "GET" => json(200, &releases::release_prefs_json(app, req.query("key"))),
                "POST" => releases::release_prefs_save(core, req),
                _ => err(405, "method not allowed").header("Allow", "GET, POST"),
            }
        }
        ["api", "releases", "interpret"] => {
            only!("POST");
            admin!();
            releases::releases_interpret(core, req)
        }
        ["api", "releases", "find"] => {
            only!("POST");
            admin!();
            releases::releases_find(core, req)
        }
        ["api", "v2", "files", "remove-local"] => {
            only!("POST");
            admin!();
            library::remove_local_copy(core, req)
        }
        ["api", "v2", "titles", "forget"] => {
            only!("POST");
            admin!();
            library::forget_title(core, req)
        }
        ["api", "torbox", "grab"] => {
            only!("POST");
            admin!();
            torbox::torbox_grab(core, req)
        }
        ["api", "torbox", "add"] => {
            only!("POST");
            admin!();
            torbox::torbox_add(core, req)
        }
        ["api", "torbox", "download"] => {
            only!("POST");
            admin!();
            torbox::torbox_download(core, req)
        }
        ["api", "torbox", "delete"] => {
            only!("POST");
            admin!();
            torbox::torbox_delete(core, req)
        }
        ["api", "library"] => {
            only!("GET");
            admin!();
            json(200, &library::admin_library(core, req))
        }
        ["api", "library", "match"] => {
            only!("POST");
            admin!();
            library::library_match(core, req)
        }
        ["api", "tmdb", "search"] => {
            only!("GET");
            admin!();
            releases::tmdb_search(core, req)
        }
        ["api", "playing"] => {
            only!("GET");
            admin!();
            json(200, &crate::jobj! { "playing" => playback::playing(core) })
        }
        ["api", "events"] => {
            only!("GET");
            admin!();
            let evs: Vec<Value> = app.events.list().iter().map(|e| e.to_json()).collect();
            json(200, &crate::jobj! { "events" => evs })
        }
        ["api", "events", "clear"] => {
            only!("POST");
            admin!();
            app.events.clear();
            ok()
        }
        ["api", "library", "delete"] => {
            only!("POST");
            admin!();
            library::library_delete(core, req)
        }
        ["api", "library", "rescan"] => {
            only!("POST");
            admin!();
            core.prune_cache();
            app.refresh(true);
            json(
                200,
                &crate::jobj! { "items" => app.catalog().len() as i64, "ok" => true },
            )
        }
        ["api", "system"] => {
            only!("GET");
            admin!();
            system_info(core)
        }
        ["api", "tools"] => {
            only!("GET");
            admin!();
            tools_info()
        }
        ["api", "profiles"] => {
            only!("POST");
            admin!();
            let b = match json_body(req) {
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
            admin!();
            let b = match json_body(req) {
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
            admin!();
            profile_delete(app, id)
        }
        ["api", "v1", "me"] => {
            only!("GET");
            json(200, &who.unwrap_or(Who::Local).to_json())
        }
        ["api", "v1", "profiles"] => {
            only!("GET");
            let list: Vec<Value> = app.profiles.list().iter().map(|p| p.to_json()).collect();
            json(200, &crate::jobj! { "profiles" => list })
        }
        ["api", "v1", "home"]
        | ["api", "v1", "movies"]
        | ["api", "v1", "shows"]
        | ["api", "v1", "search"] => {
            only!("GET");
            app.catalog();
            app.sync_torbox_if_due();
            let r = library::listing(app, req, parts[2]).unwrap_or_else(|e| library_err(&e));
            if parts[2] == "search" && r.status == 200 && from_viewer_app(req, who.as_ref()) {
                if let Some(p) = app.profile_id(selected_profile(req)) {
                    let found = match &r.body {
                        crate::http::Body::Bytes(b) => std::str::from_utf8(b)
                            .ok()
                            .and_then(|s| json::parse(s.trim()).ok())
                            .is_some_and(|v| {
                                !v.get("items")
                                    .map(Value::arr)
                                    .unwrap_or_default()
                                    .is_empty()
                            }),
                        _ => false,
                    };
                    app.telemetry.browse(&p, "search", "", found);
                }
            }
            r
        }
        ["api", "v1", "item", id] => {
            only!("GET");
            let r = library::item(core, req, id);
            if r.status == 200 && from_viewer_app(req, who.as_ref()) {
                if let Some(p) = app.profile_id(selected_profile(req)) {
                    app.telemetry.browse(&p, "page", id, true);
                }
            }
            r
        }
        ["api", "v1", "progress"] => {
            only!("POST");
            library::progress(core, req)
        }
        ["api", "v1", "watched"] => {
            only!("POST");
            library::watched(core, req)
        }
        ["api", "v1", "diag"] => {
            only!("POST");
            playback::diag_report(app, req, who.as_ref())
        }
        ["api", "v1", "thumbs", id] => {
            only!("GET");
            library::thumbs(app, req, id)
        }
        ["api", "v1", "sub", id, n] => {
            only!("GET");
            library::sub(app, req, id, n)
        }
        ["api", "v1", "stream", id] | ["api", "v1", "stream", id, _] => {
            only!("GET");
            playback::handle_stream(core, req, id, who.as_ref())
        }
        ["api", "v1", "img", size, file] => {
            only!("GET");
            library::img(app, req, size, file)
        }
        ["api", "v2", "library"] => {
            only!("GET");
            admin!();
            let profile = app.profile_id(selected_profile(req));
            match app.library.library_v2_json(profile.as_deref()) {
                Ok(list) => json(200, &crate::jobj! { "titles" => list }),
                Err(e) => err(500, &e.to_string()),
            }
        }
        ["api", "v2", "title", id] => {
            only!("GET");
            admin!();
            let profile = app.profile_id(selected_profile(req));
            match app.title_v2_json(id, profile.as_deref()) {
                Ok(v) => json(200, &crate::jobj! { "title" => v }),
                Err(e) => library_err(&e),
            }
        }
        ["api", "v2", "cache"] => {
            only!("GET");
            admin!();
            json(200, &playback::cache_status(app))
        }
        ["api", "v2", "cache", "evict"] => {
            only!("POST");
            admin!();
            playback::evict_file_cache(app, req)
        }
        ["api", "v2", "diag"] => {
            only!("GET");
            admin!();
            playback::diag_list(app)
        }
        ["api", "v2", "telemetry"] => {
            only!("GET");
            admin!();
            playback::telemetry_health(app)
        }
        ["api", "v2", "telemetry", "attempts"] => {
            only!("GET");
            admin!();
            playback::telemetry_attempts(app, req)
        }
        ["api", "v2", "telemetry", "settings"] => {
            only!("POST");
            admin!();
            playback::telemetry_settings(app, req)
        }
        ["api", "v2", "telemetry", "delete"] => {
            only!("POST");
            admin!();
            playback::telemetry_delete(app, req)
        }
        ["api", "v2", "telemetry", "viewing"] => {
            only!("GET");
            admin!();
            playback::telemetry_viewing(app, req)
        }
        ["api", "v2", "editions", "merge"] => {
            only!("POST");
            admin!();
            library::editions(app, req, "merge")
        }
        ["api", "v2", "editions", "split"] => {
            only!("POST");
            admin!();
            library::editions(app, req, "split")
        }
        ["api", "v2", "editions", "default"] => {
            only!("POST");
            admin!();
            library::editions(app, req, "default")
        }
        _ => not_found(),
    }
}

fn system_info(core: &Handle) -> Response {
    let app = core.app();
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
        &crate::jobj! {
            "aria2_ok" => app.ingest.aria2_ok(),
            "bytes_out" => st.bytes_out as i64,
            "cached_films" => core.cached_films() as i64,
            "connections" => core.open_connections() as i64,
            "core_port" => core.addr().port(),
            "deepseek_ok" => app.torbox.as_ref().is_some_and(|t| t.has_deepseek()),
            "items" => c.len() as i64,
            "jobs_active" => app.ingest.active_count() as i64,
            "library_bytes" => size,
            "library_storage_ok" => !app.storage_failed(),
            "machine" => crate::system::machine(&app.root, &app.cpu),
            "movies" => c.movies.len() as i64,
            "name" => app.name.as_str(),
            "playing" => core.playing().len() as i64,
            "problems" => app.events.list().len() as i64,
            "shows" => c.shows.len() as i64,
            "tmdb_ok" => app.tmdb.as_ref().is_some_and(|t| t.configured()),
            "torbox_ok" => app.torbox.is_some(),
            "update" => update,
            "uptime" => app.started.elapsed().as_secs() as i64,
            "version" => crate::VERSION,
        },
    )
}

fn tools_info() -> Response {
    let tool = |id: &str, feature: &str| {
        crate::jobj! {
            "feature" => feature,
            "id" => id,
            "installed" => crate::aria2::tool_installed(id),
        }
    };
    json(
        200,
        &crate::jobj! {
            "tools" => vec![
                tool("aria2c", "Downloading HTTP links and torrents"),
                tool("7z", "Unpacking zip, rar and 7z archives"),
                tool("ffmpeg", "In-flight audio decoding (TrueHD / DTS-HD MA → PCM)"),
            ],
        },
    )
}

fn profile_delete(app: &crate::app::App, id: &str) -> Response {
    match app.profiles.delete(id) {
        Ok(()) => {
            let stop = crate::jobj! { "profile" => id, "viewing" => false };
            let done = app
                .telemetry
                .update(&stop)
                .map(drop)
                .and_then(|()| app.telemetry.delete(false, true, Some(id)));
            match done {
                Ok(()) => ok(),
                Err(e) => err(
                    500,
                    &format!("profile deleted, but not its viewing history: {e}"),
                ),
            }
        }
        Err((s, e)) => err(s, &e),
    }
}

fn session_cookie_header(tok: &str) -> String {
    format!("mc_session={tok}; HttpOnly; SameSite=Strict; Path=/; Max-Age=31536000")
}

fn pair_start(core: &Handle, req: &Request) -> Response {
    let b = match json_body(req) {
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
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let app = core.app();
    match app.pairing.poll(b.s("poll"), &app.auth) {
        Ok(PollResult::Pending) => json(200, &crate::jobj! { "state" => "pending" }),
        Ok(PollResult::Denied) => json(200, &crate::jobj! { "state" => "denied" }),
        Ok(PollResult::Expired) => json(404, &crate::jobj! { "state" => "expired" }),
        Ok(PollResult::Approved {
            token,
            role,
            name,
            kind,
        }) => {
            let mut body = crate::jobj! { "name" => name, "role" => role, "state" => "approved" };
            if kind == "web" {
                json(200, &body).header("Set-Cookie", &session_cookie_header(&token))
            } else {
                body.push("token", token);
                json(200, &body)
            }
        }
        Err((s, m)) => err(s, &m),
    }
}

fn pair_approve(core: &Handle, req: &Request) -> Response {
    let b = match json_body(req) {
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
            &crate::jobj! { "device" => pp.to_json(), "ok" => true },
        ),
        Err(m) => err(404, m),
    }
}

fn pair_deny(core: &Handle, req: &Request) -> Response {
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if core.app().pairing.deny(b.s("code")) {
        ok()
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
    let mut out = crate::jobj! { "claimed" => app.auth.claimed(), "name" => app.name.as_str() };
    if locked > 0 {
        out.push("locked_s", locked);
    }
    json(200, &out)
}

fn setup_claim(core: &Handle, req: &Request) -> Response {
    let b = match json_body(req) {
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

#[cfg(test)]
mod tests {
    use super::{home_only_route, WEB_HTML};

    #[test]
    fn manager_embeds_the_brand_before_pairing() {
        for (name, data) in [
            ("palette", include_str!("../../../../brand/palette.json")),
            ("studio", include_str!("../../../../brand/studio.svg")),
            ("horizon", include_str!("../../../../brand/horizon.svg")),
        ] {
            assert!(WEB_HTML.contains(&format!(r#"id="{name}">{data}</script>"#)));
        }
    }

    #[test]
    fn manager_embeds_its_icons() {
        assert!(
            WEB_HTML.contains(r#"<script type="application/json" id="icons">{"add":"\u003csvg"#)
        );
        assert!(!WEB_HTML.contains("<!-- icons -->"));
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
