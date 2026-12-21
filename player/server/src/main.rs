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

use core_engine::discover::Discover;
use core_engine::http::Http;
use core_engine::json::JsonExt;
use core_engine::{Config, Server};
use std::path::PathBuf;
use std::process::exit;

const USAGE: &str = "usage: core-engine --root <library> [--state <dir>] [--devices <file>]
                   [--listen <addr:port>] [--http <addr:port>|off] [--name <name>]
                   [--token <secret>] [--tmdb-key <key>] [--setup-code] [--open] [--tailnet-admin]

  --root, --library  the media library (Movies/, TV Shows/)
  --state            watch.json, devices.json, mediainfo.json, tmdb/
  --devices          paired devices' keys (default: <state>/devices.json)
  --listen           core:// stream address (default 0.0.0.0:8791)
  --http             the apps' API and UDP discovery (default 0.0.0.0:8790; off: none)
  --name             the name the apps list
  --token            a key of its own (or CORE_ENGINE_TOKEN)
  --tmdb-key         TMDB API key or v4 token (or TMDB_KEY, or <state>/tmdb.key)
  --torbox-key       TorBox API key (or TORBOX_KEY, or <state>/torbox.key)
  --deepseek-key     DeepSeek API key (or DEEPSEEK_KEY, or <state>/deepseek.key)
  --aria2-url        aria2c JSON-RPC endpoint (or ARIA2_URL, e.g. http://127.0.0.1:6800/jsonrpc)
  --aria2-secret     aria2c RPC secret (or ARIA2_SECRET)
  --setup-code       generate and print a one-time setup code if unclaimed
  --open             this computer may come in without a key
  --tailnet-admin    Tailscale devices may use the management site (never the video)
  -V, --version      print version and exit
core-engine diag [--http addr:port] [--json | --scenario <attempt>]
                     recent playback attempts, a line each (CORE_ENGINE_TOKEN for a key);
                     --scenario: one attempt as a replay for player/core/tests/data/scenarios

Cloud cache (environment): MEDIA_CORE_CACHE=0 turns it off (TorBox streams straight from
TorBox); MEDIA_CORE_CACHE_DIR (default <state>/v2/cache), MEDIA_CORE_CACHE_MAX_GB (40),
MEDIA_CORE_CACHE_MIN_FREE_GB (20).";

use core_engine::VERSION;

fn usage() -> ! {
    eprintln!("{USAGE}");
    exit(2)
}

/// `core-engine diag [--http addr:port] [--json]`: the playback attempts the engine on this
/// computer knows of, a line each (`CORE_ENGINE_TOKEN` when it needs a key).
fn diag(mut args: impl Iterator<Item = String>) -> ! {
    let mut addr = "127.0.0.1:8790".to_string();
    let mut raw = false;
    let mut scenario = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--http" => addr = args.next().unwrap_or_else(|| usage()),
            "--json" => raw = true,
            "--scenario" => scenario = Some(args.next().unwrap_or_else(|| usage())),
            _ => usage(),
        }
    }
    let token = std::env::var("CORE_ENGINE_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    match core_engine::diag::fetch_local(&addr, token.as_deref()) {
        Ok(v) if scenario.is_some() => {
            let id = scenario.unwrap_or_default();
            match core_engine::diag::scenario(&v, &id) {
                Some(s) => print!("{s}"),
                None => {
                    eprintln!("core-engine diag: no attempt {id} (see core-engine diag)");
                    exit(1)
                }
            }
        }
        Ok(v) if raw => println!("{}", v.to_json()),
        Ok(v) => print!("{}", core_engine::diag::summary(&v)),
        Err(e) => {
            eprintln!("core-engine diag: {e}");
            exit(1)
        }
    }
    exit(0)
}

