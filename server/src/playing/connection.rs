//! One player's connection: what it asks for, and the packets it gets.
//!
//! One thread reads the player's requests and another sends: a seek is seen between any two
//! packets, so it never waits behind the rest of a stream.

use crate::doors::auth::{self, home_addr};
use crate::pictures::capture;
use crate::playing::activity::{PlaybackGuard, StreamKind};
use crate::playing::audio_decode::{PcmDecoder, Wake};
use crate::playing::films::{Bytes, Stored};
use crate::playing::media::{self, Key, Media, Warmth};
use crate::playing::{audio_decode, pace};
use crate::records::diag;
use crate::server::{Conn, Shared, Stats};
use shared::bytes::{ByteSource, Source, SourceStats, Who};
use shared::codec::dovi::P7ToP81;
use shared::codec::{nal, RefCheck, Transform};
use shared::media::{Packet, Track, TrackId};
use shared::protocol::{self, ClientMsg, ErrCode, ServerMsg};
use shared::{Error, Result, Us};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a new connection may take to say hello and name its file.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Small packets (sound, subtitles) are gathered up to this before going to the socket; a
/// picture is usually bigger and goes straight through. Whatever is gathered goes out before
/// the sender waits for anything.
const WRITE_BUFFER: usize = 64 << 10;
/// A stream's registration with the playback gate, and where its viewer is: kept up to date
/// from the packets sent.
struct Tracker {
    guard: PlaybackGuard,
    from_torbox: bool,
    /// The film's part on this disk, when it comes from TorBox.
    stored: Option<Stored>,
    last: Option<Instant>,
    /// Picked keyframes for the scrub strip, kept as they pass (cloud files).
    pictures: Option<capture::Session>,
}

/// How often a stream tells the gate where its viewer is.
const TRACK_EVERY: Duration = Duration::from_millis(500);

impl Tracker {
    /// What reading a TorBox film has cost so far. None for a film on this disk.
    fn figures(&self, src: &Source) -> Option<SourceStats> {
        self.from_torbox.then(|| src.stats())
    }

    fn packet(&mut self, p: &Packet) {
        if let Some(t) = &mut self.pictures {
            t.packet(p);
        }
        if self.last.is_some_and(|t| t.elapsed() < TRACK_EVERY) {
            return;
        }
        self.last = Some(Instant::now());
        self.guard
            .update_position(Some(p.pts.0 / 1000), Some(p.pos));
    }

    /// After a seek the next packet is reported at once.
    fn seeked(&mut self) {
        if let Some(t) = &mut self.pictures {
            t.seeked();
        }
        self.last = None;
    }
}

/// The sending end of a connection. One thread writes whole messages to it, but from two
/// places: the sender itself, and a read of the film that has to say it is still waiting.
#[derive(Clone)]
struct Out(Arc<Mutex<BufWriter<TcpStream>>>);

impl Out {
    fn new(sock: TcpStream) -> Out {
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

/// What this server takes beyond the first protocol version: exact seeks and Dolby Vision
/// 8.1 always, decoding sound when ffmpeg is there.
pub fn features() -> u32 {
    let mut f = protocol::FEATURE_SEEK_EXACT
        | protocol::FEATURE_DV_P81
        | protocol::FEATURE_REREAD
        | protocol::FEATURE_HEAD_START_IDLE
        | protocol::FEATURE_SCRUB_HINT
        | protocol::FEATURE_WAITS
        | protocol::FEATURE_VIEWER_AT;
    if audio_decode::available() {
        f |= protocol::FEATURE_AUDIO_PCM | protocol::FEATURE_PCM_CHANNELS;
    }
    f
}

/// What a seek request asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    Seek,
    Scrub,
    /// A seek whose pictures before the target nothing refers to may be left out.
    Exact,
}

/// Leaving out, after an exact seek, the pictures before its target that nothing refers to:
/// the player decodes them only to throw them away. Keyframes, reference pictures, sound and
/// subtitles all go, so the picture at the target comes out the same.
struct Thin {
    track: TrackId,
    check: RefCheck,
    /// NAL length size of the track's packets (0: start codes).
    length_size: usize,
    until: Us,
}

impl Thin {
    /// For an exact seek to `until` on `media` as it is selected now; None when its picture
    /// can't be thinned (no picture, or a codec whose pictures can't be told apart).
    fn new(media: &Media, until: Us) -> Option<Thin> {
        let track = media.video_track()?;
        let t = media.manifest.info.track(track)?;
        let (check, length_size) = RefCheck::for_track(t)?;
        Some(Thin {
            track,
            check,
            length_size,
            until,
        })
    }

