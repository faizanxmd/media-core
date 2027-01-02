//! core-engine: Media Core's player server. One process serves the library to Core Player
//! over `core://` and to the apps over HTTP (`/api/v1`), and answers UDP discovery.
//!
//!   core-engine --root <library> [--state <dir>] [--devices <file>]
//!               [--listen <addr:port>] [--http <addr:port>|off] [--name <name>]
//!               [--token <secret>] [--open]
//!
//! A key is needed from every device: one from `devices.json` (in the state folder unless
//! `--devices` says where), or the `--token` secret (also from CORE_ENGINE_TOKEN, which keeps
//! it out of the process list). `--open` lets this computer in without one. With none of
//! these, the server refuses to start.

use server::app::App;
use server::doors::discovery::Discover;
use server::doors::http::Http;
use server::journal::telling;
use server::pictures::worker::make_missing;
use server::{Config, Handle, Server, VERSION};
use std::process::exit;
use std::thread::sleep;
use std::time::Duration;

const USAGE: &str = "usage: core-engine --root <library> [--state <dir>] [--devices <file>]
                   [--listen <addr:port>] [--http <addr:port>|off] [--name <name>]
                   [--token <secret>] [--tmdb-key <key>] [--setup-code] [--open] [--tailnet-admin]

  --root, --library  the media library (Movies/, TV Shows/)
  --state            v2/library.db, v2/journal.db, devices.json, tmdb/img/
  --devices          paired devices' keys (default: <state>/devices.json)
  --listen           core:// stream address (default 0.0.0.0:8791)
  --http             the apps' API and UDP discovery (default 0.0.0.0:8790; off: none)
  --name             the name the apps list
  --token            a key of its own (or CORE_ENGINE_TOKEN)
  --tmdb-key         TMDB API key or v4 token (or TMDB_KEY, or <state>/tmdb.key)
  --torbox-key       TorBox API key (or TORBOX_KEY, or <state>/torbox.key)
  --deepseek-key     DeepSeek API key (or DEEPSEEK_KEY, or <state>/deepseek.key)
  --setup-code       generate and print a one-time setup code if unclaimed
  --open             this computer may come in without a key
  --tailnet-admin    Tailscale devices may use the management site (never the video)
  -V, --version      print version and exit
core-engine diag [--http addr:port] [--json | --scenario <attempt> | --crashes]
                     recent playback attempts, a line each (CORE_ENGINE_TOKEN for a key);
                     --scenario: one attempt as a replay for player/playback/tests/scenarios

Cloud cache (environment): MEDIA_CORE_CACHE=0 turns it off (TorBox streams straight from
TorBox); MEDIA_CORE_CACHE_DIR (default <state>/v2/cache), MEDIA_CORE_CACHE_MAX_GB (40),
MEDIA_CORE_CACHE_MIN_FREE_GB (20).";

fn usage() -> ! {
    eprintln!("{USAGE}");
    exit(2)
}

/// `core-engine diag [--http addr:port] [--json]`: the playback attempts the server on this
/// computer knows of, a line each, or with `--crashes` the apps' crashes (`CORE_ENGINE_TOKEN` when it needs a key).
fn diag(mut args: impl Iterator<Item = String>) -> ! {
    let mut addr = "127.0.0.1:8790".to_string();
    let mut raw = false;
    let mut scenario = None;
    let mut crashes = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--http" => addr = args.next().unwrap_or_else(|| usage()),
            "--json" => raw = true,
            "--crashes" => crashes = true,
            "--scenario" => scenario = Some(args.next().unwrap_or_else(|| usage())),
            _ => usage(),
        }
    }
    let token = std::env::var("CORE_ENGINE_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    let what = if crashes { "crashes" } else { "plays" };
    match telling::ask_server(&addr, token.as_deref(), what) {
        Ok(v) if scenario.is_some() => {
            let id = scenario.unwrap_or_default();
            match telling::scenario(&v, &id) {
                Some(s) => print!("{s}"),
                None => {
                    eprintln!("core-engine diag: no attempt {id} (see core-engine diag)");
                    exit(1)
                }
            }
        }
        Ok(v) if crashes && !raw => print!("{}", telling::crashes(&v)),
        Ok(v) if raw => println!("{}", v.to_json()),
        Ok(v) => print!("{}", telling::summary(&v)),
        Err(e) => {
            eprintln!("core-engine diag: {e}");
            exit(1)
        }
    }
    exit(0)
}

/// What the command line asks for.
struct Asked {
    cfg: Config,
    listen: String,
    /// None: no HTTP and no discovery.
    http: Option<String>,
    setup_code: bool,
}

