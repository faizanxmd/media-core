//! Every film that comes over the network, for everyone in the house at once.
//!
//! A reader only says what it needs and gets it from the Film Store (`film_store`), as if the film
//! were a file on this disk. What isn't there yet it waits for. One Planner (`planner`) decides
//! for all of them what is fetched next and what is dropped; the Fetcher's hands (`fetcher`)
//! bring it; and each film's Journal says what was decided and why.
//!
//! There is one lock, and nothing slow is done while holding it.
//!
//! - `house`: [`Streamer`], which opens, keeps and deletes films.
//! - `open_film`: [`OpenFilm`] and its readers.
//! - `state`: what all the threads share behind the lock.
//! - `think`: the Planner's thread.
//! - `line`: the home line, and how fast things come.

mod house;
mod line;
mod open_film;
mod state;
mod think;

pub use house::Streamer;
pub(crate) use line::WORTH_TELLING;
pub use open_film::{FilmReader, OpenFilm};
pub(crate) use state::{Film, Job, Shared, State};

use std::path::PathBuf;
use std::time::Duration;

/// While something is on its way, the Planner looks at least this often.
const LOOK_EVERY: Duration = Duration::from_millis(250);
/// A download with nothing arriving for this long is quiet: at least, and at most.
const QUIET: (f64, f64) = (1.0, 3.0);
/// The same, at most, while nothing comes at all.
const QUIET_AT_MOST: f64 = 4.0;
/// When nothing at all has come for this long, a film's server counts as silent.
const SILENT: Duration = Duration::from_secs(1);
/// A read that waits says so this often.
const TELL_EVERY: Duration = Duration::from_secs(2);
/// A film the server refused is asked for again after this, if anyone still wants it.
const REFUSED_FOR: Duration = Duration::from_secs(10);
/// A deleted film's last readers are gone after this at most.
const LET_GO: Duration = Duration::from_secs(10);
/// A read this far from the last one is a look elsewhere (an index), not reading on.
const NEARBY: u64 = 8 << 20;

#[derive(Clone, Debug)]
pub struct StreamerConfig {
    /// Where films are kept. None: in memory only.
    pub dir: Option<PathBuf>,
    /// The most the films there may take.
    pub max_bytes: u64,
    /// Never write when the disk would have less than this free.
    pub min_free_bytes: u64,
    /// How much film is held in memory when it can't go to disk.
    pub memory: usize,
    /// How many downloads run at once.
    pub hands: usize,
    /// The most of them for one film.
    pub hands_per_film: usize,
    /// How often one server may be asked for something within a minute.
    pub requests_a_minute: usize,
}

/// Asked more than some 300 times a minute, whatever for, TorBox's servers shut a home out for an
/// hour. (Someone measured it; TorBox doesn't say so.)
const REQUESTS_A_MINUTE: usize = 240;

impl StreamerConfig {
    pub fn new(dir: impl Into<PathBuf>) -> StreamerConfig {
        StreamerConfig {
            dir: Some(dir.into()),
            max_bytes: 32 << 30,
            min_free_bytes: 4 << 30,
            memory: 96 << 20,
            hands: 6,
            // What TorBox asks for.
            hands_per_film: 4,
            requests_a_minute: REQUESTS_A_MINUTE,
        }
    }

    pub fn in_memory(memory: usize) -> StreamerConfig {
        StreamerConfig {
            dir: None,
            max_bytes: 0,
            min_free_bytes: 0,
            memory,
            hands: 4,
            hands_per_film: 4,
            requests_a_minute: REQUESTS_A_MINUTE,
        }
    }
}

/// How much of a film is here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// On disk.
    pub cached_bytes: u64,
    pub total_bytes: u64,
    pub mem_bytes: u64,
    /// The disk failed or is full; films play on from memory.
    pub disk_degraded: bool,
}
