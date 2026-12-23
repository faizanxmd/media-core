//! Finding this server and knowing it again: its name and addresses, who is asking, and how
//! fast the way here is.

use crate::doors::ask::{map, say, say_value, Answer, Ask};
use crate::doors::auth::Who;
use crate::doors::http::{Body, Response};
use crate::Handle;
use shared::json::Value;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::OnceLock;

/// This machine's home-network address the way out goes (no packet is sent to find it).
fn lan_ip(local: SocketAddr) -> Option<IpAddr> {
    let ip = local.ip();
    if !ip.is_unspecified() && !ip.is_loopback() {
        return Some(ip);
    }
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?; // a documentation address: only picks a route
    Some(s.local_addr().ok()?.ip())
}

/// Who this server is, which UDP discovery answers too: name, addresses, API version, and
/// the port of the `core://` stream.
pub fn about(core: &Handle, local: SocketAddr) -> Value {
    let lan: Vec<Value> = lan_ip(local)
        .filter(|ip| matches!(ip, IpAddr::V4(v) if v.is_private()))
        .map(|ip| Value::from(format!("http://{}", SocketAddr::new(ip, local.port()))))
        .into_iter()
        .collect();
    map(vec![
        ("name", core.app().name.as_str().into()),
        ("lan", lan.into()),
        ("api", 1i32.into()),
        ("pair", core.app().auth.required().into()),
        ("version", crate::VERSION.into()),
        ("core_port", core.addr().port().into()),
    ])
}

pub fn hello(ask: &Ask) -> Answer {
    say_value(&about(ask.core, ask.local))
}

/// Shows an app that this server knows its key, without the key being sent.
pub fn prove(ask: &Ask) -> Answer {
    let (k, n) = (ask.query("k"), ask.query("n"));
    let mac = ask.app.auth.prove(k.unwrap_or(""), n.unwrap_or(""))?;
    say(vec![("mac", mac.into())])
}

pub fn me(ask: &Ask) -> Answer {
    say_value(&ask.who.as_ref().unwrap_or(&Who::Local).to_json())
}

/// Up to 50 MiB that nothing on the way can compress.
pub fn speedtest(ask: &Ask) -> Answer {
    static BLOCK: OnceLock<Vec<u8>> = OnceLock::new();
    let chunk: &'static [u8] = BLOCK.get_or_init(|| {
        let mut out = vec![0u8; 1 << 20];
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        for c in out.as_chunks_mut::<8>().0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            *c = s.to_le_bytes();
        }
        out
    });
    let asked = ask.query("bytes").and_then(|v| v.parse::<u64>().ok());
    let len = asked.unwrap_or(1 << 20).clamp(1 << 20, 50 << 20);
    let mut r = Response::new(200, "application/octet-stream", Vec::new());
    r.body = Body::Repeat { chunk, len };
    Ok(r.header("Cache-Control", "no-store"))
}