    /// Whether `p` is left out. `done` turns true once nothing more can be: a packet decoded
    /// at or after the target (every later one shows at or after it too).
    fn skips(&self, p: &Packet, done: &mut bool) -> bool {
        if p.track != self.track {
            return false;
        }
        if p.dts.unwrap_or(p.pts) >= self.until || p.pts >= self.until + Us::from_secs(5) {
            *done = true;
            return false;
        }
        !p.key && p.pts < self.until && self.check.droppable_packet(&p.data, self.length_size)
    }
}

/// After a REREAD: only these tracks are sent until the read position passes `after`.
struct Reread {
    only: Vec<TrackId>,
    after: u64,
}

impl Reread {
    /// Whether `p` (as read from the film, before any change) is left out; `done` turns true
    /// at the first packet past `after`, from which everything selected goes again.
    fn skips(&self, p: &Packet, done: &mut bool) -> bool {
        if p.pos > self.after {
            *done = true;
            return false;
        }
        !self.only.contains(&p.track)
    }
}

/// What the request reader hands the sender.
#[derive(Default)]
struct Requests {
    head_start_idle: bool,
    /// Only the latest seek or scrub matters.
    seek: Option<(u64, Us, Ask)>,
    /// What the latest seek re-reads, when it was a REREAD.
    reread: Option<Reread>,
    select: Option<Vec<TrackId>>,
    /// The player's latest ACK, and when it came in.
    ack: Option<(u64, Instant)>,
    /// Tracks to change from now on, in the order asked.
    transforms: Vec<(TrackId, Transform)>,
    /// A sound decoder has PCM ready.
    pcm_ready: bool,
    /// The film's source stopped answering (up to here the film is saved), or answers again.
    outage: Option<Option<Us>>,
    closed: bool,
    /// Where scrubs and hints settle is fetched ahead into the cache (a cached film only).
    /// The request reader drives it; the sender never waits for it.
    ahead: Option<media::ScrubAhead>,
}

impl Requests {
    fn asked(&self) -> bool {
        self.head_start_idle
            || self.seek.is_some()
            || self.select.is_some()
            || !self.transforms.is_empty()
            || self.pcm_ready
            || self.outage.is_some()
            || self.closed
    }
}

struct Inbox {
    m: Mutex<Requests>,
    cv: Condvar,
}

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, Requests> {
        self.m.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub(crate) fn connection(shared: Arc<Shared>, sock: TcpStream) {
    let id = shared.next.fetch_add(1, Ordering::Relaxed);
    if let Ok(c) = sock.try_clone() {
        shared.conns().insert(
            id,
            Conn {
                device: None,
                asked: String::new(),
                film: None,
                sock: c,
            },
        );
    }
    shared.stats().connections += 1;
    let peer = sock.peer_addr().ok();
    let res = serve(&shared, id, &sock);
    shared
        .app
        .diag
        .engine_closed(id, res.as_ref().map(|_| ()).map_err(|e| e.to_string()));
    if shared.log {
        match &res {
            Ok(()) => eprintln!("core-engine: {peer:?} done"),
            Err(e) => eprintln!("core-engine: {peer:?} {e}"),
        }
    }
    let gone = shared.conns().remove(&id);
    if let Err(e) = &res {
        // A player that left, or a stranger refused at the door, isn't a problem worth listing.
        let worth = !matches!(e, Error::Io(_) | Error::Cancelled | Error::Eof)
            && !e.to_string().contains("not allowed")
            && !e.to_string().contains("not a core-stream client");
        if worth {
            let what = gone
                .map(|c| match c.film {
                    Some(f) => f,
                    // Apps ask by item id: name the title's file instead.
                    None => shared
                        .app
                        .catalog()
                        .get(c.asked.trim_start_matches('/'))
                        .map_or(c.asked, |it| it.rel.clone()),
                })
                .and_then(|p| {
                    let name = p.rsplit('/').next().unwrap_or("").to_string();
                    (!name.is_empty()).then_some(name)
                })
                .unwrap_or_else(|| "A stream".into());
            shared.app.events.add("stream", format!("{what}: {e}"));
        }
    }
    let _ = sock.shutdown(Shutdown::Both);
}

fn serve(shared: &Arc<Shared>, conn_id: u64, sock: &TcpStream) -> Result<()> {
    sock.set_nodelay(true)?;
    sock.set_read_timeout(Some(HELLO_TIMEOUT))?;
    let mut r = BufReader::new(sock.try_clone()?);
    let mut w = Out::new(sock.try_clone()?);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != protocol::MAGIC {
        return Err(Error::malformed("not a core-stream client"));
    }
    w.write_all(protocol::MAGIC)?;
    let (path, auth, attempt) = match protocol::read_client(&mut r)? {
        ClientMsg::Open {
            path,
            auth,
            attempt,
        } => (path, auth, attempt),
        _ => return Err(Error::malformed("expected OPEN")),
    };
    if let Some(entry) = shared.conns().get_mut(&conn_id) {
        entry.asked = path.clone();
    }
    let asked_at = Instant::now();
    shared.app.diag.engine_open_attempt(
        conn_id,
        None,
        &path,
        (!attempt.is_empty()).then_some(attempt),
    );
    let refuse = |w: &mut Out, e: Error| -> Result<()> {
        shared.stats().refused += 1;
        protocol::write_server(
            w,
            &ServerMsg::Error {
                gen: 0,
                code: ErrCode::from_error(&e),
                message: e.to_string(),
            },
        )?;
        w.flush()?;
        Err(e)
    };
    let peer = sock.peer_addr()?.ip();
    if !home_addr(peer) {
        return refuse(&mut w, Error::Refused("not allowed".into()));
    }
    let Some(who) = shared.app.auth.check(&auth, peer) else {
        return refuse(&mut w, Error::Refused("not allowed".into()));
    };
    let device = match who {
        auth::Who::Device(d) => Some(d.id),
        _ => None,
    };
    if let Some(entry) = shared.conns().get_mut(&conn_id) {
        entry.device = device.clone();
    }
    shared.app.diag.engine_device(conn_id, device.clone());
    let app = &shared.app;
    let place = match app.place(&path) {
        Ok(p) => p,
        Err(e) => return refuse(&mut w, e),
    };
    let film = app.film(place);
    if let Some(entry) = shared.conns().get_mut(&conn_id) {
        entry.film = Some(film.name.clone());
    }
    let from_torbox = film.place.is_torbox();
    // A stream counts as playing while loading or playing, except at a ready head start boundary.
    let kind = if from_torbox {
        StreamKind::CloudCore
    } else {
        StreamKind::LocalCore
    };
    let guard = app
        .activity
        .register(kind, film.key.clone(), film.label.clone(), device);
    let source_at = Instant::now();
    let opened = Key::of(&film.place).and_then(|key| {
        let bytes = app.open(&film.place, Who::Watching)?;
        Ok((key, bytes))
    });
    let (key, bytes) = match opened {
        Ok(o) => o,
        Err(e) => return refuse(&mut w, e),
    };
    // Dropped once the stream has ended, whichever way.
    let _note = app.stored_note(&film, &bytes);
    let Bytes { src, stored } = bytes;
    let mut start = diag::Start {
        kind: if from_torbox {
            "cloud_core"
        } else {
            "local_core"
        },
        session: guard.session_id(),
        media_bytes: Some(guard.media_bytes()),
        cached: from_torbox.then_some(stored.is_some()),
        upstream: diag::Upstream::of(&src),
        cache_before: stored.as_ref().map(|s| s.file.coverage()),
        ..Default::default()
    };
    let (mut media, warmth) = match shared.shelf.take(key, src.clone()) {
        Ok(m) => m,
        Err(e) => {
            src.cancel();
            return refuse(&mut w, e);
        }
    };
    match warmth {
        Warmth::Forked => shared.stats().opens_forked += 1,
        Warmth::Cold => shared.stats().opens_cold += 1,
    }
    if let Some(stored) = &stored {
        let man = &media.manifest;
        let pictures = app.scrub.wanted(film.file_id.as_deref());
        stored.indexed(&man.index, man.info.duration, pictures);
    }
    start.warmth = warmth.name();
    start.source_ms = Some(source_at.elapsed().as_millis() as u64);
    // The keyframes playback reads of a TorBox film also make its scrub strip.
    let pictures = film.file_id.as_ref().filter(|_| stored.is_some());
    let pictures = pictures.and_then(|file_id| {
        let man = &media.manifest;
        let len = src.len().unwrap_or(0);
        app.scrub
            .capture
            .session(file_id, &man.info, &man.keyframes, len)
    });
    let mut tracker = Tracker {
        guard,
        from_torbox,
        stored,
        last: None,
        pictures,
    };
    let manifest = media.manifest.clone();
    let n = protocol::write_server(
        &mut w,
        &ServerMsg::Manifest {
            info: manifest.info.clone(),
            keyframes: manifest.keyframes.clone(),
            features: features(),
        },
    )?;
    w.flush()?;
    shared.stats().bytes_out += n as u64 + 4;
    start.open_ms = asked_at.elapsed().as_millis() as u64;
    shared.app.diag.engine_started(conn_id, start);
    sock.set_read_timeout(None)?;

    // Where a finger rests on the scrub bar of a film from TorBox is fetched before it lets go.
    let ahead = tracker.stored.clone().map(|stored| {
        let app = shared.app.clone();
        let len = stored.file.coverage().total_bytes;
        let gone = stored.file.clone();
        media::ScrubAhead::new(
            manifest.clone(),
            len,
            move |to, landing| {
                stored.file.landing(&landing.ranges);
                app.diag
                    .engine_event(conn_id, "scrub_ahead", landing.detail(to));
            },
            move || gone.landing(&[]),
        )
    });
    let inbox = Arc::new(Inbox {
        m: Mutex::new(Requests {
            ahead,
            ..Requests::default()
        }),
        cv: Condvar::new(),
    });
    // The player hears when it is the film that is late, once it has asked to.
    let wants_waits = Arc::new(AtomicBool::new(false));
    src.tell_waits({
        let (out, wants) = (w.clone(), wants_waits.clone());
        let inbox = Arc::downgrade(&inbox);
        Box::new(move || {
            let outage = inbox.upgrade().and_then(|i| i.lock().outage.take());
            let outage = outage.map(|saved| ServerMsg::Outage { saved });
            let waits = wants.load(Ordering::Relaxed).then_some(ServerMsg::Waiting);
            let mut out = out.clone();
            for msg in outage.iter().chain(&waits) {
                if protocol::write_server(&mut out, msg).is_err() {
                    return;
                }
            }
            let _ = out.flush();
        })
    });
    let reader = {
        let inbox = inbox.clone();
        let src = src.clone();
        std::thread::Builder::new()
            .name("core-engine-requests".into())
            .spawn(move || requests(r, &inbox, src.as_ref(), &wants_waits))
            .map_err(Error::Io)?
    };
    let res = send(
        shared,
        conn_id,
        &mut w,
        &mut media,
        &inbox,
        &mut tracker,
        &src,
    );
    // Any sound decoders went with `send`: their children are reaped by now.
    // The request reader ends with the socket.
    shared.app.diag.engine_upstream(conn_id, src.stats());
    src.cancel();
    // What the cache now holds of the film.
    if let Some(stored) = &tracker.stored {
        shared
            .app
            .diag
            .engine_cache_after(conn_id, stored.file.coverage());
    }
    let _ = sock.shutdown(Shutdown::Both);
    let _ = reader.join();
    // `send` fails only on the socket (the player left mid-write); the film itself is fine.
    res
}

/// Reads the player's requests until it closes or the connection breaks.
fn requests(
    mut r: BufReader<TcpStream>,
    inbox: &Inbox,
    src: &dyn ByteSource,
    wants_waits: &AtomicBool,
) {
    let mut outage = None;
    loop {
        let msg = protocol::read_client(&mut r);
        let mut interrupt = false;
        let mut cancel = false;
        {
            let mut q = inbox.lock();
            match msg {
                Ok(ClientMsg::Seek { gen, to }) => {
                    q.seek = Some((gen, to, Ask::Seek));
                    q.reread = None;
                    if let Some(a) = &q.ahead {
                        a.cancel();
                    }
                    interrupt = true;
                }
                Ok(ClientMsg::Scrub { gen, to }) => {
                    q.seek = Some((gen, to, Ask::Scrub));
                    q.reread = None;
                    if let Some(a) = &q.ahead {
                        a.hint(to);
                    }
                    interrupt = true;
                }
                Ok(ClientMsg::SeekExact { gen, to }) => {
                    q.seek = Some((gen, to, Ask::Exact));
                    q.reread = None;
                    if let Some(a) = &q.ahead {
                        a.cancel();
                    }
                    interrupt = true;
                }
                // Advice only: no answer, no generation, the stream untouched.
                Ok(ClientMsg::ScrubHint { to }) => {
                    if let Some(a) = &q.ahead {
                        a.hint(to);
                    }
                    continue;
                }
                Ok(ClientMsg::Reread {
                    gen,
                    to,
                    only,
                    after,
                }) => {
                    q.seek = Some((gen, to, Ask::Seek));
                    q.reread = Some(Reread { only, after });
                    if let Some(a) = &q.ahead {
                        a.cancel();
                    }
                    interrupt = true;
                }
                Ok(ClientMsg::ViewerAt { at, moving }) => {
                    src.viewer_at(at, moving);
                    let saved = src.outage();
                    if saved == outage {
                        continue;
                    }
                    outage = saved;
                    q.outage = Some(saved);
                }
                Ok(ClientMsg::TellWaits) => wants_waits.store(true, Ordering::Relaxed),
                Ok(ClientMsg::HeadStartIdle(idle)) => q.head_start_idle = idle,
                Ok(ClientMsg::Select { tracks }) => q.select = Some(tracks),
                Ok(ClientMsg::Transform { track, kind }) => q.transforms.push((track, kind)),
                Ok(ClientMsg::Ack { received }) => {
                    let newer = q.ack.is_none_or(|(r, _)| received > r);
                    if newer {
                        q.ack = Some((received, Instant::now()));
                    }
                }
                Ok(ClientMsg::Open { .. }) | Ok(ClientMsg::Close) | Err(_) => {
                    q.closed = true;
                    q.ahead = None;
                    cancel = true;
                }
            }
        }
        if cancel {
            src.cancel();
            inbox.cv.notify_all();
            return;
        }
        if interrupt {
            src.interrupt();
        }
        inbox.cv.notify_all();
    }
}

/// Streams packets, looking at the inbox between every two, and only while the window has
/// room (`pace`).
fn send(
    shared: &Shared,
    conn_id: u64,
    w: &mut Out,
    media: &mut Media,
    inbox: &Arc<Inbox>,
    tracker: &mut Tracker,
    src: &Source,
) -> Result<()> {
    let mut gen = 0u64;
    let mut changes = Changes::new({
        let inbox = Arc::downgrade(inbox);
        Arc::new(move || {
            if let Some(inbox) = inbox.upgrade() {
                inbox.lock().pcm_ready = true;
                inbox.cv.notify_all();
            }
        })
    });
    // This session's media payload bytes, for `/api/v2/cache`: one relaxed add a packet.
    let media_bytes = tracker.guard.media_bytes();
    let mut streaming = false;
    // After an exact seek: the pictures still to leave out.
    let mut thin: Option<Thin> = None;
    // After a REREAD: the tracks sent until it has caught up.
    let mut reread: Option<Reread> = None;
    // The furthest file position read in the current stream: a REREAD carries it on past
    // there, the player having kept everything up to it.
    let mut read_upto = 0u64;
    let mut pace = pace::Pace::new(shared.window, Instant::now());
    // Counted locally, added to the shared stats now and then.
    let mut local = Stats::default();
    let flush_stats = |local: &mut Stats| {
        shared
            .app
            .diag
            .engine_progress(conn_id, local.seeks, local.scrubs);
        let mut s = shared.stats();
        s.bytes_out += local.bytes_out;
        s.packets_out += local.packets_out;
        s.window_waits += local.window_waits;
        s.seeks += local.seeks;
        s.scrubs += local.scrubs;
        s.thinned += local.thinned;
        s.thinned_bytes += local.thinned_bytes;
        s.transforms += local.transforms;
        s.dovi_rpus += local.dovi_rpus;
        s.dovi_el_dropped += local.dovi_el_dropped;
        s.pcm_decoders += local.pcm_decoders;
        s.pcm_packets += local.pcm_packets;
        s.max_in_flight = s.max_in_flight.max(local.max_in_flight);
        for (t, (p, b)) in local.by_track.drain() {
            let e = s.by_track.entry(t).or_default();
            e.0 += p;
            e.1 += b;
        }
        local.bytes_out = 0;
        local.packets_out = 0;
        local.window_waits = 0;
        local.seeks = 0;
        local.scrubs = 0;
        local.thinned = 0;
        local.thinned_bytes = 0;
        local.transforms = 0;
        local.dovi_rpus = 0;
        local.dovi_el_dropped = 0;
        local.pcm_decoders = 0;
        local.pcm_packets = 0;
    };
    let res = (|| -> Result<()> {
        loop {
            let (seek, select, transforms, pcm_ready, rereads, outage) = {
                let mut q = inbox.lock();
                if let Some((n, at)) = q.ack.take() {
                    pace.ack(n, at);
                }
                let blocked = streaming && !pace.open();
                if !q.asked() && (!streaming || blocked) {
                    // Nothing to send, or no room: what is gathered goes out (the player
                    // can't acknowledge bytes still here), then wait for a request or an ACK.
                    drop(q);
                    w.flush()?;
                    if blocked {
                        local.window_waits += 1;
                    }
                    flush_stats(&mut local);
                    q = inbox.lock();
                    while !q.asked() && (!blocked || q.ack.is_none()) {
                        q = inbox.cv.wait(q).unwrap_or_else(|p| p.into_inner());
                    }
                    if !q.asked() {
                        continue; // an ACK: room again, perhaps
                    }
                }
                if q.closed {
                    drop(q);
                    w.flush()?;
                    return Ok(());
                }
                if q.head_start_idle {
                    // Flush before releasing the playback gate. Keep the demuxer,
                    // transforms and flow window intact, including any pending ACK.
                    drop(q);
                    w.flush()?;
                    flush_stats(&mut local);
                    q = inbox.lock();
                    if q.head_start_idle && !q.closed {
                        src.reads_as(Who::Ready);
                        tracker.guard.head_start_idle(true);
                        shared
                            .app
                            .diag
                            .engine_event(conn_id, "prewarm_idle", String::new());
                        while q.head_start_idle && !q.closed {
                            q = inbox.cv.wait(q).unwrap_or_else(|p| p.into_inner());
                        }
                        if !q.closed {
                            src.reads_as(Who::Watching);
                            tracker.guard.head_start_idle(false);
                            shared.app.diag.engine_event(
                                conn_id,
                                "prewarm_takeover",
                                String::new(),
                            );
                            tracker.last = None;
                        }
                    }
                    continue;
                }
                let pcm_ready = std::mem::take(&mut q.pcm_ready);
                (
                    q.seek.take(),
                    q.select.take(),
                    std::mem::take(&mut q.transforms),
                    pcm_ready,
                    q.reread.take(),
                    q.outage.take(),
                )
            };
            if let Some(saved) = outage {
                let n = protocol::write_server(w, &ServerMsg::Outage { saved })? as u64;
                w.flush()?;
                pace.sent_bytes(n, Instant::now());
                local.bytes_out += n;
            }
            for (track, kind) in transforms {
                match changes.add(media, track, kind) {
                    Ok(()) => local.transforms += 1,
                    Err(e) => error(w, gen, &e, &mut local, &mut pace)?,
                }
            }
            if let Some(tracks) = select {
                media.select(&tracks);
                changes.keep_only(&tracks);
            }
            if seek.is_some() {
                tracker.seeked();
                thin = None;
                // A REREAD re-reads at least to where this stream got (the player keeps what
                // it was sent of it, in flight too).
                reread = rereads.map(|mut r| {
                    r.after = r.after.max(read_upto);
                    r
                });
                read_upto = reread.as_ref().map_or(0, |r| r.after);
                // What the decoders still hold belongs before the seek.
                changes.restart();
            }
            if pcm_ready && streaming && seek.is_none() {
                // Sound decoded since: it goes now, whatever the window says (it is what
                // was read within it, coming out a little later).
                for p in changes.ready(&mut local) {
                    put(w, gen, &p, &mut pace, &mut local, &media_bytes)?;
                }
            }
            if let Some((g, to, Ask::Scrub)) = seek {
                gen = g;
                local.scrubs += 1;
                // The answer and its one picture go at once, whatever the window says, and
                // then nothing: the player is still dragging, or will seek when it lets go.
                streaming = false;
                src.reads_as(Who::Dragging);
                let before = tracker.figures(src);
                let t0 = Instant::now();
                match media.scrub(to) {
                    Ok((kf, frame)) => {
                        let wait_ms = t0.elapsed().as_millis() as u64;
                        let (msg, detail) = seek_response(
                            gen,
                            to,
                            kf,
                            wait_ms,
                            before,
                            tracker.figures(src),
                            tracker.stored.as_ref().map(|s| s.file.coverage()),
                        );
                        shared.app.diag.engine_event(conn_id, "scrub", detail);
                        let mut n = protocol::write_server(w, &msg)? as u64;
                        match frame {
                            Some(mut p) => {
                                changes.video(&mut p, &mut local);
                                let m = protocol::write_packet(w, gen, &p)? as u64;
                                media_bytes.fetch_add(p.data.len() as u64, Ordering::Relaxed);
                                local.packets_out += 1;
                                let e = local.by_track.entry(p.track).or_default();
                                e.0 += 1;
                                e.1 += m;
                                n += m;
                            }
                            None => n += protocol::write_server(w, &ServerMsg::Eof { gen })? as u64,
                        }
                        w.flush()?;
                        pace.sent_bytes(n, Instant::now());
                        local.max_in_flight = local.max_in_flight.max(pace.in_flight());
                        local.bytes_out += n;
                    }
                    Err(e) => error(w, gen, &e, &mut local, &mut pace)?,
                }
                flush_stats(&mut local);
                continue;
            }
            if let Some((g, to, ask)) = seek {
                gen = g;
                local.seeks += 1;
                src.reads_as(Who::Watching);
                let before = tracker.figures(src);
                let t0 = Instant::now();
                match media.seek(to) {
                    Ok(kf) => {
                        let wait_ms = t0.elapsed().as_millis() as u64;
                        let (msg, detail) = seek_response(
                            gen,
                            to,
                            kf,
                            wait_ms,
                            before,
                            tracker.figures(src),
                            tracker.stored.as_ref().map(|s| s.file.coverage()),
                        );
                        shared.app.diag.engine_event(conn_id, "seek", detail);
                        if ask == Ask::Exact && to > kf {
                            thin = Thin::new(media, to);
                        }
                        // The answer never waits for the window, and goes out at once.
                        let n = protocol::write_server(w, &msg)? as u64;
                        w.flush()?;
                        pace.sent_bytes(n, Instant::now());
                        local.bytes_out += n;
                        streaming = true;
                    }
                    Err(Error::Cancelled) => {
                        let q = inbox.lock();
                        if q.seek.is_some() || q.closed {
                            continue;
                        }
                        drop(q);
                        error(w, gen, &Error::Cancelled, &mut local, &mut pace)?;
                        streaming = false;
                    }
                    Err(e) => {
                        error(w, gen, &e, &mut local, &mut pace)?;
                        streaming = false;
                    }
                }
                // Seeks are rare: counted where everyone sees them at once.
                flush_stats(&mut local);
                continue;
            }
            if !streaming || !pace.open() {
                continue;
            }
            match media.read() {
                Ok(p) => {
                    read_upto = read_upto.max(p.pos);
                    tracker.packet(&p);
                    if let Some(r) = &reread {
                        let mut done = false;
                        let skip = r.skips(&p, &mut done);
                        if done {
                            reread = None;
                        }
                        if skip {
                            continue;
                        }
                    }
                    if let Some(t) = &thin {
                        let mut done = false;
                        let skip = t.skips(&p, &mut done);
                        if done {
                            thin = None;
                        }
                        if skip {
                            local.thinned += 1;
                            local.thinned_bytes += p.data.len() as u64;
                            continue;
                        }
                    }
                    for p in changes.pass(p, &mut local) {
                        put(w, gen, &p, &mut pace, &mut local, &media_bytes)?;
                    }
                    if local.packets_out >= 256 {
                        flush_stats(&mut local);
                    }
                }
                Err(Error::Eof) => {
                    // The decoders' last sound first.
                    for p in changes.finish(&mut local) {
                        put(w, gen, &p, &mut pace, &mut local, &media_bytes)?;
                    }
                    let n = protocol::write_server(w, &ServerMsg::Eof { gen })? as u64;
                    pace.sent_bytes(n, Instant::now());
                    local.bytes_out += n;
                    streaming = false;
                }
                Err(Error::Cancelled) => {
                    let q = inbox.lock();
                    if q.seek.is_some() || q.closed {
                        continue;
                    }
                    drop(q);
                    error(w, gen, &Error::Cancelled, &mut local, &mut pace)?;
                    streaming = false;
                }
                Err(e) => {
                    error(w, gen, &e, &mut local, &mut pace)?;
                    streaming = false;
                }
            }
        }
    })();
    flush_stats(&mut local);
    res
}

/// Give diagnostics and the player the same per-reader cache result. Shared
/// upstream traffic from another viewer cannot turn a hit into a miss.
fn seek_response(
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

/// Writes one packet and counts it.
fn put(
    w: &mut Out,
    gen: u64,
    p: &Packet,
    pace: &mut pace::Pace,
    local: &mut Stats,
    media_bytes: &AtomicU64,
) -> Result<()> {
    let n = protocol::write_packet(w, gen, p)? as u64;
    media_bytes.fetch_add(p.data.len() as u64, Ordering::Relaxed);
    pace.sent_bytes(n, Instant::now());
    local.max_in_flight = local.max_in_flight.max(pace.in_flight());
    local.bytes_out += n;
    local.packets_out += 1;
    let e = local.by_track.entry(p.track).or_default();
    e.0 += 1;
    e.1 += n;
    Ok(())
}

/// The tracks one connection sends changed, and what changes them.
struct Changes {
    /// Video tracks sent as Dolby Vision 8.1, each with its converter.
    dovi: HashMap<TrackId, P7ToP81>,
    /// Sound tracks sent as PCM, with the most channels each may have; their decoders, made
    /// at the first packet after each seek.
    pcm: HashMap<TrackId, (Track, u16)>,
    decoders: HashMap<TrackId, PcmDecoder>,
    /// Decoders that failed since the last seek: that sound is left out until the next.
    broken: HashSet<TrackId>,
    wake: Wake,
}

/// How long the end of a film waits for a decoder's last sound.
const PCM_DRAIN: Duration = Duration::from_secs(5);

impl Changes {
    fn new(wake: Wake) -> Changes {
        Changes {
            dovi: HashMap::new(),
            pcm: HashMap::new(),
            decoders: HashMap::new(),
            broken: HashSet::new(),
            wake,
        }
    }

    fn add(&mut self, media: &Media, track: TrackId, kind: Transform) -> Result<()> {
        let t = media
            .manifest
            .info
            .track(track)
            .filter(|t| kind.applies(t))
            .ok_or_else(|| Error::unsupported(format!("can't change track {track} so")))?;
        match kind {
            Transform::DoviP81 => {
                // Annex B when the track has no hvcC to say otherwise.
                let len = nal::parse_hvcc(&t.private).map_or(0, |h| h.length_size);
                self.dovi.entry(track).or_insert_with(|| P7ToP81::new(len));
            }
            Transform::AudioPcm | Transform::AudioPcmMax(_) => {
                if !audio_decode::available() {
                    return Err(Error::unsupported("no ffmpeg to decode sound with"));
                }
                let max = kind.max_channels().unwrap_or(8);
                self.pcm.insert(track, (t.clone(), max));
            }
        }
        Ok(())
    }

    /// After a seek: the decoders start again from the next packet.
    fn restart(&mut self) {
        self.decoders.clear();
        self.broken.clear();
    }

    /// Only these tracks are sent now: other decoders go.
    fn keep_only(&mut self, tracks: &[TrackId]) {
        self.decoders.retain(|t, _| tracks.contains(t));
    }

    fn video(&mut self, p: &mut Packet, local: &mut Stats) {
        if let Some(f) = self.dovi.get_mut(&p.track) {
            let (c, e) = (f.converted, f.el_dropped);
            f.convert(&mut p.data);
            local.dovi_rpus += f.converted - c;
            local.dovi_el_dropped += f.el_dropped - e;
        }
    }

    /// What goes out for packet `p`: itself, changed or not, or for a decoded track the PCM
    /// made so far.
    fn pass(&mut self, mut p: Packet, local: &mut Stats) -> Vec<Packet> {
        let Some((t, max)) = self.pcm.get(&p.track) else {
            self.video(&mut p, local);
            return vec![p];
        };
        if self.broken.contains(&p.track) {
            return Vec::new();
        }
        if !self.decoders.contains_key(&p.track) {
            match PcmDecoder::start(t, *max, p.pts, self.wake.clone()) {
                Ok(d) => {
                    local.pcm_decoders += 1;
                    self.decoders.insert(p.track, d);
                }
                Err(_) => {
                    self.broken.insert(p.track);
                    return Vec::new();
                }
            }
        }
        let d = self.decoders.get_mut(&p.track).expect("just made");
        if d.feed(&p).is_err() {
            let id = p.track;
            self.decoders.remove(&id);
            self.broken.insert(id);
            return Vec::new();
        }
        let out = d.take();
        local.pcm_packets += out.len() as u64;
        out
    }

    /// PCM every decoder has ready.
    fn ready(&mut self, local: &mut Stats) -> Vec<Packet> {
        let mut out = Vec::new();
        for d in self.decoders.values_mut() {
            out.extend(d.take());
        }
        local.pcm_packets += out.len() as u64;
        out
    }

    /// The end of the film: the rest of every decoder's sound, then they go.
    fn finish(&mut self, local: &mut Stats) -> Vec<Packet> {
        let mut out = Vec::new();
        for (_, mut d) in self.decoders.drain() {
            out.extend(d.finish(PCM_DRAIN));
        }
        out.sort_by_key(|p| p.pts);
        local.pcm_packets += out.len() as u64;
        out
    }
}

fn error(w: &mut Out, gen: u64, e: &Error, local: &mut Stats, pace: &mut pace::Pace) -> Result<()> {
    let n = protocol::write_server(
        w,
        &ServerMsg::Error {
            gen,
            code: ErrCode::from_error(e),
            message: e.to_string(),
        },
    )? as u64;
    w.flush()?;
    pace.sent_bytes(n, Instant::now());
    local.bytes_out += n;
    Ok(())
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
            let (msg, detail) = seek_response(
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
