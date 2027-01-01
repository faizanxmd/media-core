//! The Fetcher: a few hands that bring what the Planner asks for, and say how it went.
//!
//! A hand takes one order, asks for exactly those bytes, and puts them in the Film Store as
//! they land, so a reader never waits for the rest of a bite. Its connection stays open for
//! the next order. What goes wrong is noted and the order handed back: whether and when to try
//! again is for the Planner, which asks for as long as somebody needs it.

use crate::http::{Reply, Request, Response, Url};
use crate::journal::Kind;
use crate::pieces::{Piece, PIECE};
use crate::planner::Why;
use crate::streamer::{Film, Job, Shared, State, WORTH_TELLING};
use shared::bytes::{abort, HttpOptions};
use shared::error::{Error, Result};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bytes land in steps of at most this many.
const STEP: usize = 64 << 10;
/// A connection silent for this long is given up. (Another has long been trying by then.)
const SILENCE: Duration = Duration::from_secs(8);
/// How long to wait before asking again after something went wrong: first, and at most.
const AGAIN: (u64, u64) = (150, 1000);
/// The same, at most, when the server itself says no.
const AGAIN_AFTER_NO: u64 = 2000;
/// A server that has been asked for this long without a byte: a new link may lead to another.
pub(crate) const DEAD: Duration = Duration::from_secs(3);
/// A new link is asked for at most this often.
const RENEW_EVERY: Duration = Duration::from_secs(10);
/// A connection's speed is taken over this many seconds.
const SPEED_OVER: f64 = 0.3;
/// When no new link could be had for now, the refused one is asked again after this.
const LATER: Duration = Duration::from_millis(500);
/// How many redirects in a row are followed.
const MOVES: u32 = 5;
/// A hand with nothing to do goes home after this.
const IDLE: Duration = Duration::from_secs(10);

/// Sees to it that somebody carries out the newest order.
pub(crate) fn call_a_hand(shared: &Arc<Shared>, s: &mut State) {
    let open = s.jobs.iter().filter(|j| !j.taken).count();
    if open <= s.idle {
        shared.work.notify_one();
        return;
    }
    let mine = shared.clone();
    let hand = std::thread::Builder::new().name("film-fetcher".into());
    if hand.spawn(move || work(mine)).is_ok() {
        s.hands += 1;
    }
}

fn work(shared: Arc<Shared>) {
    loop {
        let job = {
            let mut s = shared.lock();
            let since = Instant::now();
            loop {
                if let Some(j) = s.jobs.iter_mut().find(|j| !j.taken) {
                    j.taken = true;
                    j.sign = Instant::now();
                    break j.id;
                }
                if since.elapsed() >= IDLE {
                    s.hands -= 1;
                    return;
                }
                s.idle += 1;
                s = shared.wait(&shared.work, s, IDLE);
                s.idle -= 1;
            }
        };
        shared.fetch(job);
        let mut s = shared.lock();
        s.jobs.retain(|j| j.id != job);
        shared.ask(&mut s);
        drop(s);
        shared.arrived.notify_all();
    }
}

/// What came of asking for a new link.
#[derive(PartialEq)]
enum Renewed {
    /// There is another one now.
    Yes,
    /// Not now: somebody is on it, or the internet is out.
    Later,
    /// There is none to be had, or it was refused as well.
    No,
}

fn job(s: &State, id: u64) -> Option<&Job> {
    s.jobs.iter().find(|j| j.id == id)
}

