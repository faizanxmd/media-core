//! Sending a film's packets: from where the player asked, in order, and never more at once
//! than the window has room for (`pace`).

use crate::journal::plays::Plays;
use crate::pictures::capture;
use crate::playing::activity::PlaybackGuard;
use crate::playing::films::Stored;
use crate::playing::media::Media;
use crate::playing::pace::Pace;
use crate::playing::requests::{Asked, Inbox, Requests, Seek, SeekKind};
use crate::playing::thinning::Thinning;
use crate::playing::transforms::Transforms;
use crate::server::{Counts, Shared};
use shared::bytes::{Source, SourceStats, Who};
use shared::media::{Packet, TrackId};
use shared::protocol::{self, ErrCode, ServerMsg};
use shared::{Error, Result, Us};
use std::io::{BufWriter, Write};
use std::net::TcpStream;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Small packets (sound, subtitles) are gathered up to this before going to the socket; a
/// picture is usually bigger and goes straight through. Whatever is gathered goes out before
/// the sender waits for anything.
const WRITE_BUFFER: usize = 64 << 10;
/// How often a stream says where its viewer is.
const TRACK_EVERY: Duration = Duration::from_millis(500);

/// The sending end of a connection. One thread writes whole messages to it, but from two
/// places: the sender itself, and a read of the film that has to say it is still waiting.
#[derive(Clone)]
pub struct Out(Arc<Mutex<BufWriter<TcpStream>>>);

impl Out {
    pub fn new(sock: TcpStream) -> Out {
        Out(Arc::new(Mutex::new(BufWriter::with_capacity(
            WRITE_BUFFER,
            sock,
        ))))
    }

    fn lock(&self) -> MutexGuard<'_, BufWriter<TcpStream>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.lock().write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.lock().flush()
    }
}

impl Out {
    pub fn tell(&mut self, msg: &ServerMsg) -> Result<u64> {
        let n = protocol::write_server(self, msg)?;
        self.flush()?;
        Ok(n as u64)
    }
}

/// A film on its way to one player.
pub struct Sender {
    pub shared: Arc<Shared>,
    /// The connection's number, as the Journal knows it.
    pub conn: u64,
    pub counts: Counts,
    pub out: Out,
    pub inbox: Arc<Inbox>,
    pub media: Media,
    pub src: Source,
    pub from_torbox: bool,
    /// The film's part on this disk, when it comes from TorBox.
    pub stored: Option<Stored>,
    /// Keeps the film on the list of what is being watched.
    pub guard: PlaybackGuard,
    /// Keeps keyframes for the scrub strip as they pass.
    pub pictures: Option<capture::Session>,
    pub pace: Pace,
    pub transforms: Transforms,
    pub since: SinceSeek,
}

/// What changes with every seek.
#[derive(Default)]
pub struct SinceSeek {
    /// The seek that what is sent belongs to.
    gen: u64,
    /// Packets are going out; not before the first seek, after a scrub or at the end.
    streaming: bool,
    /// After an exact seek: the pictures still to leave out.
    thin: Option<Thinning>,
    /// After a track switch: the only tracks sent until the film is read past this place.
    only: Option<(Vec<TrackId>, u64)>,
    /// The furthest place in the file read since the seek.
    read_upto: u64,
    /// When it was last said where the viewer is.
    told_place: Option<Instant>,
}

