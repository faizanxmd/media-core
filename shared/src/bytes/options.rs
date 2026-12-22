//! What goes with every request for a film over the network, and how to stop them all at once.

use super::ByteSource;
use crate::error::Result;
use std::collections::HashMap;
use std::net::{Shutdown, TcpStream};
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
    /// Playback attempt id for explicit `core://` connection correlation (head start, play, reconnect).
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

    /// Saving the socket of an opening request to cut off; aborted at once if already halted.
    pub fn watch_opening(&self, sock: &TcpStream) -> u64 {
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

    /// That request is over.
    pub fn unwatch_opening(&self, id: u64) {
        self.held().opening.remove(&id);
    }
}

/// Cuts a connection off: whoever reads or writes it stops at once.
pub fn abort(sock: &TcpStream) {
    let _ = sock.shutdown(Shutdown::Both);
}