impl Shared {
    /// Carries out an order, as far as it goes.
    fn fetch(self: &Arc<Self>, id: u64) {
        let mut moves = 0;
        loop {
            // The first stretch of it that isn't here yet.
            let (film, url, missing, headers, from, to, connect_timeout, kept) = {
                let mut s = self.lock();
                let kept = s.jobs.iter_mut().find(|j| j.id == id);
                let kept = kept.and_then(|j| j.kept.take());
                let Some(j) = job(&s, id) else { return };
                let Some(f) = s.films.get(&j.film) else {
                    return;
                };
                let held = &f.pieces.held;
                let Some(first) = held.next_missing(j.pieces.clone()) else {
                    return;
                };
                let last = (first..j.pieces.end).take_while(|&p| !held.has(p)).last();
                let last = last.unwrap_or(first);
                let from = first as u64 * PIECE + f.pieces.arrived(first);
                let to = last as u64 * PIECE + f.pieces.len_of(last) - 1;
                let url = f.link.url.clone();
                let headers = f.link.headers_for(&url);
                let (timeout, missing) = (f.connect_timeout, f.link.missing);
                (j.film, url, missing, headers, from, to, timeout, kept)
            };
            self.knock(film);
            if missing {
                let none = Error::Refused("there is no link to this film yet".into());
                self.went_wrong(id, film, &url, none);
                return;
            }
            let asked = Instant::now();
            let request = Request {
                url: &url,
                headers: &headers,
                from,
                to: Some(to),
                connect_timeout,
                read_timeout: SILENCE,
            };
            let reply = request.exchange(kept, |sock| {
                let mut s = self.lock();
                match (s.jobs.iter_mut().find(|j| j.id == id), sock.try_clone()) {
                    (Some(j), Ok(c)) => j.sock = Some(c),
                    _ => abort(sock),
                }
            });
            let done = match reply {
                Ok(Reply::Body(r)) => self.replied(film, &r, asked).and_then(|()| {
                    let done = self.bring(id, film, from, r);
                    done.map(|()| true)
                }),
                Ok(Reply::Moved(_)) if moves == MOVES => {
                    Err(Error::Http("too many redirects".into()))
                }
                Ok(Reply::Moved(to)) => {
                    moves += 1;
                    self.moved(film, &url, &to).map(|()| false)
                }
                Err(Error::Eof) => Err(Error::Refused(
                    "416: the server has no bytes where this file has them".into(),
                )),
                Err(e) => Err(e),
            };
            match done {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => {
                    self.went_wrong(id, film, &url, e);
                    return;
                }
            }
        }
    }

    /// The film's server is about to be asked.
    fn knock(self: &Arc<Self>, film: u64) {
        if let Some(f) = self.lock().films.get_mut(&film) {
            f.knocking.get_or_insert_with(Instant::now);
            self.leave_if_dead(film, f);
        }
    }

    /// For when somebody is asking the film's server: goes for a new link if it hasn't sent a byte
    /// for a while.
    pub(crate) fn leave_if_dead(self: &Arc<Self>, film: u64, f: &mut Film) {
        let dead = f.knocking.is_some_and(|t| t.elapsed() > DEAD);
        let lately = |t: Option<Instant>| t.is_some_and(|t| t.elapsed() < RENEW_EVERY);
        if !dead || f.leaving || lately(f.left) || lately(f.renewed) || f.link.renew.is_none() {
            return;
        }
        (f.leaving, f.left) = (true, Some(Instant::now()));
        let (shared, url) = (self.clone(), f.link.url.clone());
        std::thread::spawn(move || shared.leave_dead_server(film, &url));
    }

    fn replied(&self, film: u64, r: &Response, asked: Instant) -> Result<()> {
        let ms = asked.elapsed().as_secs_f64() * 1000.0;
        let mut s = self.lock();
        let now = s.clock();
        let line = &mut s.line;
        let mut stepped_back = false;
        // A new connection's handshakes say nothing about the line.
        if r.kept {
            line.reply = line.reply * 0.8 + ms / 1000.0 * 0.2;
            let using = line.meter.rate() * 8.0 / 1e6;
            // Not what decides while the router tells who uses what.
            stepped_back =
                line.manners.notice(now, ms, using) && line.manners.others(now).is_none();
        }
        if !r.kept {
            line.hello = line.hello * 0.7 + ms / 1000.0 * 0.3;
        }
        let limit = line.manners.limit(now, line.keep_up);
        // It steps back many times a minute: only a change is worth a line.
        let tell = stepped_back && (limit - line.limit_told).abs() >= WORTH_TELLING;
        if tell {
            line.limit_told = limit;
        }
        let Some(f) = s.films.get_mut(&film) else {
            return Err(Error::Cancelled);
        };
        let u = &mut f.upstream;
        u.answered += 1;
        u.first_byte_ms_total += ms as u64;
        u.first_byte_ms_last = ms as u32;
        if r.total.is_some_and(|t| t != f.key.size) {
            let other = "the file at this link is not the one we have";
            return Err(Error::Refused(other.into()));
        }
        if tell {
            let text = format!("replies got slower, so what can wait takes {limit:.0} Mbps");
            s.note(film, Kind::Decision, text);
        }
        Ok(())
    }

