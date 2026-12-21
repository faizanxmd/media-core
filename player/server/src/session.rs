//! Per-connection `core://` streaming session: handshake, request inbox, flow-controlled
//! packet sender, exact-seek thinning, REREAD filtering, and prewarm handoff.

use crate::activity::{self, PlaybackGuard, StreamKind};
use crate::auth::{self, home_addr};
use crate::diag;
use crate::flow;
use crate::media::{self, Media, Warmth};
use crate::thumbs_capture;
use crate::torbox;
use crate::transform::Changes;
use crate::{features, Conn, Shared, Stats, Target, HELLO_TIMEOUT, WRITE_BUFFER};
use coreplayer::codec::{RefCheck, Transform};
use coreplayer::io::{CachedFile, ReadTier, Source};
use coreplayer::media::{Packet, TrackId};
use coreplayer::stream::proto::{self, ClientMsg, ErrCode, ServerMsg};
use coreplayer::{Error, Result, Us};
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TRACK_EVERY: Duration = Duration::from_millis(500);

struct Tracker {
    guard: PlaybackGuard,
    activity: activity::ActivityGate,
    key: String,
    cached: Option<Arc<CachedFile>>,
    start_offset: Option<u64>,
    last: Option<Instant>,
    thumbs: Option<thumbs_capture::Session>,
}

impl Tracker {
    fn packet(&mut self, p: &Packet) {
        if let Some(t) = &mut self.thumbs {
            t.packet(p);
        }
        if self.last.is_some_and(|t| t.elapsed() < TRACK_EVERY) {
            return;
        }
        self.start_offset.get_or_insert(p.pos);
        self.last = Some(Instant::now());
        self.guard
            .update_position(Some(p.pts.0 / 1000), Some(p.pos));
        if let Some(cf) = &self.cached {
            let at = self
                .activity
                .min_play_offset_for_file(&self.key)
                .unwrap_or(p.pos);
            cf.set_play_pos(at);
        }
    }