fn read_args(mut args: impl Iterator<Item = String>) -> Asked {
    let env = |name| std::env::var(name).ok();
    let mut root = None;
    let mut listen = format!("0.0.0.0:{}", shared::protocol::DEFAULT_PORT);
    let mut http = Some("0.0.0.0:8790".to_string());
    let mut setup_code = false;
    let mut cfg = Config::new("");
    cfg.token = env("CORE_ENGINE_TOKEN");
    cfg.tmdb_key = env("TMDB_KEY");
    cfg.torbox_key = env("TORBOX_KEY");
    cfg.deepseek_key = env("DEEPSEEK_KEY");
    cfg.releases_url = Some(server::system::RELEASES.to_string());
    // A seek or reconnect opens the next stream well within this: background work waits.
    cfg.activity_cooldown = Duration::from_secs(2);
    cfg.cache = server::CacheSettings::from_env();
    cfg.router = server::Router::Find;
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--root" | "--library" => root = Some(value()),
            "--state" => cfg.state = Some(value().into()),
            "--devices" => cfg.devices = Some(value().into()),
            "--listen" => listen = value(),
            "--http" => http = Some(value()).filter(|v| v != "off"),
            "--name" => cfg.name = value(),
            "--token" => cfg.token = Some(value()),
            "--tmdb-key" => cfg.tmdb_key = Some(value()),
            "--torbox-key" => cfg.torbox_key = Some(value()),
            "--deepseek-key" => cfg.deepseek_key = Some(value()),
            "--setup-code" => setup_code = true,
            "--open" => cfg.open = true,
            "--tailnet-admin" => cfg.tailnet_admin = true,
            "-V" | "--version" => {
                println!("core-engine {VERSION}");
                exit(0)
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                exit(0)
            }
            _ => usage(),
        }
    }
    cfg.root = root.unwrap_or_else(|| usage()).into();
    cfg.token = cfg.token.filter(|t| !t.is_empty());
    if cfg.token.is_none() && cfg.state.is_none() && cfg.devices.is_none() && !cfg.open {
        eprintln!("core-engine: give --state (paired devices), --token or --open");
        exit(2);
    }
    Asked {
        cfg,
        listen,
        http,
        setup_code,
    }
}

fn main() {
    let mut args = std::env::args().skip(1).peekable();
    if args.next_if(|a| a == "diag").is_some() {
        diag(args);
    }
    let asked = read_args(args);
    let server = match Server::bind(&asked.listen, asked.cfg) {
        Ok(s) => s.logging(),
        Err(e) => {
            eprintln!("core-engine: {e}");
            exit(1)
        }
    };
    let core = server.handle();
    let app = core.app();
    if asked.setup_code && !app.auth.claimed() {
        match app.pairing.generate_setup_code() {
            Ok(code) => eprintln!("core-engine: setup code: {code}"),
            Err(e) => eprintln!("core-engine: setup code: {e}"),
        }
    }
    let in_background = |name: &str, work: fn(&App)| {
        let app = app.clone();
        let thread = std::thread::Builder::new().name(name.into());
        let _ = thread.spawn(move || work(&app));
    };
    if app.tmdb.is_some() {
        in_background("core-engine-tmdb", look_up_titles);
    }
    if app.jobs.can_save() {
        in_background("core-engine-ingest", carry_on_saving);
    }
    if app.state.is_some() {
        in_background("core-engine-thumbs", look_into_films);
    }
    eprintln!(
        "core-engine: core:// on {}, {} items in the library",
        core.addr(),
        app.library_items()
    );
    let _discover = asked.http.and_then(|addr| open_http(&addr, &core));
    server.run();
}

/// At start, then twice a day: shows still airing get their new episodes. A season that comes
/// into the library is looked up at once, and again ever later while TMDB doesn't answer.
fn look_up_titles(app: &App) {
    const TWICE_A_DAY: Duration = Duration::from_secs(12 * 3600);
    const SOON: Duration = Duration::from_secs(60);
    let mut again = SOON;
    loop {
        let n = app.sync_tmdb();
        if n > 0 {
            eprintln!("core-engine: tmdb synced {n} entries");
        }
        let unknown = app.seasons_unknown();
        let wait = if unknown { again } else { TWICE_A_DAY };
        again = (again * 2).min(TWICE_A_DAY);
        if app.titles_wanted.wait(wait) || !unknown {
            again = SOON;
        }
    }
}

fn carry_on_saving(app: &App) {
    loop {
        sleep(Duration::from_secs(1));
        app.carry_on_saving();
    }
}

/// Picture details, scrub pictures, intros and credits, while nobody watches.
fn look_into_films(app: &App) {
    sleep(Duration::from_secs(15));
    let busy = app.activity.yield_check();
    loop {
        let details = app.detect_aspects(&busy);
        if details.done > 0 {
            let n = details.done;
            eprintln!("core-engine: updated mediainfo/aspect for {n} item(s)");
        }
        let shapes = app.measure_torbox_shapes(&busy);
        if shapes.done > 0 {
            let n = shapes.done;
            eprintln!("core-engine: measured the picture of {n} TorBox film(s)");
        }
        // The film being watched gets its pictures; the rest wait until later.
        let n = make_missing(app, &|| false);
        if n > 0 {
            eprintln!("core-engine: generated scrub thumbs for {n} file(s)");
        }
        if busy() {
            sleep(Duration::from_secs(5));
            continue;
        }
        // A few minutes' work at a time, so new films still get their pictures soon.
        let markers = app.detect_markers(&busy, Duration::from_secs(600));
        if markers.done > 0 {
            let n = markers.done;
            eprintln!("core-engine: looked for intros and credits in {n} file(s)");
        }
        if !markers.more && !details.more && !shapes.more {
            // Until there is something new, or someone starts a film.
            for _ in 0..200 {
                if busy() || app.markers.wait(Duration::from_secs(3)) {
                    break;
                }
            }
        }
    }
}

/// The apps' API, and answering apps that look for a server. Without the second the server
/// carries on.
fn open_http(addr: &str, core: &Handle) -> Option<Discover> {
    let http = match Http::bind(addr, core.clone()) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("core-engine: {addr}: {e}");
            exit(1)
        }
    };
    let at = http.local_addr();
    eprintln!("core-engine: apps' API on http://{at}");
    let info = {
        let core = core.clone();
        move || server::doors::hello::about(&core, at).to_json()
    };
    let discover =
        Discover::spawn(at, info).inspect_err(|e| eprintln!("core-engine: discovery on {at}: {e}"));
    http.spawn();
    discover.ok()
}
