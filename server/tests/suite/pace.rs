//! Pace control on the wire: a hand-driven client that ACKs exactly when told, against a
//! real server with the tightest window it allows.

use crate::util;

use server::playing::pace::Window;
use server::Handle;
use shared::protocol::{self, ClientMsg, ServerMsg, ACK_EVERY, WINDOW_FLOOR};
use shared::{Error, Us};
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};
use util::*;

/// The film used: big enough for several windows of the tightest size.
const BIG: &str = "Movies/Dual (2024)/Dual (2024).mkv";

fn tight() -> Window {
    Window {
        min: WINDOW_FLOOR,
        max: WINDOW_FLOOR,
    }
}

fn serve_tight(lib: &Library) -> Handle {
    lib.serve_with(|c| c.window = tight())
}

/// A client speaking the protocol by hand.
struct Raw {
    w: TcpStream,
    r: BufReader<TcpStream>,
    /// Bytes received since the manifest.
    received: u64,
    /// The largest packet frame seen.
    biggest: u64,
}

impl Raw {
    fn open(srv: &Handle, path: &str) -> Raw {
        let sock = TcpStream::connect(srv.addr()).unwrap();
        sock.set_nodelay(true).unwrap();
        let mut w = sock.try_clone().unwrap();
        let mut hello = protocol::MAGIC.to_vec();
        protocol::write_client(
            &mut hello,
            &ClientMsg::Open {
                path: path.into(),
                auth: String::new(),
                attempt: String::new(),
            },
        )
        .unwrap();
        w.write_all(&hello).unwrap();
        let mut r = BufReader::new(sock);
        let mut magic = [0u8; 4];
        r.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, protocol::MAGIC);
        let (m, _) = protocol::read_server(&mut r).unwrap();
        assert!(matches!(m, ServerMsg::Manifest { .. }));
        Raw {
            w,
            r,
            received: 0,
            biggest: 0,
        }
    }

    fn send(&mut self, m: ClientMsg) {
        let mut b = Vec::new();
        protocol::write_client(&mut b, &m).unwrap();
        self.w.write_all(&b).unwrap();
    }

    fn ack(&mut self) {
        let received = self.received;
        self.send(ClientMsg::Ack { received });
    }

    /// The next frame, or None when nothing comes for `quiet`.
    fn next(&mut self, quiet: Duration) -> Option<ServerMsg> {
        self.r.get_ref().set_read_timeout(Some(quiet)).unwrap();
        match protocol::read_server(&mut self.r) {
            Ok((m, n)) => {
                self.received += n as u64;
                if matches!(m, ServerMsg::Packet { .. }) {
                    self.biggest = self.biggest.max(n as u64);
                }
                Some(m)
            }
            Err(Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            Err(e) => panic!("{e}"),
        }
    }

    /// Everything that comes without an ACK, until the server goes quiet.
    fn drain(&mut self) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        while let Some(m) = self.next(Duration::from_millis(300)) {
            out.push(m);
        }
        out
    }

    /// Reads to the end of seek `gen`, ACKing as a real client does; the packets of `gen`.
    fn read_to_eof(&mut self, gen: u64) -> Vec<shared::media::Packet> {
        let mut acked = self.received;
        let mut out = Vec::new();
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < until, "stream of seek {gen} never ended");
            let m = self
                .next(Duration::from_secs(2))
                .expect("the stream stopped (deadlock?)");
            if self.received - acked >= ACK_EVERY {
                self.ack();
                acked = self.received;
            }
            match m {
                ServerMsg::Packet { gen: g, packet } if g == gen => out.push(packet),
                ServerMsg::Eof { gen: g } if g == gen => return out,
                ServerMsg::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
    }
}

fn bytes_of(ms: &[ServerMsg]) -> u64 {
    ms.iter()
        .map(|m| {
            let mut v = Vec::new();
            protocol::write_server(&mut v, m).unwrap() as u64
        })
        .sum()
}

fn lib() -> Library {
    let lib = Library::new();
    lib.add("dual.mkv", BIG);
    lib
}

