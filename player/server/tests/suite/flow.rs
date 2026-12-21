//! Flow control on the wire: a hand-driven client that ACKs exactly when told, against a
//! real server with the tightest window it allows.

use crate::util;

use core_engine::flow::Window;
use core_engine::Handle;
use coreplayer::stream::proto::{self, ClientMsg, ServerMsg, ACK_EVERY, WINDOW_FLOOR};
use coreplayer::{Error, Us};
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
        let mut hello = proto::MAGIC.to_vec();
        proto::write_client(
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
        assert_eq!(&magic, proto::MAGIC);
        let (m, _) = proto::read_server(&mut r).unwrap();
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
        proto::write_client(&mut b, &m).unwrap();
        self.w.write_all(&b).unwrap();
    }

    fn ack(&mut self) {
        let received = self.received;
        self.send(ClientMsg::Ack { received });
    }

    /// The next frame, or None when nothing comes for `quiet`.
    fn next(&mut self, quiet: Duration) -> Option<ServerMsg> {
        self.r.get_ref().set_read_timeout(Some(quiet)).unwrap();
        match proto::read_server(&mut self.r) {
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
    fn read_to_eof(&mut self, gen: u64) -> Vec<coreplayer::media::Packet> {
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
            proto::write_server(&mut v, m).unwrap() as u64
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
    let mut file = coreplayer::container::open(
        coreplayer::io::open(lib.root.join(BIG).to_str().unwrap(), Default::default()).unwrap(),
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
        |ps: &[coreplayer::media::Packet]| -> u64 { ps.iter().map(|p| p.data.len() as u64).sum() };
    let mut want = 0;
    for gen in 1..=2 {
        c.send(ClientMsg::Seek { gen, to: Us::MIN });
        want += payload(&c.read_to_eof(gen));
    }
    let sessions = srv.app().activity.active_sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    // Every payload byte from both runs, and none of the framing.
    assert_eq!(sessions[0].media_bytes, want);
    assert!(want > 0 && want < c.received);
}