    fn seeked(&mut self) {
        if let Some(t) = &mut self.thumbs {
            t.seeked();
        }
        self.start_offset = None;
        self.last = None;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    Seek,
    Scrub,
    Exact,
}

/// Drops non-reference pictures before an exact seek target that nothing refers to.
struct Thin {
    track: TrackId,
    check: RefCheck,
    length_size: usize,
    until: Us,
}

impl Thin {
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

struct Reread {
    only: Vec<TrackId>,
    after: u64,
}

impl Reread {
    fn skips(&self, p: &Packet, done: &mut bool) -> bool {
        if p.pos > self.after {
            *done = true;
            return false;
        }
        !self.only.contains(&p.track)
    }
}

#[derive(Default)]
struct Requests {
    prewarm_idle: bool,
    seek: Option<(u64, Us, Ask)>,
    reread: Option<Reread>,
    select: Option<Vec<TrackId>>,
    ack: Option<(u64, Instant)>,
    transforms: Vec<(TrackId, Transform)>,
    pcm_ready: bool,
    closed: bool,
    ahead: Option<media::ScrubAhead>,
}

impl Requests {
    fn asked(&self) -> bool {
        self.prewarm_idle
            || self.seek.is_some()
            || self.select.is_some()
            || !self.transforms.is_empty()
            || self.pcm_ready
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
        let worth = !matches!(e, Error::Io(_) | Error::Cancelled | Error::Eof)
            && !e.to_string().contains("not allowed")
            && !e.to_string().contains("not a core-stream client");
        if worth {
            let what = gone
                .map(|c| match c.film {
                    Some(f) => f.to_string_lossy().into_owned(),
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
    coreplayer::stream::set_keepalive(sock);
    sock.set_read_timeout(Some(HELLO_TIMEOUT))?;
    let mut r = BufReader::new(sock.try_clone()?);
    let mut w = BufWriter::with_capacity(WRITE_BUFFER, sock.try_clone()?);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != proto::MAGIC {
        return Err(Error::malformed("not a core-stream client"));
    }
    w.write_all(proto::MAGIC)?;
    let (path, auth, attempt) = match proto::read_client(&mut r)? {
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
    let refuse = |w: &mut BufWriter<TcpStream>, e: Error| -> Result<()> {
        shared.stats().refused += 1;
        proto::write_server(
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
    let target = match shared.target(&path) {
        Ok(t) => t,
        Err(e) => return refuse(&mut w, e),
    };
    let app = &shared.app;
    let (mut media, remote_src, mut tracker, cache_note, mut start) = match target {
        Target::Cloud(tid, fid) => {
            let Some(tb) = app.torbox.as_ref() else {
                return refuse(&mut w, Error::Refused("TorBox is not configured".into()));
            };
            let known = app.library.cloud_file(tid, fid).ok().flatten();
            let (key, label) = match &known {
                Some(f) => (f.file_id.clone(), f.label.clone()),
                None => {
                    let name = tb
                        .file_identity(tid, fid)
                        .map(|(_, _, n)| n)
                        .unwrap_or_default();
                    (torbox::stream_key(tid, fid), name)
                }
            };
            let guard = app
                .activity
                .register(StreamKind::CloudCore, key.clone(), label, device);
            let source_at = Instant::now();
            let (src, cf, cache_key) = match tb.open_cached_or_direct_source(
                app.cache.as_ref(),
                tid,
                fid,
                ReadTier::Playback,
            ) {
                Ok(s) => s,
                Err(e) => return refuse(&mut w, e),
            };
            let mut start = diag::Start {
                kind: "cloud_core",
                session: guard.session_id(),
                media_bytes: Some(guard.media_bytes()),
                cached: Some(cf.is_some()),
                upstream: diag::Upstream::of(&src),
                cache_before: cf.as_ref().map(|c| c.coverage()),
                ..Default::default()
            };
            let note = match (&known, &cf, cache_key) {
                (Some(f), Some(cf), Some(ck)) => Some((f.file_id.clone(), ck, cf.clone())),
                _ => None,
            };
            let tracker = Tracker {
                guard,
                activity: app.activity.clone(),
                key,
                cached: cf,
                start_offset: None,
                last: None,
                thumbs: None,
            };
            match shared
                .remote
                .take(&torbox::stream_key(tid, fid), src.clone())
            {
                Ok((m, warmth)) => {
                    match warmth {
                        Warmth::Forked => shared.stats().opens_forked += 1,
                        _ => shared.stats().opens_cold += 1,
                    }
                    start.warmth = warmth.name();
                    start.source_ms = Some(source_at.elapsed().as_millis() as u64);
                    let thumbs = note.as_ref().and_then(|(file_id, _, _)| {
                        let man = &m.manifest;
                        let len = src.len().unwrap_or(0);
                        app.thumb_capture
                            .session(file_id, &man.info, &man.keyframes, len)
                    });
                    let tracker = Tracker { thumbs, ..tracker };
                    (m, Some(src), tracker, note, start)
                }
                Err(e) => {
                    src.cancel();
                    return refuse(&mut w, e);
                }
            }
        }
        Target::Local(film) => {
            if let Some(entry) = shared.conns().get_mut(&conn_id) {
                entry.film = Some(film.clone());
            }
            let rel = film
                .strip_prefix(&shared.root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let label = rel.rsplit('/').next().unwrap_or("").to_string();
            let guard = app
                .activity
                .register(StreamKind::LocalCore, rel.clone(), label, device);
            let (media, warmth) = match shared.cache.take(&film) {
                Ok(m) => m,
                Err(e) => return refuse(&mut w, e),
            };
            match warmth {
                Warmth::Hot => shared.stats().opens_hot += 1,
                Warmth::Forked => shared.stats().opens_forked += 1,
                Warmth::Cold => shared.stats().opens_cold += 1,
            }
            let start = diag::Start {
                kind: "local_core",
                session: guard.session_id(),
                media_bytes: Some(guard.media_bytes()),
                warmth: warmth.name(),
                ..Default::default()
            };
            let tracker = Tracker {
                guard,
                activity: app.activity.clone(),
                key: rel,
                cached: None,
                start_offset: None,
                last: None,
                thumbs: None,
            };
            (media, None, tracker, None, start)
        }
    };
    let manifest = media.manifest.clone();
    let n = proto::write_server(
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

    let ahead = tracker.cached.clone().map(|cf| {
        let app = shared.app.clone();
        let len = cf.coverage().total_bytes;
        let gone = cf.clone();
        media::ScrubAhead::new(
            manifest.clone(),
            len,
            move |to, landing| {
                cf.prefetch_landing(&landing.ranges);
                app.diag
                    .engine_event(conn_id, "scrub_ahead", landing.detail(to));
            },
            move || gone.cancel_landing(),
        )
    });
    let inbox = Arc::new(Inbox {
        m: Mutex::new(Requests {
            ahead,
            ..Requests::default()
        }),
        cv: Condvar::new(),
    });
    let reader = {
        let inbox = inbox.clone();
        let remote_for_req = remote_src.clone();
        std::thread::Builder::new()
            .name("core-engine-requests".into())
            .spawn(move || requests(r, &inbox, remote_for_req))
            .map_err(Error::Io)?
    };
    let res = send(
        shared,
        conn_id,
        &mut w,
        &mut media,
        &inbox,
        &mut tracker,
        remote_src.as_ref(),
    );
    if let Some(src) = &remote_src {
        shared.app.diag.engine_upstream(conn_id, src.stats());
        src.cancel();
    }
    if let Some((file_id, cache_key, cf)) = cache_note {
        let cov = cf.coverage();
        shared.app.diag.engine_cache_after(conn_id, cov);
        let held = cov.cached_bytes as i64;
        let _ = app.library.upsert_sparse_cache(&file_id, &cache_key, held);
        app.markers.nudge();
    } else if let Some(cf) = &tracker.cached {
        shared.app.diag.engine_cache_after(conn_id, cf.coverage());
    }
    let _ = sock.shutdown(Shutdown::Both);
    let _ = reader.join();
    if remote_src.is_none() {
        shared.cache.give_back(media);
    }
    res
}

fn requests(mut r: BufReader<TcpStream>, inbox: &Inbox, remote: Option<Source>) {
    loop {
        let msg = proto::read_client(&mut r);
        let mut interrupt_remote = false;
        let mut cancel_remote = false;
        {
            let mut q = inbox.lock();
            match msg {
                Ok(ClientMsg::Seek { gen, to }) => {
                    q.seek = Some((gen, to, Ask::Seek));
                    q.reread = None;
                    if let Some(a) = &q.ahead {
                        a.cancel();
                    }
                    interrupt_remote = true;
                }
                Ok(ClientMsg::Scrub { gen, to }) => {
                    q.seek = Some((gen, to, Ask::Scrub));
                    q.reread = None;
                    if let Some(a) = &q.ahead {
                        a.hint(to);
                    }
                    interrupt_remote = true;
                }
                Ok(ClientMsg::SeekExact { gen, to }) => {
                    q.seek = Some((gen, to, Ask::Exact));
                    q.reread = None;
                    if let Some(a) = &q.ahead {
                        a.cancel();
                    }
                    interrupt_remote = true;
                }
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
                    interrupt_remote = true;
                }
                Ok(ClientMsg::PrewarmIdle(idle)) => q.prewarm_idle = idle,
                Ok(ClientMsg::Select { tracks }) => q.select = Some(tracks),
                Ok(ClientMsg::Transform { track, kind }) => q.transforms.push((track, kind)),
                Ok(ClientMsg::Ack { received }) => {
                    if q.ack.is_none_or(|(r, _)| received > r) {
                        q.ack = Some((received, Instant::now()));
                    }
                }
                Ok(ClientMsg::Open { .. }) | Ok(ClientMsg::Close) | Err(_) => {
                    q.closed = true;
                    q.ahead = None;
                    cancel_remote = true;
                }
            }
        }
        if cancel_remote {
            if let Some(ref src) = remote {
                coreplayer::io::ByteSource::cancel(src.as_ref());
            }
            inbox.cv.notify_all();
            return;
        }
        if interrupt_remote {
            if let Some(ref src) = remote {
                coreplayer::io::ByteSource::interrupt(src.as_ref());
            }
        }
        inbox.cv.notify_all();
    }
}

fn send(
    shared: &Shared,
    conn_id: u64,
    w: &mut BufWriter<TcpStream>,
    media: &mut Media,
    inbox: &Arc<Inbox>,
    tracker: &mut Tracker,
    remote_src: Option<&Source>,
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
    let media_bytes = tracker.guard.media_bytes();
    let mut streaming = false;
    let mut thin: Option<Thin> = None;
    let mut reread: Option<Reread> = None;
    let mut read_upto = 0u64;
    let mut flow = flow::Flow::new(shared.window, Instant::now());
    let mut local = Stats::default();
    let flush_stats = |local: &mut Stats| {
        shared
            .app
            .diag
            .engine_progress(conn_id, local.seeks, local.scrubs);
        shared.stats().merge_delta(std::mem::take(local));
    };
    let res = (|| -> Result<()> {
        loop {
            let (seek, select, transforms, pcm_ready, rereads) = {
                let mut q = inbox.lock();
                if let Some((n, at)) = q.ack.take() {
                    flow.ack(n, at);
                }
                let blocked = streaming && !flow.open();
                if !q.asked() && (!streaming || blocked) {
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
                        continue;
                    }
                }
                if q.closed {
                    drop(q);
                    w.flush()?;
                    return Ok(());
                }
                if q.prewarm_idle {
                    drop(q);
                    w.flush()?;
                    flush_stats(&mut local);
                    q = inbox.lock();
                    if q.prewarm_idle && !q.closed {
                        if let Some(src) = remote_src {
                            src.yield_read_ahead();
                        }
                        if let (Some(cf), Some(offset)) = (&tracker.cached, tracker.start_offset) {
                            cf.set_resume_pos(Some(offset));
                        }
                        tracker.guard.prewarm_idle(true);
                        shared
                            .app
                            .diag
                            .engine_event(conn_id, "prewarm_idle", String::new());
                        while q.prewarm_idle && !q.closed {
                            q = inbox.cv.wait(q).unwrap_or_else(|p| p.into_inner());
                        }
                        if !q.closed {
                            tracker.guard.prewarm_idle(false);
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
                )
            };
            for (track, kind) in transforms {
                match changes.add(media, track, kind) {
                    Ok(()) => local.transforms += 1,
                    Err(e) => error(w, gen, &e, &mut local, &mut flow)?,
                }
            }
            if let Some(tracks) = select {
                media.select(&tracks);
                changes.keep_only(&tracks);
            }
            if seek.is_some() {
                tracker.seeked();
                thin = None;
                reread = rereads.map(|mut r| {
                    r.after = r.after.max(read_upto);
                    r
                });
                read_upto = reread.as_ref().map_or(0, |r| r.after);
                changes.restart();
            }
            if pcm_ready && streaming && seek.is_none() {
                for p in changes.ready(&mut local) {
                    put(w, gen, &p, &mut flow, &mut local, &media_bytes)?;
                }
            }
            if let Some((g, to, Ask::Scrub)) = seek {
                gen = g;
                local.scrubs += 1;
                streaming = false;
                let before_stats = remote_src.map(|s| s.stats());
                let t0 = Instant::now();
                match media.scrub(to) {
                    Ok((kf, frame)) => {
                        let wait_ms = t0.elapsed().as_millis() as u64;
                        let (msg, detail) = seek_response(
                            gen,
                            to,
                            kf,
                            wait_ms,
                            before_stats,
                            remote_src.map(|s| s.stats()),
                            tracker.cached.as_ref().map(|cf| cf.coverage()),
                        );
                        shared.app.diag.engine_event(conn_id, "scrub", detail);
                        let mut n = proto::write_server(w, &msg)? as u64;
                        match frame {
                            Some(mut p) => {
                                changes.video(&mut p, &mut local);
                                let m = proto::write_packet(w, gen, &p)? as u64;
                                media_bytes.fetch_add(p.data.len() as u64, Ordering::Relaxed);
                                local.packets_out += 1;
                                let e = local.by_track.entry(p.track).or_default();
                                e.0 += 1;
                                e.1 += m;
                                n += m;
                            }
                            None => n += proto::write_server(w, &ServerMsg::Eof { gen })? as u64,
                        }
                        w.flush()?;
                        flow.sent_bytes(n, Instant::now());
                        local.max_in_flight = local.max_in_flight.max(flow.in_flight());
                        local.bytes_out += n;
                    }
                    Err(e) => error(w, gen, &e, &mut local, &mut flow)?,
                }
                flush_stats(&mut local);
                continue;
            }
            if let Some((g, to, ask)) = seek {
                gen = g;
                local.seeks += 1;
                let before_stats = remote_src.map(|s| s.stats());
                let t0 = Instant::now();
                match media.seek(to) {
                    Ok(kf) => {
                        let wait_ms = t0.elapsed().as_millis() as u64;
                        let (msg, detail) = seek_response(
                            gen,
                            to,
                            kf,
                            wait_ms,
                            before_stats,
                            remote_src.map(|s| s.stats()),
                            tracker.cached.as_ref().map(|cf| cf.coverage()),
                        );
                        shared.app.diag.engine_event(conn_id, "seek", detail);
                        if ask == Ask::Exact && to > kf {
                            thin = Thin::new(media, to);
                        }
                        let n = proto::write_server(w, &msg)? as u64;
                        w.flush()?;
                        flow.sent_bytes(n, Instant::now());
                        local.bytes_out += n;
                        streaming = true;
                    }
                    Err(Error::Cancelled) => {
                        let q = inbox.lock();
                        if q.seek.is_some() || q.closed {
                            continue;
                        }
                        drop(q);
                        error(w, gen, &Error::Cancelled, &mut local, &mut flow)?;
                        streaming = false;
                    }
                    Err(e) => {
                        error(w, gen, &e, &mut local, &mut flow)?;
                        streaming = false;
                    }
                }
                flush_stats(&mut local);
                continue;
            }
            if !streaming || !flow.open() {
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
                    changes.pass(p, &mut local, |out, local| {
                        put(w, gen, out, &mut flow, local, &media_bytes)
                    })?;
                    if local.packets_out >= 256 {
                        flush_stats(&mut local);
                    }
                }
                Err(Error::Eof) => {
                    for p in changes.finish(&mut local) {
                        put(w, gen, &p, &mut flow, &mut local, &media_bytes)?;
                    }
                    let n = proto::write_server(w, &ServerMsg::Eof { gen })? as u64;
                    flow.sent_bytes(n, Instant::now());
                    local.bytes_out += n;
                    streaming = false;
                }
                Err(Error::Cancelled) => {
                    let q = inbox.lock();
                    if q.seek.is_some() || q.closed {
                        continue;
                    }
                    drop(q);
                    error(w, gen, &Error::Cancelled, &mut local, &mut flow)?;
                    streaming = false;
                }
                Err(e) => {
                    error(w, gen, &e, &mut local, &mut flow)?;
                    streaming = false;
                }
            }
        }
    })();
    flush_stats(&mut local);
    res
}

pub(crate) fn seek_response(
    gen: u64,
    to: Us,
    kf: Us,
    wait_ms: u64,
    before: Option<coreplayer::io::SourceStats>,
    after: Option<coreplayer::io::SourceStats>,
    cached: Option<coreplayer::io::CacheCoverage>,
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

fn put(
    w: &mut BufWriter<TcpStream>,
    gen: u64,
    p: &Packet,
    flow: &mut flow::Flow,
    local: &mut Stats,
    media_bytes: &AtomicU64,
) -> Result<()> {
    let n = proto::write_packet(w, gen, p)? as u64;
    media_bytes.fetch_add(p.data.len() as u64, Ordering::Relaxed);
    let now = flow.needs_mark().then(Instant::now);
    flow.sent_bytes_opt(n, now);
    local.max_in_flight = local.max_in_flight.max(flow.in_flight());
    local.bytes_out += n;
    local.packets_out += 1;
    let e = local.by_track.entry(p.track).or_default();
    e.0 += 1;
    e.1 += n;
    Ok(())
}

fn error(
    w: &mut BufWriter<TcpStream>,
    gen: u64,
    e: &Error,
    local: &mut Stats,
    flow: &mut flow::Flow,
) -> Result<()> {
    let n = proto::write_server(
        w,
        &ServerMsg::Error {
            gen,
            code: ErrCode::from_error(e),
            message: e.to_string(),
        },
    )? as u64;
    w.flush()?;
    flow.sent_bytes(n, Instant::now());
    local.bytes_out += n;
    Ok(())
}
