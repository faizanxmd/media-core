//! Asks the home's router how much has come in from the internet, for everyone at home
//! together. Less what this server downloads itself, that is what the others are using: the
//! Streamer leaves them that much, and some room to grow.
//!
//! Routers with UPnP tell this without a password. One that doesn't answer is looked for again
//! now and then; meanwhile the Streamer goes by how quickly replies come (`crate::manners`).
//! Nothing on the router is ever changed.

use crate::Streamer;
use std::io::{Error, Read, Result, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

/// Where the router is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Router {
    /// Never asked.
    #[default]
    Off,
    /// The way out of this computer's network.
    Find,
    /// Its description is at this address (tests).
    At(String),
}

const EVERY: Duration = Duration::from_secs(1);
const LOOK_AGAIN: Duration = Duration::from_secs(120);
const PATIENCE: Duration = Duration::from_secs(1);
/// After this many times without an answer it is looked for from scratch.
const GONE: u32 = 5;
const LONGEST: u64 = 64 << 10;
const SERVICE: &str = "urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1";

/// Tells `streamer` what the router says while films download, until `over`.
pub fn watch(at: Router, streamer: Streamer, over: impl Fn() -> bool + Send + 'static) {
    if at == Router::Off {
        return;
    }
    let ask = move || {
        let mut counter: Option<Counter> = None;
        let mut looked: Option<Instant> = None;
        let mut silent = 0;
        loop {
            std::thread::sleep(EVERY);
            if over() {
                return;
            }
            if !streamer.is_downloading() {
                continue;
            }
            if counter.is_none() && looked.is_none_or(|t| t.elapsed() > LOOK_AGAIN) {
                looked = Some(Instant::now());
                counter = find(&at).ok();
                silent = 0;
            }
            let Some(c) = &counter else { continue };
            match c.read() {
                Ok(bytes) => {
                    silent = 0;
                    streamer.router_says(bytes);
                }
                Err(_) => silent += 1,
            }
            if silent >= GONE {
                counter = None;
            }
        }
    };
    let _ = std::thread::Builder::new()
        .name("core-engine-router".into())
        .spawn(ask);
}

/// Where the router tells how much came in.
#[derive(Debug, PartialEq)]
struct Counter {
    at: SocketAddr,
    path: String,
}

impl Counter {
    /// Bytes so far. It starts over at 4 GB.
    fn read(&self) -> Result<u32> {
        let body = format!(
            r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:GetTotalBytesReceived xmlns:u="{SERVICE}"/></s:Body></s:Envelope>"#
        );
        let head = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{SERVICE}#GetTotalBytesReceived\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.path,
            self.at,
            body.len()
        );
        let answer = exchange(self.at, &(head + &body))?;
        let bytes = between(&answer, "<NewTotalBytesReceived>", "<");
        // Some routers count further than 4 GB: only how much it grows matters.
        bytes
            .and_then(|b| b.trim().parse::<u64>().ok())
            .map(|b| b as u32)
            .ok_or_else(|| Error::other("the router didn't say how much came in"))
    }
}

fn find(router: &Router) -> Result<Counter> {
    let url = match router {
        Router::Off => return Err(Error::other("not to be asked")),
        Router::At(url) => url.clone(),
        Router::Find => {
            let way_out = std::fs::read_to_string("/proc/net/route")?;
            let gateway = gateway(&way_out).ok_or_else(|| Error::other("no way out"))?;
            describe(gateway)?
        }
    };
    let (at, path) = parse(&url)?;
    let about = exchange(
        at,
        &format!("GET {path} HTTP/1.1\r\nHost: {at}\r\nConnection: close\r\n\r\n"),
    )?;
    let path = control_path(&about).ok_or_else(|| Error::other("it doesn't count"))?;
    Ok(Counter { at, path })
}

/// The router's own address, from Linux's list of routes.
fn gateway(routes: &str) -> Option<Ipv4Addr> {
    routes.lines().skip(1).find_map(|l| {
        let mut f = l.split_whitespace().skip(1);
        let (to, via) = (f.next()?, f.next()?);
        let via = u32::from_str_radix(via, 16).ok()?;
        (to == "00000000" && via != 0).then(|| Ipv4Addr::from(via.to_le_bytes()))
    })
}

