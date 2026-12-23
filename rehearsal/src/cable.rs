//! The way from the server to the TV, which carries only so much: a home router's ports are
//! often slower than the cards on both sides.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// How much goes over it at a time.
const STEP: usize = 16 << 10;

/// Lays a cable to `server` that carries `mbps` towards the viewer; returns the address of its
/// other end. It lies there until the program ends.
pub fn lay(server: SocketAddr, mbps: f64) -> SocketAddr {
    let end = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = end.local_addr().unwrap();
    std::thread::spawn(move || {
        for tv in end.incoming().flatten() {
            let Ok(server) = TcpStream::connect(server) else {
                return;
            };
            let _ = (tv.set_nodelay(true), server.set_nodelay(true));
            let (from_tv, to_server) = (tv.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || carry(from_tv, to_server, f64::INFINITY));
            std::thread::spawn(move || carry(server, tv, mbps));
        }
    });
    addr
}

fn carry(mut from: TcpStream, mut to: TcpStream, mbps: f64) {
    let mut buf = vec![0u8; STEP];
    let mut free = Instant::now();
    while let Ok(n @ 1..) = from.read(&mut buf) {
        let now = Instant::now();
        // What it didn't carry while idle is lost, but for a moment's worth: sleeping is rough.
        free = free.max(now - Duration::from_millis(20));
        free += Duration::from_secs_f64(n as f64 * 8.0 / 1e6 / mbps);
        std::thread::sleep(free.saturating_duration_since(now));
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Both);
    let _ = from.shutdown(std::net::Shutdown::Both);
}
