//! How a film is reached over the network: its link, what goes with every request, and how to
//! stop it all at once.

use super::http::{abort, Kept, Reply, Request, Url};
use super::ByteSource;
use crate::error::{Error, Result};
use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

/// Gets a fresh link to the same file when the one in use is refused (it expired).
#[derive(Clone)]
pub struct Renew(pub Arc<dyn Fn() -> Result<String> + Send + Sync>);

impl std::fmt::Debug for Renew {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Renew")
    }
}

#[derive(Clone, Debug)]
pub struct HttpOptions {
    /// Sent with every request (the device key: `Authorization: Bearer …`).
    pub headers: Vec<(String, String)>,
    /// Bytes of a film kept in memory when it has no place on disk.
    pub cache: usize,
    /// Packets a `core://` connection holds ahead of the player, in bytes.
    pub read_ahead: usize,
    pub connect_timeout: Duration,
    /// How long a read waits with no data arriving before failing with a (transient) error.
    /// A slow server that keeps sending is waited for.
    pub read_timeout: Duration,
    /// Stops every source opened with these options at once (the player closing).
    pub halt: Option<Arc<Halt>>,
    /// Asked for a new link when the server refuses the one in use.
    pub renew: Option<Renew>,
    /// Playback attempt id for explicit `core://` connection correlation (prewarm, play, reconnect).
    pub attempt: Option<String>,
}

impl Default for HttpOptions {
    fn default() -> Self {
        HttpOptions {
            headers: Vec::new(),
            cache: 64 << 20,
            read_ahead: 24 << 20,
            connect_timeout: Duration::from_secs(4),
            read_timeout: Duration::from_secs(20),
            halt: None,
            renew: None,
            attempt: None,
        }
    }
}

/// Stops network work from another thread: once halted, requests under way are cut off, the
/// sources are cancelled, and opening gives up.
#[derive(Default)]
pub struct Halt {
    set: AtomicBool,
    held: Mutex<Watched>,
}

impl std::fmt::Debug for Halt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Halt")
    }
}

#[derive(Default)]
struct Watched {
    sources: Vec<Weak<dyn ByteSource>>,
    /// Sockets of sources still opening.
    opening: HashMap<u64, TcpStream>,
    next: u64,
}

impl Halt {
    pub fn halt(&self) {
        self.set.store(true, Ordering::Release);
        let sources: Vec<Arc<dyn ByteSource>> = {
            let mut h = self.held();
            h.opening.values().for_each(abort);
            h.sources.drain(..).filter_map(|w| w.upgrade()).collect()
        };
        // Outside our lock: a source takes its own.
        sources.iter().for_each(|s| s.cancel());
    }

    /// Cancels `source` with the rest when halted (and at once, if it already is).
    pub fn watch_source(&self, source: Weak<dyn ByteSource>) {
        {
            let mut h = self.held();
            h.sources.retain(|w| w.strong_count() > 0);
            h.sources.push(source.clone());
        }
        if self.is_set() {
            if let Some(s) = source.upgrade() {
                s.cancel();
            }
        }
    }

    pub fn is_set(&self) -> bool {
        self.set.load(Ordering::Acquire)
    }

    fn held(&self) -> MutexGuard<'_, Watched> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Keeps the socket of an opening request to cut off; aborted at once if already halted.
    fn watch_opening(&self, sock: &TcpStream) -> u64 {
        let mut h = self.held();
        h.next += 1;
        let id = h.next;
        if let Ok(c) = sock.try_clone() {
            h.opening.insert(id, c);
        }
        if self.is_set() {
            abort(sock);
        }
        id
    }

    fn unwatch_opening(&self, id: u64) {
        self.held().opening.remove(&id);
    }
}

/// Where a film is now, and what may be sent there.
#[derive(Clone)]
pub(super) struct Link {
    /// The link first given: credentials only go to its server.
    asked: Url,
    /// Where it leads (a redirect or a renewed link replaces it).
    pub url: Url,
    headers: Vec<(String, String)>,
    pub renew: Option<Renew>,
}

impl Link {
    pub fn new(url: Url, http: &HttpOptions) -> Link {
        Link {
            asked: url.clone(),
            url,
            headers: http.headers.clone(),
            renew: http.renew.clone(),
        }
    }

    /// A fresh link to the same film, and how big the file there is.
    pub fn renewed(&self, http: &HttpOptions) -> Result<(Link, u64)> {
        let renew = self.renew.as_ref().ok_or(Error::Cancelled)?;
        let url = Url::parse(&(renew.0)()?)?;
        let link = Link {
            asked: url.clone(),
            url,
            ..self.clone()
        };
        link.look(http)
    }

    /// What goes with a request to `url`, without credentials for another server than the one
    /// they were given for.
    pub fn headers_for(&self, url: &Url) -> Vec<(String, String)> {
        let private =
            |k: &str| k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie");
        let same = url.same_server(&self.asked);
        let sent = self.headers.iter().filter(|(k, _)| same || !private(k));
        sent.cloned().collect()
    }

    /// Follows the link to where it leads and asks how big the file there is.
    pub fn look(mut self, http: &HttpOptions) -> Result<(Link, u64)> {
        for _ in 0..=5 {
            let mut watched = None;
            let halt = http.halt.as_deref();
            let reply = Request {
                url: &self.url,
                headers: &self.headers_for(&self.url),
                from: 0,
                to: Some(0),
                connect_timeout: http.connect_timeout,
                read_timeout: http.read_timeout,
            }
            .exchange(Kept::claim(&self.url), |sock| {
                if let (Some(h), Some(id)) = (halt, watched.take()) {
                    h.unwatch_opening(id);
                }
                watched = halt.map(|h| h.watch_opening(sock));
            });
            if let (Some(h), Some(id)) = (halt, watched) {
                h.unwatch_opening(id);
                if h.is_set() {
                    return Err(Error::Cancelled);
                }
            }
            match reply? {
                Reply::Body(mut r) => {
                    if !r.ranges {
                        // It could only ever play from the start, with no seeking.
                        return Err(Error::unsupported("the server can't send part of a file"));
                    }
                    let len = r
                        .total
                        .ok_or_else(|| Error::Http("server did not say the file size".into()))?;
                    let _ = r.read_into(&mut [0]);
                    return Ok((self, len));
                }
                Reply::Moved(to) => self.url = self.url.join(&to)?,
            }
        }
        Err(Error::Http("too many redirects".into()))
    }
}