/// Asks the router itself where its description is. No one else's answer counts.
fn describe(gateway: Ipv4Addr) -> Result<String> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    sock.connect((gateway, 1900))?;
    sock.set_read_timeout(Some(PATIENCE * 2))?;
    let ask = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {SERVICE}\r\n\r\n"
    );
    sock.send(ask.as_bytes())?;
    let mut buf = [0; 2048];
    let n = sock.recv(&mut buf)?;
    let answer = String::from_utf8_lossy(&buf[..n]);
    let url = answer.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.eq_ignore_ascii_case("location")).then(|| v.trim().to_string())
    });
    let url = url.ok_or_else(|| Error::other("no description"))?;
    if parse(&url)?.0.ip() != IpAddr::V4(gateway) {
        return Err(Error::other("it points at someone else"));
    }
    Ok(url)
}

/// `http://10.0.0.1:1900/x`: the address, and the path there.
fn parse(url: &str) -> Result<(SocketAddr, String)> {
    let bad = || Error::other("not an address on this network");
    let rest = url.strip_prefix("http://").ok_or_else(bad)?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let at = host
        .parse()
        .or_else(|_| host.parse().map(|ip| SocketAddr::new(ip, 80)));
    let path: String = path.chars().filter(|c| !c.is_whitespace()).collect();
    Ok((at.map_err(|_| bad())?, format!("/{path}")))
}

/// Where the counting part of the router takes questions.
fn control_path(about: &str) -> Option<String> {
    let service = about
        .split("<service>")
        .find(|s| between(s, "<serviceType>", "<").is_some_and(|t| t.trim() == SERVICE))?;
    let url = between(service, "<controlURL>", "<")?.trim();
    // Always on the router itself, whatever address it gives.
    let path = match url.strip_prefix("http://") {
        Some(rest) => rest.split_once('/')?.1,
        None => url.trim_start_matches('/'),
    };
    (!path.contains(char::is_whitespace)).then(|| format!("/{path}"))
}

fn between<'a>(s: &'a str, before: &str, after: &str) -> Option<&'a str> {
    let rest = s.split_once(before)?.1;
    Some(rest.split_once(after)?.0)
}

fn exchange(at: SocketAddr, request: &str) -> Result<String> {
    let mut sock = TcpStream::connect_timeout(&at, PATIENCE)?;
    sock.set_read_timeout(Some(PATIENCE))?;
    sock.set_write_timeout(Some(PATIENCE))?;
    sock.write_all(request.as_bytes())?;
    let mut answer = Vec::new();
    sock.take(LONGEST).read_to_end(&mut answer)?;
    let answer = String::from_utf8_lossy(&answer).into_owned();
    if answer.split_whitespace().nth(1) != Some("200") {
        return Err(Error::other("the router said no"));
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn finds_the_way_out() {
        let routes = "Iface\tDestination\tGateway \tFlags\n\
            eth0\t0000000A\t00000000\t0001\n\
            eth0\t00000000\t0100000A\t0003\n";
        assert_eq!(gateway(routes), Some(Ipv4Addr::new(10, 0, 0, 1)));
        assert_eq!(gateway("Iface\n"), None);
    }

    #[test]
    fn asks_a_router_how_much_came_in() {
        let router = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = router.local_addr().unwrap();
        std::thread::spawn(move || {
            for said in [
                "<service><serviceType>urn:other:1</serviceType><controlURL>/no</controlURL></service>\
                 <service><serviceType>urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1</serviceType>\
                 <controlURL>/count</controlURL></service>",
                "<NewTotalBytesReceived>4294967396</NewTotalBytesReceived>",
            ] {
                let (mut s, _) = router.accept().unwrap();
                let mut asked = [0; 2048];
                let n = s.read(&mut asked).unwrap();
                let wanted = if said.starts_with("<s") { "GET /about " } else { "POST /count " };
                assert!(asked[..n].starts_with(wanted.as_bytes()));
                let _ = write!(s, "HTTP/1.1 200 OK\r\n\r\n{said}");
            }
        });
        let counter = find(&Router::At(format!("http://{at}/about"))).unwrap();
        assert_eq!(counter.path, "/count");
        assert_eq!(counter.read().unwrap(), 100);
    }

    #[test]
    fn never_leaves_the_router() {
        let service = |url: &str| {
            format!("<service><serviceType>{SERVICE}</serviceType><controlURL>{url}</controlURL>")
        };
        let path = |url: &str| control_path(&service(url));
        assert_eq!(path("http://example.com/x").as_deref(), Some("/x"));
        assert_eq!(path("ctl/y").as_deref(), Some("/ctl/y"));
        assert_eq!(path("/a\r\nHost: b"), None);
        assert!(parse("https://10.0.0.1/x").is_err());
        assert!(parse("http://example.com/x").is_err());
    }
}
