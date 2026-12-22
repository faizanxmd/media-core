//! Opens an address: a file on this disk, or a film at a web link.

use crate::film_file::CacheKey;
use crate::http::Url;
use crate::link::Link;
use crate::streamer::{FilmReader, Streamer, StreamerConfig};
use shared::bytes::{FileSource, HttpOptions, Source, Who};
use shared::error::{Error, Result};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Opens `uri`: `http://…` goes to the network, anything else is a file path.
pub fn open(uri: &str, opts: HttpOptions) -> Result<Source> {
    if uri.starts_with("http://") || uri.starts_with("https://") {
        Ok(from_network(uri, opts)?)
    } else {
        let path = uri.strip_prefix("file://").unwrap_or(uri);
        Ok(Arc::new(FileSource::open(path)?))
    }
}

/// A server that fails outright (busy, restarting, unreachable) is tried again this long
/// before opening fails.
const RETRY_FOR: Duration = Duration::from_secs(8);

/// A file at a link, held in memory as it is read: a house of its own, for one film.
fn from_network(url: &str, http: HttpOptions) -> Result<Arc<FilmReader>> {
    let link = Link::new(Url::parse(url)?, &http);
    let halted = || http.halt.as_ref().is_some_and(|h| h.is_set());
    let since = Instant::now();
    let mut wait = Duration::from_millis(100);
    let (link, size) = loop {
        match link.clone().look(&http) {
            _ if halted() => return Err(Error::Cancelled),
            Err(e) if e.is_transient() && since.elapsed() < RETRY_FOR => {
                wait = (wait * 2).min(Duration::from_millis(1600));
                let until = Instant::now() + wait;
                while Instant::now() < until && !halted() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            r => break r?,
        }
    };
    let streamer = Streamer::new(StreamerConfig::in_memory(http.cache));
    let film = streamer.open_link(CacheKey::new(url, size), link, http)?;
    Ok(film.reader(Who::Watching))
}