impl Sender {
    /// Until the player leaves. Fails only on the socket: trouble with the film is told to
    /// the player, who may then ask for another place.
    pub fn run(&mut self) -> Result<()> {
        while let Some(asked) = self.next_request()? {
            if let Some(saved) = asked.outage {
                self.tell(&ServerMsg::Outage { saved })?;
            }
            if asked.weight {
                let bytes = self.media.manifest.weight(self.src.len().unwrap_or(0));
                self.tell(&ServerMsg::Weight { bytes })?;
            }
            for (track, kind) in asked.transforms {
                match self.transforms.add(&self.media, track, kind) {
                    Ok(()) => self.counts.lock().transforms += 1,
                    Err(e) => self.tell_error(&e)?,
                }
            }
            if let Some(tracks) = asked.select {
                self.media.select(&tracks);
                self.transforms.keep_only(&tracks);
            }
            if let Some(seek) = asked.seek {
                self.go_to(seek)?;
                continue;
            }
            if !self.since.streaming {
                continue;
            }
            if asked.pcm_ready {
                // Sound decoded since: it goes now, whatever the window says (it is what
                // was read within it, coming out a little later).
                for p in self.transforms.ready() {
                    self.put(&p)?;
                }
            }
            if self.pace.open() {
                self.next_packet()?;
            }
        }
        Ok(())
    }

    /// What the player asked since last time, which may be nothing. Waits while there is
    /// nothing to send or no room to send it. None once the player is gone.
    fn next_request(&mut self) -> Result<Option<Asked>> {
        loop {
            let mut q = self.inbox.lock();
            if let Some((received, at)) = q.ack.take() {
                self.pace.ack(received, at);
            }
            if q.closed {
                drop(q);
                self.out.flush()?;
                return Ok(None);
            }
            if q.deleted {
                drop(q);
                // For every seek there was, whatever the player waits for.
                self.tell(&error(0, &Error::Refused("no such file".into())))?;
                self.out.flush()?;
                return Ok(None);
            }
            if q.head_start_idle {
                drop(q);
                self.rest()?;
                continue;
            }
            let full = self.since.streaming && !self.pace.open();
            if q.any() || self.since.streaming && !full {
                return Ok(Some(std::mem::take(&mut q.asked)));
            }
            drop(q);
            // The player can't acknowledge what is still here.
            self.out.flush()?;
            if full {
                self.counts.lock().window_waits += 1;
            }
            self.inbox
                .wait_until(|q| q.any() || full && q.ack.is_some());
        }
    }

    /// The film is ready before its player: background work may go on until it comes.
    fn rest(&mut self) -> Result<()> {
        self.out.flush()?;
        let resting = |q: &Requests| q.head_start_idle && !q.closed && !q.deleted;
        if !resting(&self.inbox.lock()) {
            return Ok(());
        }
        self.src.reads_as(Who::Ready);
        self.guard.rest(true);
        self.plays().note(self.conn, "head_start_idle", "");
        self.inbox.wait_until(|q| !resting(q));
        if !self.inbox.lock().closed {
            self.src.reads_as(Who::Watching);
            self.guard.rest(false);
            self.plays().note(self.conn, "head_start_takeover", "");
            self.since.told_place = None;
        }
        Ok(())
    }

    fn go_to(&mut self, Seek { gen, to, kind }: Seek) -> Result<()> {
        let before = std::mem::take(&mut self.since);
        self.since.gen = gen;
        match kind {
            SeekKind::Scrub => self.show(to),
            SeekKind::Plain => self.play_from(to, false),
            SeekKind::Exact => self.play_from(to, true),
            SeekKind::Reread { only, after } => {
                // At least to where the stream got: the player keeps all it was sent of it,
                // what is still on its way too.
                let after = after.max(before.read_upto);
                self.since.read_upto = after;
                self.since.only = Some((only, after));
                self.play_from(to, false)
            }
        }
    }

    /// Sends from the keyframe at or before `to`. `exact`: without the pictures before `to`
    /// that nothing needs.
    fn play_from(&mut self, to: Us, exact: bool) -> Result<()> {
        self.counts.lock().seeks += 1;
        self.plays().moved(self.conn, 1, 0);
        let landed = self.land("seek", to, Who::Watching, |m| Ok((m.seek(to)?, ())))?;
        if let Some((kf, ())) = landed {
            if exact && to > kf {
                self.since.thin = Thinning::new(&self.media, to);
            }
            self.since.streaming = true;
        }
        Ok(())
    }

