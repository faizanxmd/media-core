//! The TorBox account, whose films are watched like those on this disk.
//!
//! - `account`: what is in it, and the links to its files.
//! - `recognizing`: which film each file is.
//! - `opening`: a film's bytes, through the Film Store.
//! - `taking`: taking a release into the account and the library, and giving one up.
//!
//! Which release to take is worked out in `crate::choosing`.

pub mod account;
mod opening;
pub mod recognizing;
pub mod taking;

pub use account::{Torrent, TorrentFile};
pub use opening::{cache_key, media_of, parse_stream_path, stream_key, Identity};

use crate::ai::Ai;
use crate::choosing::preferences::Store;
use crate::library::tmdb::Tmdb;
use crate::playing::activity::ActivityGate;
use account::Account;
use recognizing::Recognized;
use std::path::Path;
use std::sync::Arc;
use streaming::Streamer;

pub struct TorBox {
    pub account: Arc<Account>,
    recognized: Recognized,
    tmdb: Option<Arc<Tmdb>>,
    ai: Option<Arc<Ai>>,
    /// Whether the AI may be asked.
    preferences: Arc<Store>,
    /// The Film Store.
    store: Option<Streamer>,
    activity: ActivityGate,
}

impl TorBox {
    pub fn new(
        account: Account,
        state: Option<&Path>,
        tmdb: Option<Arc<Tmdb>>,
        ai: Option<Arc<Ai>>,
        preferences: Arc<Store>,
        store: Option<Streamer>,
        activity: ActivityGate,
    ) -> TorBox {
        TorBox {
            account: Arc::new(account),
            recognized: Recognized::load(state.map(|s| s.join("v2/torbox-enrich.json"))),
            tmdb,
            ai,
            preferences,
            store,
            activity,
        }
    }

    /// Then work that nobody waits for stands aside.
    fn someone_watches(&self) -> bool {
        self.activity.should_yield_background()
    }
}
