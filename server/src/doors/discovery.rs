//! Finding the server: the apps broadcast `media-core?` over UDP to the API's port, and the
//! server answers home-network senders with the same JSON as `/api/v1/hello`
//!. At most 10 answers a second: a sender's address can be faked.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const PROBE: &[u8] = b"media-core?";
/// An answer must fit in one packet.
const MAX_BYTES: usize = 1400;
const PER_SEC: u32 = 10;

pub struct Discover {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Discover {
    /// Answers on `addr` (udp4) with what `info` says at the time.
    pub fn spawn(
        addr: SocketAddr,
        info: impl Fn() -> String + Send + 'static,
    ) -> std::io::Result<Discover> {
        let sock = UdpSocket::bind(addr)?;
        let addr = sock.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let quit = stop.clone();
        std::thread::Builder::new()
            .name("core-engine-discover".into())
            .spawn(move || run(&sock, &quit, info))?;
        Ok(Discover { addr, stop })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for Discover {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // It waits for a probe: any word wakes it.
        let mut here = self.addr;
        if here.ip().is_unspecified() {
            here.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
        }
        let _ = UdpSocket::bind("0.0.0.0:0").and_then(|s| s.send_to(b"", here));
    }
}

fn home(src: SocketAddr) -> bool {
    match src {
        SocketAddr::V4(a) => {
            let ip = a.ip();
            ip.is_private() || ip.is_loopback() || ip.is_link_local()
        }
        SocketAddr::V6(_) => false,
    }
}

fn run(sock: &UdpSocket, stop: &AtomicBool, info: impl Fn() -> String) {
    let mut buf = [0u8; 2048];
    let mut window = Instant::now();
    let mut sent = 0;
    while !stop.load(Ordering::Acquire) {
        let Ok((n, src)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if &buf[..n] != PROBE || !home(src) {
            continue;
        }
        if window.elapsed() >= Duration::from_secs(1) {
            (window, sent) = (Instant::now(), 0);
        }
        if sent >= PER_SEC {
            continue;
        }
        sent += 1;
        let reply = info();
        if reply.len() < MAX_BYTES {
            let _ = sock.send_to(reply.as_bytes(), src);
        }
    }
}