    /// Sends one picture and then nothing: the finger is still down, and a seek comes when it
    /// lifts.
    fn show(&mut self, to: Us) -> Result<()> {
        self.counts.lock().scrubs += 1;
        self.plays().moved(self.conn, 0, 1);
        match self.land("scrub", to, Who::Dragging, |m| m.scrub(to))? {
            Some((_, Some(mut picture))) => {
                self.transforms.video(&mut picture);
                self.put(&picture)?;
                Ok(self.out.flush()?)
            }
            Some((_, None)) => self.tell_end(),
            None => Ok(()),
        }
    }

    /// Moves in the film and tells the player where it landed, at once, whatever the window
    /// says. None when the film couldn't.
    fn land<T>(
        &mut self,
        what: &'static str,
        to: Us,
        who: Who,
        go: impl FnOnce(&mut Media) -> Result<(Us, T)>,
    ) -> Result<Option<(Us, T)>> {
        if let Some(pictures) = &mut self.pictures {
            pictures.seeked();
        }
        // What the decoders still hold belongs before the seek.
        self.transforms.restart();
        self.src.reads_as(who);
        let figures = |s: &Sender| s.from_torbox.then(|| s.src.stats());
        let (before, began) = (figures(self), Instant::now());
        let landed = match go(&mut self.media) {
            Ok(landed) => landed,
            Err(e) => return self.film_failed(e).map(|()| None),
        };
        let (msg, detail) = answer(
            self.since.gen,
            to,
            landed.0,
            began.elapsed().as_millis() as u64,
            before,
            figures(self),
            self.stored.as_ref().map(|s| s.file.coverage()),
        );
        self.plays().note(self.conn, what, &detail);
        self.tell(&msg)?;
        Ok(Some(landed))
    }

    fn next_packet(&mut self) -> Result<()> {
        match self.media.read() {
            Ok(p) => self.pass_on(p),
            Err(Error::Eof) => {
                // The decoders' last sound first.
                for p in self.transforms.finish() {
                    self.put(&p)?;
                }
                self.since.streaming = false;
                self.tell_end()
            }
            Err(e) => self.film_failed(e),
        }
    }

    /// One packet as read from the film: noted, then sent, changed or not, unless the player
    /// has no use for it.
    fn pass_on(&mut self, p: Packet) -> Result<()> {
        if let Some(pictures) = &mut self.pictures {
            pictures.packet(&p);
        }
        let since = &mut self.since;
        since.read_upto = since.read_upto.max(p.pos);
        if since.told_place.is_none_or(|t| t.elapsed() >= TRACK_EVERY) {
            since.told_place = Some(Instant::now());
            self.guard
                .update_position(Some(p.pts.0 / 1000), Some(p.pos));
        }
        since.only.take_if(|(_, after)| p.pos > *after);
        since.thin.take_if(|thin| thin.over(&p));
        if let Some((only, _)) = &since.only {
            if !only.contains(&p.track) {
                return Ok(());
            }
        }
        if since.thin.as_ref().is_some_and(|thin| thin.skips(&p)) {
            let mut stats = self.counts.lock();
            stats.thinned += 1;
            stats.thinned_bytes += p.data.len() as u64;
            return Ok(());
        }
        for p in self.transforms.pass(p) {
            self.put(&p)?;
        }
        Ok(())
    }

    /// Nothing more comes from here. A read called off because the player wants to be somewhere
    /// else, or has gone, is no failure.
    fn film_failed(&mut self, e: Error) -> Result<()> {
        self.since.streaming = false;
        if matches!(e, Error::Cancelled) {
            let q = self.inbox.lock();
            if q.asked.seek.is_some() || q.closed || q.deleted {
                return Ok(());
            }
        }
        self.tell_error(&e)
    }