    fn moved(&self, film: u64, from: &Url, to: &str) -> Result<()> {
        let next = from.join(to)?;
        let mut s = self.lock();
        let Some(f) = s.films.get_mut(&film) else {
            return Err(Error::Cancelled);
        };
        if f.link.url == *from {
            f.link.url = next;
        }
        Ok(())
    }

    /// Reads a reply into the Film Store until its end, or until nobody needs it any more.
    fn bring(&self, id: u64, film: u64, mut at: u64, mut r: Response) -> Result<()> {
        let mut buf = vec![0u8; STEP];
        let (mut since, mut brought) = (Instant::now(), 0u64);
        while r.remaining() > 0 {
            let n = r.read(&mut buf)?;
            let mut s = self.lock();
            s.line.meter.add(n);
            s.line.brought += n as u64;
            let Some(j) = s.jobs.iter_mut().find(|j| j.id == id) else {
                return Ok(());
            };
            j.sign = Instant::now();
            if r.remaining() == 0 {
                // From here on the connection may serve another hand: not ours to cut any more.
                j.sock = None;
            }
            let (why, pieces) = (j.why, j.pieces.clone());
            let picture = matches!(why, Why::RoughPictures | Why::Pictures);
            let Some(f) = s.films.get_mut(&film) else {
                return Ok(());
            };
            f.last_byte = Instant::now();
            (f.knocking, f.knocks) = (None, 0);
            f.failures = 0;
            f.trouble = None;
            f.meter.add(n);
            f.stats.bytes_in += n as u64;
            f.stats.net_bytes += n as u64;
            let whole = f.pieces.take(at, &buf[..n], picture);
            let rest = (at / PIECE) as Piece..pieces.end;
            let over = whole && f.pieces.held.has_all(rest);
            at += n as u64;
            brought += n as u64;
            let secs = since.elapsed().as_secs_f64();
            if secs >= SPEED_OVER {
                let line = &mut s.line;
                line.per_hand += (brought as f64 * 8.0 / 1e6 / secs - line.per_hand) * 0.3;
                let per_hand = line.per_hand.round() as u32;
                if let Some(f) = s.films.get_mut(&film) {
                    f.upstream.connection_mbps_last = per_hand;
                }
                (since, brought) = (Instant::now(), 0);
            }
            let now = s.clock();
            let turn = s.line.turn(now, n);
            let turn = if why.is_urgent() {
                Duration::ZERO
            } else {
                turn
            };
            drop(s);
            self.arrived.notify_all();
            if whole {
                self.write.notify_one();
            }
            if over {
                break;
            }
            since += self.rest(id, turn);
        }
        Ok(())
    }

