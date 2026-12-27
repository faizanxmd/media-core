//! Media Core's server: runs at home and serves the library to the apps.
//!
//! - [`doors`]: how the apps and the web page come in, and what they may ask.
//! - [`library`]: what there is to watch, where intros and credits are, and what was watched.
//! - [`torbox`]: the TorBox account.
//! - [`choosing`]: the best release of a film to take into it.
//! - [`playing`]: sending a film to a player.
//! - [`saving`]: bringing films into the library folder.
//! - [`pictures`]: scrub pictures.
//! - [`journal`]: what happened, for finding out why.
//! - [`app`]: holds one of each of those, for all of them to use.
//!
//! Bringing films over the network is a package of its own, `streaming`.

/// This build's version: the release's, or the crate's for a local build.
pub const VERSION: &str = match option_env!("CORE_ENGINE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

mod ai;
pub mod app;
pub mod choosing;
mod disk;
pub mod doors;
pub mod ffmpeg;
pub mod hash;
pub mod journal;
pub mod library;
pub mod pictures;
pub mod playing;
mod random;
pub mod refused;
pub mod saving;
mod server;
pub mod system;
pub mod torbox;
mod wake;
mod web;

pub use app::{App, CacheSettings};
pub use doors::auth::same_secret;
pub use playing::connection::features;
pub use playing::films::resolve;
pub use server::{Config, Handle, Playing, Server, Stats};
pub use streaming::Router;

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
