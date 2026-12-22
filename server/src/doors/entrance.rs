//! The entrance: every door there is, who may use it, and which room answers.
//!
//! A door can't be added without saying who may use it, and [`handle`] is the only way to
//! any of them. The apps people have installed rely on these addresses and their answers:
//! `tests/data/doors.txt` holds what each says.

use crate::doors::ask::{json, map, not_found, refuse, Answer, Ask, Refusal};
use crate::doors::auth::{home_addr, home_host, tailnet_addr, Who};
use crate::doors::http::{Request, Response};
use crate::doors::{coming_in, health, managing, torbox, watching, web_page};
use crate::Handle;
use std::net::SocketAddr;
use May::{Admin, Anyone, AnyoneAtHome, Paired, PairedAtHome};

pub struct Door {
    pub method: &'static str,
    /// `{…}` stands for whatever is there ([`Ask::parts`]).
    pub address: &'static str,
    pub who: May,
    opens: fn(&Ask) -> Answer,
}

/// Who may use a door. Everyone must be on the home network; where `--tailnet-admin` lets
/// Tailscale devices in too, the doors marked `AtHome` still stay home.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum May {
    /// No key needed.
    Anyone,
    AnyoneAtHome,
    /// Any paired device.
    Paired,
    PairedAtHome,
    /// A device paired as admin.
    Admin,
}

const fn get(address: &'static str, who: May, opens: fn(&Ask) -> Answer) -> Door {
    Door {
        method: "GET",
        address,
        who,
        opens,
    }
}

const fn post(address: &'static str, who: May, opens: fn(&Ask) -> Answer) -> Door {
    Door {
        method: "POST",
        address,
        who,
        opens,
    }
}