    fn put(&mut self, p: &Packet) -> Result<()> {
        let n = protocol::write_packet(&mut self.out, self.since.gen, p)? as u64;
        self.pace.sent_bytes(n, Instant::now());
        let own = p.data.len() as u64;
        self.guard.media_bytes.fetch_add(own, Ordering::Relaxed);
        let mut stats = self.counts.lock();
        stats.max_in_flight = stats.max_in_flight.max(self.pace.in_flight());
        stats.bytes_out += n;
        stats.packets_out += 1;
        let track = stats.by_track.entry(p.track).or_default();
        track.0 += 1;
        track.1 += n;
        Ok(())
    }

    fn tell(&mut self, msg: &ServerMsg) -> Result<()> {
        let n = self.out.tell(msg)?;
        self.pace.sent_bytes(n, Instant::now());
        self.counts.lock().bytes_out += n;
        Ok(())
    }

    fn tell_end(&mut self) -> Result<()> {
        self.tell(&ServerMsg::Eof {
            gen: self.since.gen,
        })
    }

    fn tell_error(&mut self, e: &Error) -> Result<()> {
        self.tell(&error(self.since.gen, e))
    }

    fn plays(&self) -> &Plays {
        &self.shared.app.journal.plays
    }
}

pub fn error(gen: u64, e: &Error) -> ServerMsg {
    ServerMsg::Error {
        gen,
        code: ErrCode::from_error(e),
        message: e.to_string(),
    }
}

/// Give diagnostics and the player the same per-reader cache result. Shared
/// upstream traffic from another viewer cannot turn a hit into a miss.
fn answer(
    gen: u64,
    to: Us,
    kf: Us,
    wait_ms: u64,
    before: Option<SourceStats>,
    after: Option<SourceStats>,
    cached: Option<streaming::Coverage>,
) -> (ServerMsg, String) {
    let cache_miss = cached.is_some()
        && before
            .zip(after)
            .is_some_and(|(b, a)| a.cache_misses > b.cache_misses);
    let mut s = format!("to_ms={} kf_ms={} wait_ms={wait_ms}", to.ms(), kf.ms());
    if let (Some(b), Some(a)) = (before, after) {
        let disk_b = a.disk_bytes.saturating_sub(b.disk_bytes);
        let mem_b = a.mem_bytes.saturating_sub(b.mem_bytes);
        let net_b = a.net_bytes.saturating_sub(b.net_bytes);
        let cache = if cached.is_none() {
            "direct"
        } else {
            // A concurrent prefetch can move the shared byte counters even on a hit.
            match (a.cache_hits > b.cache_hits, cache_miss) {
                (true, false) => "hit",
                (false, true) => "miss",
                (true, true) => "partial",
                (false, false) => "unknown",
            }
        };
        s += &format!(" cache={cache} disk_b={disk_b} mem_b={mem_b} net_b={net_b}");
    } else {
        s += " cache=local";
    }
    if let Some(cov) = cached {
        s += &format!(" cov={}/{}", cov.cached_bytes, cov.total_bytes);
    }
    (
        ServerMsg::SeekOk {
            gen,
            keyframe: kf,
            cache_miss,
        },
        s,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_readers_misses_raise_the_landing_reserve() {
        use shared::bytes::SourceStats;
        let before = SourceStats {
            cache_misses: 2,
            ..Default::default()
        };
        for (hits, misses, label, expected) in [
            (0, 2, "unknown", false),
            (1, 2, "hit", false),
            (0, 3, "miss", true),
            (1, 3, "partial", true),
        ] {
            let after = SourceStats {
                cache_hits: hits,
                cache_misses: misses,
                net_bytes: 1 << 20,
                ..before
            };
            let (msg, detail) = answer(
                1,
                Us::ZERO,
                Us::ZERO,
                20,
                Some(before),
                Some(after),
                Some(Default::default()),
            );
            assert!(matches!(msg, ServerMsg::SeekOk { cache_miss, .. } if cache_miss == expected));
            assert!(detail.contains(&format!("cache={label} ")), "{detail}");
        }
    }
}