#[test]
fn without_acks_the_server_stops_at_its_window() {
    let lib = lib();
    let srv = serve_tight(&lib);
    let mut c = Raw::open(&srv, BIG);
    c.send(ClientMsg::Seek {
        gen: 1,
        to: Us::MIN,
    });
    let got = c.drain();
    let sent = bytes_of(&got);
    assert!(
        !got.iter().any(|m| matches!(m, ServerMsg::Eof { .. })),
        "the whole film came without an ACK"
    );
    assert!(sent >= WINDOW_FLOOR, "stopped early: {sent}");
    assert!(
        sent <= WINDOW_FLOOR + c.biggest,
        "{sent} in flight for a window of {WINDOW_FLOOR} (biggest packet {})",
        c.biggest
    );
    let s = srv.stats();
    assert!(s.window_waits >= 1, "{s:?}");
    assert!(s.max_in_flight <= WINDOW_FLOOR + c.biggest, "{s:?}");
}

#[test]
fn each_ack_refills_the_window_until_the_end() {
    let lib = lib();
    let srv = serve_tight(&lib);
    // The reference: every packet of the film from the start, read off the disk.
    let mut file = shared::container::open(
        streaming::open(lib.root.join(BIG).to_str().unwrap(), Default::default()).unwrap(),
    )
    .unwrap();
    let mut want = Vec::new();
    while let Ok(p) = file.read() {
        want.push(p);
    }
    let mut c = Raw::open(&srv, BIG);
    c.send(ClientMsg::Seek {
        gen: 1,
        to: Us::MIN,
    });
    let mut got = Vec::new();
    let mut refills = 0;
    loop {
        // Take a full window, then acknowledge all of it at once.
        let batch = c.drain();
        assert!(!batch.is_empty(), "nothing after an ACK: stuck");
        let end = batch.iter().any(|m| matches!(m, ServerMsg::Eof { gen: 1 }));
        got.extend(batch.into_iter().filter_map(|m| match m {
            ServerMsg::Packet { packet, .. } => Some(packet),
            _ => None,
        }));
        if end {
            break;
        }
        refills += 1;
        c.ack();
    }
    assert!(refills >= 3, "the window never closed: {refills}");
    assert!(got == want, "{} packets, {} wanted", got.len(), want.len());
}

#[test]
fn a_seek_is_answered_while_the_window_is_full() {
    let lib = lib();
    let srv = serve_tight(&lib);
    let mut c = Raw::open(&srv, BIG);
    c.send(ClientMsg::Seek {
        gen: 1,
        to: Us::MIN,
    });
    let stalled = c.drain();
    assert!(!stalled.is_empty());
    // No ACK, no room: the seek's answer must still come, at once.
    let t = Instant::now();
    c.send(ClientMsg::Seek {
        gen: 2,
        to: Us::from_secs(12),
    });
    let m = c
        .next(Duration::from_secs(2))
        .expect("no answer to the seek");
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "{:?}",
        t.elapsed()
    );
    assert!(
        matches!(m, ServerMsg::SeekOk { gen: 2, .. }),
        "expected SEEK_OK, got {m:?}"
    );
    // Its packets wait for room, and come once the old ones are acknowledged.
    assert!(c.drain().is_empty(), "packets went past a full window");
    c.ack();
    let packets = c.read_to_eof(2);
    let kf = packets
        .iter()
        .find(|p| p.track == 0)
        .expect("pictures after the seek");
    assert!(kf.key && kf.pts <= Us::from_secs(12) && kf.pts >= Us::from_secs(9));
}

#[test]
fn rapid_seeks_under_a_tight_window_settle_on_the_last() {
    let lib = lib();
    let srv = serve_tight(&lib);
    let mut c = Raw::open(&srv, BIG);
    // Fifty seeks with no ACK at all: whatever fills the window, nothing may wedge.
    for gen in 1..=50u64 {
        c.send(ClientMsg::Seek {
            gen,
            to: Us::from_ms((gen as i64 * 7_919) % 18_000),
        });
    }
    let mut last_ok = None;
    let until = Instant::now() + Duration::from_secs(5);
    while last_ok.is_none() {
        assert!(Instant::now() < until, "the last seek was never answered");
        match c.next(Duration::from_millis(300)) {
            Some(ServerMsg::SeekOk {
                gen: 50, keyframe, ..
            }) => last_ok = Some(keyframe),
            Some(_) => {}
            // Stuck behind a full window of stale packets: acknowledge them.
            None => c.ack(),
        }
    }
    c.ack();
    let packets = c.read_to_eof(50);
    let first = packets.iter().find(|p| p.track == 0).expect("pictures");
    assert!(first.key);
    assert_eq!(Some(first.pts), last_ok);
}