/// The first address that fits is the one, so `/api/pair/approve` stands before
/// `/api/pair/{code}`.
#[rustfmt::skip]
pub const DOORS: &[Door] = &[
    // Finding the server and coming in
    get("/", Anyone, web_page::page),
    get("/index.html", Anyone, web_page::page),
    get("/api/v1/hello", Anyone, coming_in::hello),
    get("/api/v1/prove", Anyone, coming_in::prove),
    get("/api/v1/app", Anyone, coming_in::tv_app_version),
    get("/api/v1/app.apk", Anyone, coming_in::tv_app),
    get("/api/v1/phone-app", Anyone, coming_in::phone_app_version),
    get("/api/v1/phone-app.apk", Anyone, coming_in::phone_app),
    post("/api/v1/pair/start", Anyone, coming_in::pair_start),
    post("/api/v1/pair/poll", Anyone, coming_in::pair_poll),
    get("/api/setup/state", Anyone, coming_in::setup_state),
    post("/api/setup/claim", AnyoneAtHome, coming_in::setup_claim),
    get("/api/v1/me", Paired, coming_in::me),
    get("/api/v1/speedtest", Paired, coming_in::speedtest),
    get("/api/devices", Admin, coming_in::devices),
    post("/api/devices/{id}/revoke", Admin, coming_in::revoke),
    post("/api/pair/approve", Admin, coming_in::pair_approve),
    post("/api/pair/deny", Admin, coming_in::pair_deny),
    get("/api/pair/{code}", Admin, coming_in::pair_waiting),
    get("/api/v1/profiles", Paired, coming_in::profiles),
    post("/api/profiles", Admin, coming_in::profile_add),
    post("/api/profiles/{id}/rename", Admin, coming_in::profile_rename),
    post("/api/profiles/{id}/delete", Admin, coming_in::profile_delete),

    // Watching
    get("/api/v1/home", Paired, watching::home),
    get("/api/v1/movies", Paired, watching::movies),
    get("/api/v1/shows", Paired, watching::shows),
    get("/api/v1/search", Paired, watching::search),
    get("/api/v1/item/{id}", Paired, watching::item),
    get("/api/v1/copies/{id}", Paired, watching::copies),
    post("/api/v1/progress", Paired, watching::progress),
    post("/api/v1/watched", Paired, watching::watched),
    post("/api/v1/diag", Paired, watching::report),
    get("/api/v1/stream/{id}", PairedAtHome, watching::stream),
    get("/api/v1/stream/{id}/{name}", PairedAtHome, watching::stream),
    get("/api/v1/sub/{id}/{n}", PairedAtHome, watching::subtitles),
    get("/api/v1/thumbs/{id}", Paired, watching::scrub_pictures),
    get("/api/v1/img/{size}/{file}", Paired, watching::poster),

    // Looking after the library
    get("/api/library", Admin, managing::library),
    post("/api/library/match", Admin, managing::match_title),
    post("/api/library/delete", Admin, managing::delete_item),
    post("/api/library/rescan", Admin, managing::rescan),
    get("/api/v2/library", Admin, managing::titles),
    get("/api/v2/title/{id}", Admin, managing::title),
    post("/api/v2/titles/forget", Admin, managing::forget_title),
    post("/api/v2/files/remove-local", Admin, managing::delete_copy),
    post("/api/v2/editions/merge", Admin, managing::merge_editions),
    post("/api/v2/editions/split", Admin, managing::split_edition),
    post("/api/v2/editions/default", Admin, managing::default_edition),
    post("/api/tmdb/sync", Admin, managing::tmdb_sync),
    get("/api/tmdb/search", Admin, managing::tmdb_search),
    get("/api/tmdb/details", Admin, managing::tmdb_details),
    post("/api/probe", Admin, managing::check_link),
    get("/api/jobs", Admin, managing::jobs),
    post("/api/jobs", Admin, managing::job_add),
    post("/api/jobs/{id}/{action}", Admin, managing::job_change),
    post("/api/clear", Admin, managing::jobs_clear),

    // TorBox and choosing a release
    get("/api/torbox", Admin, torbox::account),
    get("/api/torbox/discover", Admin, torbox::discover),
    post("/api/torbox/grab", Admin, torbox::grab),
    post("/api/torbox/add", Admin, torbox::add),
    post("/api/torbox/download", Admin, torbox::download),
    post("/api/torbox/delete", Admin, torbox::delete),
    get("/api/releases/prefs", Admin, torbox::prefs),
    post("/api/releases/prefs", Admin, torbox::prefs_save),
    post("/api/releases/interpret", Admin, torbox::interpret),
    post("/api/releases/find", Admin, torbox::find),

    // How it is going
    get("/api/system", Admin, health::system),
    get("/api/tools", Admin, health::tools),
    get("/api/playing", Admin, health::playing),
    get("/api/events", Admin, health::events),
    post("/api/events/clear", Admin, health::events_clear),
    get("/api/v2/cache", Admin, health::cache),
    post("/api/v2/cache/evict", Admin, health::cache_evict),
    get("/api/v2/diag", Admin, health::diagnostics),
    get("/api/v2/telemetry", Admin, health::telemetry),
    get("/api/v2/telemetry/attempts", Admin, health::attempts),
    get("/api/v2/telemetry/viewing", Admin, health::viewing),
    post("/api/v2/telemetry/settings", Admin, health::telemetry_settings),
    post("/api/v2/telemetry/delete", Admin, health::telemetry_delete),
];

fn segments(path: &str) -> std::str::Split<'_, char> {
    path.trim_start_matches('/').split('/')
}

/// Whether `path` is this address, and what stands in its `{…}` places.
fn fits<'a>(address: &str, path: &'a str) -> Option<Vec<&'a str>> {
    let (mut want, mut have) = (segments(address), segments(path));
    let mut parts = Vec::new();
    loop {
        match (want.next(), have.next()) {
            (None, None) => return Some(parts),
            (Some(w), Some(h)) if w.starts_with('{') => parts.push(h),
            (Some(w), Some(h)) if w == h => {}
            _ => return None,
        }
    }
}

/// One request, from the entrance to its answer.
pub fn handle(core: &Handle, local: SocketAddr, req: &Request) -> Response {
    let_in(core, local, req).unwrap_or_else(Response::from)
}