    /// Lets others go first on the line, unless this has become urgent meanwhile. Returns how
    /// long that took.
    fn rest(&self, id: u64, turn: Duration) -> Duration {
        let began = Instant::now();
        while began.elapsed() < turn {
            {
                let mut s = self.lock();
                match s.jobs.iter_mut().find(|j| j.id == id) {
                    Some(j) if !j.why.is_urgent() => j.sign = Instant::now(),
                    _ => break,
                }
            }
            let left = turn.saturating_sub(began.elapsed());
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
        began.elapsed()
    }

    fn went_wrong(&self, id: u64, film: u64, url: &Url, e: Error) {
        {
            let mut s = self.lock();
            // Called off: that is why the connection broke.
            if job(&s, id).is_none() {
                return;
            }
            let Some(f) = s.films.get_mut(&film) else {
                return;
            };
            f.stats.reconnects += 1;
            if e.is_transient() {
                f.failures += 1;
                let refused =
                    matches!(&e, Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionRefused);
                let busy = refused || matches!(e, Error::Http(_));
                let most = if busy { AGAIN_AFTER_NO } else { AGAIN.1 };
                let alone = f.last_byte.elapsed() > Duration::from_secs(1);
                if busy || alone || f.failures > 3 {
                    let wait = (AGAIN.0 << f.failures.min(5)).min(most);
                    f.not_until = Some(Instant::now() + Duration::from_millis(wait));
                }
                let first = f.failures == 1;
                f.trouble = Some(e.to_string());
                if first {
                    s.note(film, Kind::Trouble, format!("{e}; asking again"));
                }
                return;
            }
        }
        let renewed = match e {
            Error::Refused(_) => self.renew(film, url, "the link had expired or was missing"),
            _ => Renewed::No,
        };
        if renewed != Renewed::Yes {
            let mut s = self.lock();
            if renewed == Renewed::Later {
                if let Some(f) = s.films.get_mut(&film) {
                    f.trouble = Some(e.to_string());
                    f.not_until = Some(Instant::now() + LATER);
                }
                return;
            }
            s.note(film, Kind::Trouble, format!("given up: {e}"));
            if let Some(f) = s.films.get_mut(&film) {
                f.refused = Some((e, Instant::now()));
            }
        }
    }

    /// Gets a new link, which may lead to a server that works. When there is none, the old one is
    /// asked on.
    fn leave_dead_server(&self, film: u64, url: &Url) {
        let renewed = self.renew(film, url, "the server stopped answering");
        let mut s = self.lock();
        let Some(f) = s.films.get_mut(&film) else {
            return;
        };
        f.leaving = false;
        if renewed != Renewed::Yes || f.knocking.is_none() {
            return;
        }
        (f.knocking, f.knocks) = (None, 0);
        // Whoever still waits for the old server need not.
        let stuck = |j: &Job| j.film == film && j.taken;
        for sock in s
            .jobs
            .iter()
            .filter(|j| stuck(j))
            .filter_map(|j| j.sock.as_ref())
        {
            abort(sock);
        }
        s.jobs.retain(|j| !stuck(j));
        self.ask(&mut s);
    }

    /// The link `failed` was refused: gets a new one, checks it is the same file, and uses it
    /// from now on.
    fn renew(&self, film: u64, failed: &Url, why: &str) -> Renewed {
        let (link, size, connect_timeout) = {
            let mut s = self.lock();
            let Some(f) = s.films.get_mut(&film) else {
                return Renewed::Yes;
            };
            if f.link.url != *failed {
                return Renewed::Yes;
            }
            if f.renewing {
                return Renewed::Later;
            }
            if f.link.renew.is_none() || f.renewed.is_some_and(|t| t.elapsed() < RENEW_EVERY) {
                return Renewed::No;
            }
            f.renewed = Some(Instant::now());
            f.renewing = true;
            (f.link.clone(), f.key.size, f.connect_timeout)
        };
        let fresh = link.renewed(&HttpOptions {
            connect_timeout,
            read_timeout: SILENCE,
            ..HttpOptions::default()
        });
        let mut s = self.lock();
        let Some(f) = s.films.get_mut(&film) else {
            return Renewed::Yes;
        };
        f.renewing = false;
        let (renewed, text) = match fresh {
            Ok((link, len)) if len == size => {
                f.link = link;
                f.not_until = None;
                (Renewed::Yes, format!("{why}; got a new link"))
            }
            Ok(_) => (Renewed::No, "the new link is to another file".into()),
            Err(e) if e.is_transient() => {
                // That says nothing about the link: whoever is refused may ask again at once.
                f.renewed = None;
                (Renewed::Later, format!("no new link for now: {e}"))
            }
            Err(e) => (Renewed::No, format!("no new link: {e}")),
        };
        s.note(film, Kind::Trouble, text);
        renewed
    }
}