fn main() {
    let mut root = None;
    let mut cfg_state = None;
    let mut devices = None;
    let mut listen = format!("0.0.0.0:{}", coreplayer::stream::proto::DEFAULT_PORT);
    let mut http = Some("0.0.0.0:8790".to_string());
    let mut name = None;
    let mut token = std::env::var("CORE_ENGINE_TOKEN").ok();
    let mut tmdb_key = std::env::var("TMDB_KEY").ok();
    let mut torbox_key = std::env::var("TORBOX_KEY").ok();
    let mut deepseek_key = std::env::var("DEEPSEEK_KEY").ok();
    let mut aria2_url = std::env::var("ARIA2_URL").ok();
    let mut aria2_secret = std::env::var("ARIA2_SECRET").ok();
    let mut setup_code = false;
    let mut open = false;
    let mut tailnet_admin = false;
    let mut args = std::env::args().skip(1);
    if std::env::args().nth(1).as_deref() == Some("diag") {
        diag(args.skip(1));
    }
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--root" | "--library" => root = Some(value()),
            "--state" => cfg_state = Some(PathBuf::from(value())),
            "--devices" => devices = Some(PathBuf::from(value())),
            "--listen" => listen = value(),
            "--http" => {
                let v = value();
                http = (v != "off").then_some(v);
            }
            "--name" => name = Some(value()),
            "--token" => token = Some(value()),
            "--tmdb-key" => tmdb_key = Some(value()),
            "--torbox-key" => torbox_key = Some(value()),
            "--deepseek-key" => deepseek_key = Some(value()),
            "--aria2-url" => aria2_url = Some(value()),
            "--aria2-secret" => aria2_secret = Some(value()),
            "--setup-code" => setup_code = true,
            "--open" => open = true,
            "--tailnet-admin" => tailnet_admin = true,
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
    let Some(root) = root else { usage() };
    token = token.filter(|t| !t.is_empty());
    if token.is_none() && cfg_state.is_none() && devices.is_none() && !open {
        eprintln!("core-engine: give --state (paired devices), --token or --open");
        exit(2);
    }
    let mut cfg = Config::new(root);
    cfg.token = token;
    cfg.tmdb_key = tmdb_key;
    cfg.torbox_key = torbox_key;
    cfg.deepseek_key = deepseek_key;
    cfg.aria2_url = aria2_url;
    cfg.aria2_secret = aria2_secret;
    cfg.state = cfg_state;
    cfg.devices = devices;
    cfg.open = open;
    cfg.tailnet_admin = tailnet_admin;
    cfg.releases_url = Some(core_engine::system::RELEASES.to_string());
    // A seek or reconnect opens the next stream well within this: background work waits.
    cfg.activity_cooldown = std::time::Duration::from_secs(2);
    cfg.cache = core_engine::CacheSettings::from_env();
    if let Some(n) = name {
        cfg.name = n;
    }
    let server = match Server::bind(&listen, cfg) {
        Ok(s) => s.logging(),
        Err(e) => {
            eprintln!("core-engine: {e}");
            exit(1)
        }
    };
    let core = server.handle();
    if setup_code && !core.app().auth.claimed() {
        match core.app().pairing.generate_setup_code() {
            Ok(code) => eprintln!("core-engine: setup code: {code}"),
            Err(e) => eprintln!("core-engine: setup code: {e}"),
        }
    }
    if core.app().tmdb.as_ref().is_some_and(|t| t.configured()) {
        let bg = core.clone();
        let _ = std::thread::Builder::new()
            .name("core-engine-tmdb".into())
            .spawn(move || loop {
                // At start, then twice a day: shows still airing get their new episodes.
                let n = bg.app().sync_tmdb();
                if n > 0 {
                    eprintln!("core-engine: tmdb synced {n} entries");
                }
                std::thread::sleep(std::time::Duration::from_secs(12 * 3600));
            });
    }
    if core.app().ingest.has_aria2() {
        let bg = core.clone();
        let _ = std::thread::Builder::new()
            .name("core-engine-ingest".into())
            .spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                bg.app().poll_ingest();
            });
    }
    if core.app().state.is_some() {
        let bg = core.clone();
        let _ = std::thread::Builder::new()
            .name("core-engine-thumbs".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(15));
                // Every stream registers with the gate: local and TorBox `core://`, HTTP.
                let busy = bg.app().activity.yield_check();
                loop {
                    if busy() {
                        std::thread::sleep(std::time::Duration::from_secs(20));
                        continue;
                    }
                    let ar_pass = bg.app().detect_aspects(&busy);
                    if ar_pass.done > 0 {
                        eprintln!(
                            "core-engine: updated mediainfo/aspect for {} item(s)",
                            ar_pass.done
                        );
                    }
                    if busy() {
                        continue;
                    }
                    let w = bg.app().warm_cloud_heads(&busy);
                    if w > 0 {
                        eprintln!("core-engine: warmed opening/resume cache for {w} cloud file(s)");
                    }
                    if busy() {
                        continue;
                    }
                    let n = bg.app().generate_thumbs_v2(&busy);
                    if n > 0 {
                        eprintln!("core-engine: generated scrub thumbs for {n} file(s)");
                    }
                    if busy() {
                        continue;
                    }
                    // Intros and credits, a few minutes' work at a time so new films still
                    // get their thumbs soon.
                    let pass = bg
                        .app()
                        .detect_markers(&busy, std::time::Duration::from_secs(600));
                    if pass.done > 0 {
                        eprintln!(
                            "core-engine: looked for intros and credits in {} file(s)",
                            pass.done
                        );
                    }
                    if busy() {
                        continue;
                    }
                    if !pass.more && !ar_pass.more {
                        bg.app().markers.wait(std::time::Duration::from_secs(600));
                    }
                }
            });
    }
    eprintln!(
        "core-engine: core:// on {}, {} items in the library",
        core.addr(),
        core.app().catalog().len()
    );
    let mut _discover = None;
    if let Some(addr) = http {
        let h = match Http::bind(&addr, core.clone()) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("core-engine: {addr}: {e}");
                exit(1)
            }
        };
        let at = h.local_addr();
        eprintln!("core-engine: apps' API on http://{at}");
        let info = {
            let core = core.clone();
            move || core_engine::api::hello(&core, at).to_json()
        };
        // Discovery is a nicety: the server carries on without it.
        match Discover::spawn(at, info) {
            Ok(d) => _discover = Some(d),
            Err(e) => eprintln!("core-engine: discovery on {at}: {e}"),
        }
        h.spawn();
    }
    server.run();
}
