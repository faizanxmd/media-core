//! core-engine: serves a media library to Core Player over `core://`.
//!
//!   core-engine --root <dir> [--listen <addr:port>] [--token <secret>]
//!
//! The token can also come from CORE_ENGINE_TOKEN (keeps it out of the process list).

use core_engine::{Config, Server};
use std::process::exit;

fn usage() -> ! {
    eprintln!("usage: core-engine --root <dir> [--listen <addr:port>] [--token <secret>]");
    exit(2)
}

fn main() {
    let mut root = None;
    let mut listen = format!("127.0.0.1:{}", coreplayer::stream::proto::DEFAULT_PORT);
    let mut token = std::env::var("CORE_ENGINE_TOKEN").ok();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--root" => root = Some(value()),
            "--listen" => listen = value(),
            "--token" => token = Some(value()),
            "-h" | "--help" => usage(),
            _ => usage(),
        }
    }
    let Some(root) = root else { usage() };
    let cfg = Config {
        token,
        ..Config::new(root)
    };
    let server = match Server::bind(&listen, cfg) {
        Ok(s) => s.logging(),
        Err(e) => {
            eprintln!("core-engine: {e}");
            exit(1)
        }
    };
    eprintln!("core-engine: serving on {}", server.local_addr());
    server.run();
}