fn let_in(core: &Handle, local: SocketAddr, req: &Request) -> Answer {
    let app = core.app();
    let found = DOORS
        .iter()
        .find_map(|d| Some((d, fits(d.address, &req.path)?)));
    let who = found.as_ref().map(|(d, _)| d.who);

    let stays_home = matches!(who, Some(AnyoneAtHome | PairedAtHome));
    let from_afar = app.tailnet_admin && tailnet_addr(req.peer) && !stays_home;
    if !home_addr(req.peer) && !from_afar {
        let why = "This server is only open to its home network";
        return Ok(Response::text(403, why));
    }
    if !req.header("host").is_none_or(home_host) {
        let why = "Open this server by its address or its name on the home network";
        return Ok(Response::text(421, why));
    }
    if req.method == "POST" {
        not_from_another_site(req)?;
    }
    let who = match who {
        Some(Anyone | AnyoneAtHome) => None,
        _ => match known(core, req) {
            Some(who) => Some(who),
            None => {
                let why = "This device isn't paired with the server.";
                let told = vec![
                    ("ok", false.into()),
                    ("error", "pair".into()),
                    ("message", why.into()),
                ];
                return Ok(json(401, &map(told)));
            }
        },
    };

    let Some((first, parts)) = found else {
        return not_found();
    };
    // Some addresses have a door for looking and one for changing.
    let here = || DOORS.iter().filter(|d| d.address == first.address);
    let method = match &*req.method {
        "HEAD" => "GET",
        m => m,
    };
    let Some(door) = here().find(|d| d.method == method) else {
        let allow: Vec<&str> = here().map(|d| d.method).collect();
        let no = Response::from(Refusal::from((405, "method not allowed")));
        return Ok(no.header("Allow", &allow.join(", ")));
    };
    if door.who == Admin && !who.as_ref().is_some_and(Who::is_admin) {
        return refuse(403, "admin");
    }
    (door.opens)(&Ask {
        core,
        app,
        req,
        local,
        who,
        parts,
    })
}

fn known(core: &Handle, req: &Request) -> Option<Who> {
    let key = req.header("authorization").unwrap_or("");
    let cookie = req.header("cookie").unwrap_or("");
    core.app().auth.check_with_cookie(key, cookie, req.peer)
}

/// Another website open in the same browser must not change anything here: it can't send
/// `application/json` without asking first, and this server never agrees.
fn not_from_another_site(req: &Request) -> Result<(), Refusal> {
    let is = |s: &str, what: &str| s.trim().eq_ignore_ascii_case(what);
    let site = req.header("sec-fetch-site").unwrap_or("");
    if is(site, "cross-site") {
        return refuse(403, "cross-site request refused");
    }
    let sent = req.header("content-type").unwrap_or("");
    if !is(sent.split(';').next().unwrap_or(""), "application/json") {
        return refuse(415, "Content-Type must be application/json");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str) -> Option<(&'static Door, Vec<&str>)> {
        DOORS.iter().find_map(|d| Some((d, fits(d.address, path)?)))
    }

    #[test]
    fn every_door_can_be_reached_and_says_one_thing_about_who() {
        for d in DOORS {
            let (first, _) = at(d.address).unwrap();
            assert_eq!(first.address, d.address, "stands in front of the other");
            assert_eq!(first.who, d.who, "{}", d.address);
            let same = |o: &&Door| (o.method, o.address) == (d.method, d.address);
            assert_eq!(DOORS.iter().filter(same).count(), 1, "{}", d.address);
        }
    }

    #[test]
    fn the_places_in_an_address_are_read_in_order() {
        let (d, parts) = at("/api/v1/sub/abc/0").unwrap();
        assert_eq!(
            (d.address, parts),
            ("/api/v1/sub/{id}/{n}", vec!["abc", "0"])
        );
        assert_eq!(at("/api/pair/approve").unwrap().0.method, "POST");
        assert_eq!(at("/api/pair/ABCDEF").unwrap().1, ["ABCDEF"]);
        assert!(at("/api/v1/hello/").is_none() && at("/api").is_none());
    }

    #[test]
    fn video_and_claiming_stay_home_only() {
        for p in [
            "/api/v1/stream/abc",
            "/api/v1/stream/abc/name.mkv",
            "//api/v1/stream/abc",
            "/api/v1/sub/abc/0",
            "/api/setup/claim",
        ] {
            let who = at(p).unwrap().0.who;
            assert!(matches!(who, AnyoneAtHome | PairedAtHome), "{p}");
        }
        let home = |d: &&Door| matches!(d.who, AnyoneAtHome | PairedAtHome);
        assert_eq!(DOORS.iter().filter(home).count(), 4);
    }
}