#[test]
fn a_new_connection_starts_with_a_fresh_window() {
    let lib = lib();
    let srv = serve_tight(&lib);
    let mut a = Raw::open(&srv, BIG);
    a.send(ClientMsg::Seek {
        gen: 1,
        to: Us::MIN,
    });
    let first = bytes_of(&a.drain());
    drop(a);
    // The same film again (forked or handed back): no credit carried over, none owed.
    let mut b = Raw::open(&srv, BIG);
    b.send(ClientMsg::Seek {
        gen: 1,
        to: Us::MIN,
    });
    let second = bytes_of(&b.drain());
    for got in [first, second] {
        assert!(
            (WINDOW_FLOOR..=WINDOW_FLOOR + b.biggest).contains(&got),
            "{got} in flight for a window of {WINDOW_FLOOR}"
        );
    }
}

#[test]
fn select_and_seek_while_blocked_never_deadlock() {
    let lib = lib();
    let srv = serve_tight(&lib);
    let mut c = Raw::open(&srv, BIG);
    c.send(ClientMsg::Seek {
        gen: 1,
        to: Us::MIN,
    });
    c.drain();
    // Blocked; narrow to the sound track and seek, then ACK late and piecemeal.
    c.send(ClientMsg::Select { tracks: vec![1] });
    c.send(ClientMsg::Seek {
        gen: 2,
        to: Us::from_secs(4),
    });
    let mut packets = Vec::new();
    let mut acked = c.received;
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < until, "never ended");
        let Some(m) = c.next(Duration::from_millis(300)) else {
            c.ack();
            acked = c.received;
            continue;
        };
        if c.received - acked >= 3 * ACK_EVERY {
            c.ack();
            acked = c.received;
        }
        match m {
            ServerMsg::Packet { gen: 2, packet } => packets.push(packet),
            ServerMsg::Eof { gen: 2 } => break,
            _ => {}
        }
    }
    assert!(!packets.is_empty());
    assert!(packets.iter().all(|p| p.track == 1));
}

#[test]
fn closing_while_blocked_ends_the_connection() {
    let lib = lib();
    let srv = serve_tight(&lib);
    let mut c = Raw::open(&srv, BIG);
    c.send(ClientMsg::Seek {
        gen: 1,
        to: Us::MIN,
    });
    c.drain();
    c.send(ClientMsg::Close);
    // The server lets go: the socket ends instead of hanging.
    c.r.get_ref()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut rest = Vec::new();
    let n = c.r.read_to_end(&mut rest);
    assert!(n.is_ok(), "{n:?}");
}

#[test]
fn the_default_window_keeps_a_big_film_flowing() {
    // A real client with a big window still reads the whole film, ACKing as it goes.
    let lib = lib();
    let srv = lib.serve();
    let mut c = Raw::open(&srv, BIG);
    c.send(ClientMsg::Seek {
        gen: 1,
        to: Us::MIN,
    });
    let packets = c.read_to_eof(1);
    assert!(packets.len() > 100);
    let s = srv.stats();
    assert!(
        s.max_in_flight > 0 && s.max_in_flight <= s.bytes_out,
        "{s:?}"
    );
}

#[test]
fn each_session_counts_the_media_bytes_it_sent_across_seeks() {
    let lib = lib();
    let srv = serve_tight(&lib);
    let mut c = Raw::open(&srv, BIG);
    let payload =
        |ps: &[shared::media::Packet]| -> u64 { ps.iter().map(|p| p.data.len() as u64).sum() };
    let mut want = 0;
    for gen in 1..=2 {
        c.send(ClientMsg::Seek { gen, to: Us::MIN });
        want += payload(&c.read_to_eof(gen));
    }
    let sessions = srv.app().activity.active_sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    // Every payload byte from both runs, and none of the framing.
    assert_eq!(
        sessions[0]
            .media_bytes
            .load(std::sync::atomic::Ordering::Relaxed),
        want
    );
    assert!(want > 0 && want < c.received);
}
