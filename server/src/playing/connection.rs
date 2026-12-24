//! One player's connection, from hello to goodbye: who may come in, opening the film it wants,
//! and letting go of it.
//!
//! One thread reads what the player asks (`requests`) and another sends (`sending`): a seek is
//! seen between any two packets, so it never waits behind the rest of a stream.

use crate::doors::auth::{self, home_addr};
use crate::journal::link::mbps_towards;
use crate::journal::sending as journal;
use crate::playing::activity::{Over, PlaybackGuard};
use crate::playing::films::{Bytes, Film, Stored, StoredNote};
use crate::playing::landing::{Landing, ScrubAhead};
use crate::playing::media::Media;
use crate::playing::pace::Pace;
use crate::playing::requests::{self, Inbox};
use crate::playing::sending::{error, Out, Sender, SinceSeek};
use crate::playing::shelf::{Key, Warmth};
use crate::playing::transforms::Transforms;
use crate::server::{Conn, Counts, Shared};
use shared::bytes::{Source, Who};
use shared::protocol::{self, ClientMsg, ServerMsg};
use shared::{Error, Result};
use std::io::{BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a new connection may take to say hello and name its film.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// What this server takes beyond the first protocol version: exact seeks and Dolby Vision
/// 8.1 always, decoding sound when ffmpeg is there.
pub fn features() -> u32 {
    let mut f = protocol::FEATURE_SEEK_EXACT
        | protocol::FEATURE_DV_P81
        | protocol::FEATURE_REREAD
        | protocol::FEATURE_HEAD_START_IDLE
        | protocol::FEATURE_SCRUB_HINT
        | protocol::FEATURE_WAITS
        | protocol::FEATURE_VIEWER_AT
        | protocol::FEATURE_WEIGHT;
    if crate::ffmpeg::available() {
        f |= protocol::FEATURE_AUDIO_PCM | protocol::FEATURE_PCM_CHANNELS;
    }
    f
}

pub(crate) fn connection(shared: Arc<Shared>, sock: TcpStream) {
    let id = shared.next.fetch_add(1, Ordering::Relaxed);
    let counts = Counts::default();
    counts.lock().connections += 1;
    if let Ok(sock) = sock.try_clone() {
        let conn = Conn {
            device: None,
            film: String::new(),
            sock,
            counts: counts.clone(),
        };
        shared.conns().insert(id, conn);
    }
    let peer = sock.peer_addr().ok();
    let res = serve(&shared, id, &counts, &sock);
    let journal = &shared.app.journal;
    let how = res.as_ref().map(|_| ()).map_err(|e| e.to_string());
    if shared.log {
        let how = how.as_ref().map_or_else(|e| e.as_str(), |()| "done");
        let peer = peer.map_or_else(|| "someone".to_string(), |p| p.to_string());
        eprintln!("core-engine: {peer} {how}");
    }
    journal.plays.closed(id, how);
    let film = shared.connection_ended(id);
    if let Err(e) = res.as_ref().map_err(Error::to_string) {
        // A player that left, or a stranger refused at the door, isn't a problem worth listing.
        let left = matches!(res, Err(Error::Io(_) | Error::Cancelled | Error::Eof));
        if !left && !e.contains(NOT_ALLOWED) && !e.contains(NOT_A_PLAYER) {
            let name = film.rsplit('/').next().filter(|n| !n.is_empty());
            let name = name.unwrap_or("A stream");
            journal.problems.add("stream", format!("{name}: {e}"));
        }
    }
    let _ = sock.shutdown(Shutdown::Both);
}

const NOT_ALLOWED: &str = "not allowed";
const NOT_A_PLAYER: &str = "not a core-stream client";

fn serve(shared: &Arc<Shared>, conn: u64, counts: &Counts, sock: &TcpStream) -> Result<()> {
    sock.set_nodelay(true)?;
    sock.set_read_timeout(Some(HELLO_TIMEOUT))?;
    let mut r = BufReader::new(sock.try_clone()?);
    let mut out = Out::new(sock.try_clone()?);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != protocol::MAGIC {
        return Err(Error::malformed(NOT_A_PLAYER));
    }
    out.write_all(protocol::MAGIC)?;
    let ClientMsg::Open {
        path,
        auth,
        attempt,
    } = protocol::read_client(&mut r)?
    else {
        return Err(Error::malformed("expected OPEN"));
    };
    let asked_at = Instant::now();
    let app = &shared.app;
    let plays = &app.journal.plays;
    plays.opened(conn, None, &path, &attempt);
    // Apps ask by a title's id: its file says more.
    let known = app.library.local_rel(path.trim_start_matches('/'));
    shared.film_is(conn, known.ok().flatten().unwrap_or_else(|| path.clone()));
    let from = sock.peer_addr()?.ip();
    let opened = who_is_it(shared, conn, &auth, from).and_then(|device| {
        let film = app.film(app.place(&path)?);
        shared.film_is(conn, film.name.clone());
        Opened::new(shared, counts, film, device)
    });
    let Opened {
        from_torbox,
        media,
        src,
        stored,
        guard,
        mut start,
        file_id,
        note: _note,
    } = match opened {
        Ok(opened) => opened,
        Err(e) => {
            counts.lock().refused += 1;
            out.tell(&error(0, &e))?;
            return Err(e);
        }
    };
    let manifest = media.manifest.clone();
    // The keyframes playback reads of a TorBox film also make its scrub strip.
    let pictures = file_id.filter(|_| stored.is_some()).and_then(|id| {
        let (info, size) = (&manifest.info, src.len().unwrap_or(0));
        let capture = &app.scrub.capture;
        capture.session(&id, info, &manifest.keyframes, size)
    });
    let sent = out.tell(&ServerMsg::Manifest {
        info: manifest.info.clone(),
        keyframes: manifest.keyframes.clone(),
        features: features(),
    })?;
    counts.lock().bytes_out += sent + protocol::MAGIC.len() as u64;
    start.open_ms = asked_at.elapsed().as_millis() as u64;
    plays.started(conn, start);
    if let Some(mbps) = mbps_towards(from) {
        plays.note(conn, "server_link", &format!("mbps={mbps}"));
    }
    sock.set_read_timeout(None)?;

    // Where a finger rests on the scrub bar of a film from TorBox is fetched before it lifts.
    let ahead = stored.clone().map(|stored| {
        let (app, file) = (app.clone(), stored.file.clone());
        let fetch = move |to, landing: &Landing| {
            stored.file.landing(&landing.ranges);
            let plays = &app.journal.plays;
            plays.note(conn, "scrub_ahead", &landing.detail(to));
        };
        let size = file.coverage().total_bytes;
        ScrubAhead::new(manifest, size, fetch, move || file.landing(&[]))
    });
    let inbox = Arc::new(Inbox::default());
    tell_waits(&src, &out, &inbox);
    guard.when_deleted({
        let (inbox, src) = (Arc::downgrade(&inbox), src.clone());
        move || {
            if let Some(inbox) = inbox.upgrade() {
                inbox.put(|q| q.deleted = true);
                src.interrupt();
            }
        }
    });
    let reader = {
        let (inbox, src) = (inbox.clone(), src.clone());
        std::thread::Builder::new()
            .name("core-engine-requests".into())
            .spawn(move || requests::read(r, &inbox, &src, ahead))
            .map_err(Error::Io)?
    };
    let sound_ready = {
        let inbox = Arc::downgrade(&inbox);
        move || {
            if let Some(inbox) = inbox.upgrade() {
                inbox.put(|q| q.asked.pcm_ready = true);
            }
        }
    };
    let mut sender = Sender {
        shared: shared.clone(),
        conn,
        counts: counts.clone(),
        out,
        inbox,
        media,
        src: src.clone(),
        from_torbox,
        stored: stored.clone(),
        guard,
        pictures,
        pace: Pace::new(shared.window, Instant::now()),
        transforms: Transforms::new(counts.clone(), Arc::new(sound_ready)),
        since: SinceSeek::default(),
    };
    let res = sender.run();
    plays.let_go(conn, src.stats(), stored.map(|s| s.file.coverage()));
    src.cancel();
    // The request reader ends with the socket.
    let _ = sock.shutdown(Shutdown::Both);
    let _ = reader.join();
    res
}

/// The paired device's id; None for the token or this computer. Refuses everyone else.
fn who_is_it(shared: &Shared, conn: u64, auth: &str, from: IpAddr) -> Result<Option<String>> {
    let who = home_addr(from).then(|| shared.app.auth.check(auth, from));
    let device = match who.flatten() {
        Some(auth::Who::Device(d)) => Some(d.id),
        Some(_) => None,
        None => return Err(Error::Refused(NOT_ALLOWED.into())),
    };
    if let Some(c) = shared.conns().get_mut(&conn) {
        c.device = device.clone();
    }
    let plays = &shared.app.journal.plays;
    plays.from_device(conn, device.clone());
    Ok(device)
}

/// A film, open and ready to be sent.
struct Opened {
    from_torbox: bool,
    /// A TorBox film's v2 file id.
    file_id: Option<String>,
    media: Media,
    src: Source,
    stored: Option<Stored>,
    /// Counts as playing from here on, also while it loads.
    guard: PlaybackGuard,
    /// For the Journal.
    start: journal::Start,
    /// Dropped once the stream has ended, whichever way.
    note: Option<StoredNote>,
}

impl Opened {
    fn new(shared: &Shared, counts: &Counts, film: Film, device: Option<String>) -> Result<Opened> {
        let app = &shared.app;
        let from_torbox = film.place.is_torbox();
        let (key, label) = (film.key.clone(), film.label.clone());
        let gate = &app.activity;
        let guard = gate.register(Over::Protocol, from_torbox, key, label, device);
        let began = Instant::now();
        let key = Key::of(&film.place)?;
        let bytes = app.open(&film.place, Who::Watching)?;
        let note = app.stored_note(&film, &bytes);
        let Bytes { src, stored } = bytes;
        // What the source and the store had before anything was read.
        let upstream = journal::Upstream::of(&src);
        let cache_before = stored.as_ref().map(|s| s.file.coverage());
        let (media, warmth) = shared
            .shelf
            .take(key, src.clone())
            .inspect_err(|_| src.cancel())?;
        match warmth {
            Warmth::Forked => counts.lock().opens_forked += 1,
            Warmth::Cold => counts.lock().opens_cold += 1,
        }
        if let Some(stored) = &stored {
            let man = &media.manifest;
            let pictures = app.scrub.wanted(film.file_id.as_deref());
            stored.indexed(&man.index, man.info.duration, pictures);
        }
        let start = journal::Start {
            kind: Over::Protocol.name(from_torbox),
            session: guard.session_id(),
            media_bytes: Some(guard.media_bytes.clone()),
            open_ms: 0,
            warmth: warmth.name(),
            cached: from_torbox.then_some(stored.is_some()),
            source_ms: Some(began.elapsed().as_millis() as u64),
            upstream,
            cache_before,
        };
        Ok(Opened {
            from_torbox,
            file_id: film.file_id,
            media,
            src,
            stored,
            guard,
            start,
            note,
        })
    }
}

/// While a read of the film waits for bytes that are slow to come, the sender is stuck in it.
/// The player hears from here that it is the film that is late, once it has asked to.
fn tell_waits(src: &Source, out: &Out, inbox: &Arc<Inbox>) {
    let (out, inbox) = (out.clone(), Arc::downgrade(inbox));
    src.tell_waits(Box::new(move || {
        let Some(inbox) = inbox.upgrade() else {
            return;
        };
        let outage = inbox.lock().asked.outage.take();
        let outage = outage.map(|saved| ServerMsg::Outage { saved });
        let wanted = inbox.tell_waits.load(Ordering::Relaxed);
        for msg in outage.iter().chain(&wanted.then_some(ServerMsg::Waiting)) {
            if out.clone().tell(msg).is_err() {
                return;
            }
        }
    }));
}
