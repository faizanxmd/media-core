//! Who may use the server: the home network only (`engine/gate.go`), and only with a device
//! key (`engine/auth.go`).
//!
//! Keys are `mc_` plus random bytes; `devices.json` keeps only their SHA-256, and the Go
//! engine's pairing writes it. This server reads it (again whenever it changes) and never
//! writes it. A `--token` secret works too, for a server of its own or a test.

use crate::hash::{hex, hmac_sha256, sha256};
use crate::json::{self, Value};
use crate::library::catalog::write_atomic_private;
use std::io::Read;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// Loopback, a private home-network address (10/8, 172.16/12, 192.168/16, fc00::/7 but not
/// Tailscale's fd7a:115c:a1e0::/48) or link-local.
pub fn home_addr(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => v.is_loopback() || v.is_private() || v.is_link_local(),
        IpAddr::V6(v) => {
            let s = v.segments();
            let link_local = s[0] & 0xffc0 == 0xfe80;
            let unique_local = s[0] & 0xfe00 == 0xfc00;
            let tailscale = s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0;
            v.is_loopback() || link_local || (unique_local && !tailscale)
        }
    }
}

/// A Tailscale address: 100.64.0.0/10 or fd7a:115c:a1e0::/48.
pub fn tailnet_addr(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            let o = v.octets();
            o[0] == 100 && o[1] & 0xc0 == 64
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// The name a request was sent to is one a home network uses: an address, a one-word name,
/// a local suffix (.local, .lan, …) or one listed in MEDIA_CORE_HOSTS. A page on the internet
/// that points its own name at a home address (DNS rebinding) is refused here.
pub fn home_host(host: &str) -> bool {
    let h = match host.rsplit_once(':') {
        // host:port, or [v6]:port; a bare v6 address has more colons and no brackets.
        Some((h, p))
            if p.bytes().all(|b| b.is_ascii_digit()) && (!h.contains(':') || h.ends_with(']')) =>
        {
            h
        }
        _ => host,
    };
    let h = h
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h.is_empty() || h.parse::<IpAddr>().is_ok() || !h.contains('.') {
        return true;
    }
    const LOCAL: &[&str] = &[
        ".local",
        ".lan",
        ".home",
        ".home.arpa",
        ".internal",
        ".localdomain",
        ".localhost",
    ];
    if LOCAL.iter().any(|s| h.ends_with(s)) {
        return true;
    }
    std::env::var("MEDIA_CORE_HOSTS")
        .unwrap_or_default()
        .replace(',', " ")
        .split_whitespace()
        .any(|x| x.trim_end_matches('.').eq_ignore_ascii_case(&h))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub role: String,
    pub hash: String,
    pub created: i64,
    pub last_seen: i64,
}

impl Device {
    pub fn to_public_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("id", self.id.as_str());
        v.push("name", self.name.as_str());
        v.push("kind", self.kind.as_str());
        v.push("role", self.role.as_str());
        if self.created > 0 {
            v.push("created", self.created);
        }
        if self.last_seen > 0 {
            v.push("seen", self.last_seen);
        }
        v
    }

    fn to_stored_json(&self) -> Value {
        let mut v = self.to_public_json();
        v.push("hash", self.hash.as_str());
        v
    }
}

/// Who a request comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum Who {
    Device(Device),
    /// The `--token` secret.
    Token,
    /// Nothing to check against, or loopback with `--open`.
    Local,
}

impl Who {
    pub fn is_admin(&self) -> bool {
        match self {
            Who::Device(d) => d.role == "admin",
            Who::Token => true,
            Who::Local => true,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Who::Device(d) => &d.name,
            Who::Token => "token",
            Who::Local => "local",
        }
    }

    /// `/api/v1/me`.
    pub fn to_json(&self) -> Value {
        let (id, name, role, kind) = match self {
            Who::Device(d) => (&d.id[..], &d.name[..], &d.role[..], &d.kind[..]),
            Who::Token => ("token", "Token", "admin", "cli"),
            Who::Local => ("local", "This computer", "admin", "cli"),
        };
        let mut v = Value::obj();
        v.push("id", id);
        v.push("name", name);
        v.push("role", role);
        v.push("kind", kind);
        v
    }
}

/// Fills `buf` with cryptographically random bytes from the OS.
pub fn rand_bytes(buf: &mut [u8]) {
    let mut f = std::fs::File::open("/dev/urandom").expect("open /dev/urandom");
    f.read_exact(buf).expect("read /dev/urandom");
}

/// Returns `n` random bytes encoded as lowercase hex (`2*n` chars).
pub fn rand_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    rand_bytes(&mut buf);
    hex(&buf)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Extracts `mc_session` from a `Cookie` header.
pub fn session_cookie(cookie: &str) -> Option<&str> {
    for part in cookie.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        if k.trim() == "mc_session" {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

/// `a == b` in time that doesn't depend on where they differ.
pub fn same_secret(a: &[u8], b: &[u8]) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0xff);
    }
    diff == 0
}

pub fn hash_token(tok: &str) -> String {
    hex(&sha256(tok.as_bytes()))
}

#[derive(Default)]
struct Loaded {
    /// The file's (modified time, length) when read.
    stamp: Option<(SystemTime, u64)>,
    devices: Vec<Device>,
    /// True if `devices.json` existed on disk but failed to parse: refuse writes so we
    /// never treat a damaged file as unclaimed and overwrite it.
    poisoned: bool,
}

pub struct Auth {
    token: Option<String>,
    devices: Option<PathBuf>,
    open_loopback: bool,
    loaded: Mutex<Loaded>,
}

impl Auth {
    /// `devices`: the `devices.json` to read keys from.
    pub fn new(token: Option<String>, devices: Option<PathBuf>, open_loopback: bool) -> Auth {
        Auth {
            token: token.filter(|t| !t.is_empty()),
            devices,
            open_loopback,
            loaded: Mutex::default(),
        }
    }

    /// Whether there is anything to check keys against. Without, every home address may
    /// play (a library served for tests or by hand).
    pub fn required(&self) -> bool {
        self.token.is_some() || self.devices.is_some()
    }

    /// The paired devices, read again when the file changed.
    fn devices(&self) -> MutexGuard<'_, Loaded> {
        let mut g = self.loaded.lock().unwrap_or_else(|p| p.into_inner());
        let Some(path) = &self.devices else { return g };
        let stamp = std::fs::metadata(path)
            .ok()
            .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()));
        if stamp != g.stamp {
            g.stamp = stamp;
            g.poisoned = false;
            g.devices = match stamp {
                None => Vec::new(),
                Some(_) => match std::fs::read_to_string(path) {
                    Ok(s) => match json::parse(&s) {
                        Ok(v) => parse_devices(&v),
                        Err(e) => {
                            eprintln!("core-engine: {} is damaged: {e}", path.display());
                            g.poisoned = true;
                            Vec::new()
                        }
                    },
                    Err(e) => {
                        eprintln!("core-engine: reading {}: {e}", path.display());
                        g.poisoned = true;
                        Vec::new()
                    }
                },
            };
        }
        g
    }

    /// Who `auth` (an `Authorization` value, `Bearer …`) or `cookie` (`mc_session=…`) is,
    /// from `peer`; None: refused.
    pub fn check_with_cookie(&self, auth: &str, cookie: &str, peer: IpAddr) -> Option<Who> {
        if let Some(w) = self.check(auth, peer) {
            return Some(w);
        }
        let tok = session_cookie(cookie)?;
        self.check_raw_token(tok)
    }

    /// Who `auth` (an `Authorization` value, `Bearer …`) is, from `peer`; None: refused.
    pub fn check(&self, auth: &str, peer: IpAddr) -> Option<Who> {
        if !self.required() || (self.open_loopback && peer.to_canonical().is_loopback()) {
            return Some(Who::Local);
        }
        let tok = auth
            .get(..7)
            .filter(|p| p.eq_ignore_ascii_case("bearer "))
            .map(|_| auth[7..].trim())?;
        self.check_raw_token(tok)
    }

    fn check_raw_token(&self, tok: &str) -> Option<Who> {
        if let Some(t) = &self.token {
            if same_secret(tok.as_bytes(), t.as_bytes()) {
                return Some(Who::Token);
            }
        }
        if !tok.starts_with("mc_") {
            return None;
        }
        let want = hash_token(tok);
        let mut g = self.devices();
        let dev = g
            .devices
            .iter_mut()
            .find(|d| same_secret(d.hash.as_bytes(), want.as_bytes()))?;
        dev.last_seen = unix_now();
        Some(Who::Device(dev.clone()))
    }

    /// Whether at least one non-CLI admin device has been paired (or the file is damaged,
    /// so we never treat a corrupted `devices.json` as unclaimed and overwrite it).
    pub fn claimed(&self) -> bool {
        let g = self.devices();
        g.poisoned
            || g.devices
                .iter()
                .any(|d| d.role == "admin" && d.kind != "cli")
    }

    /// Returns all paired devices (without hashes).
    pub fn list_devices(&self) -> Vec<Device> {
        self.devices().devices.clone()
    }

    /// Creates a new paired device, persists `devices.json` atomically (`0600`), and returns
    /// `(raw_token, device)`.
    pub fn add_device(
        &self,
        name: &str,
        kind: &str,
        role: &str,
    ) -> std::io::Result<(String, Device)> {
        let mut g = self.devices();
        if g.poisoned {
            return Err(std::io::Error::other(
                "devices.json is damaged; refusing to overwrite",
            ));
        }
        let raw_token = format!("mc_{}", rand_hex(24));
        let now = unix_now();
        let dev = Device {
            id: format!("d_{}", rand_hex(6)),
            name: name.to_string(),
            kind: kind.to_string(),
            role: role.to_string(),
            hash: hash_token(&raw_token),
            created: now,
            last_seen: now,
        };
        g.devices.push(dev.clone());
        self.save_locked(&mut g)?;
        Ok((raw_token, dev))
    }

    /// Removes a device by id and persists `devices.json`. Returns true if found.
    /// Refuses to revoke the last non-CLI admin device.
    pub fn revoke_device(&self, id: &str) -> std::io::Result<bool> {
        let mut g = self.devices();
        if g.poisoned {
            return Err(std::io::Error::other(
                "devices.json is damaged; refusing to overwrite",
            ));
        }
        let Some(pos) = g.devices.iter().position(|d| d.id == id) else {
            return Ok(false);
        };
        if g.devices[pos].role == "admin" && g.devices[pos].kind != "cli" {
            let admins = g
                .devices
                .iter()
                .filter(|d| d.role == "admin" && d.kind != "cli")
                .count();
            if admins <= 1 {
                return Err(std::io::Error::other("cannot revoke the last admin device"));
            }
        }
        g.devices.remove(pos);
        self.save_locked(&mut g)?;
        Ok(true)
    }

    fn save_locked(&self, g: &mut Loaded) -> std::io::Result<()> {
        let Some(path) = &self.devices else {
            return Ok(());
        };
        let mut root = Value::obj();
        root.push("v", 1i64);
        root.push(
            "devices",
            Value::Arr(g.devices.iter().map(Device::to_stored_json).collect()),
        );
        write_atomic_private(path, root.to_json().as_bytes())?;
        g.stamp = std::fs::metadata(path)
            .ok()
            .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()));
        Ok(())
    }

    /// `/api/v1/prove`: HMAC-SHA256 of the nonce `n`, keyed by the hash of the key whose hash
    /// starts with `k`, so an app can check it found its own server before sending its key.
    /// Err: the status and message to answer with.
    pub fn prove(&self, k: &str, n: &str) -> Result<String, (u16, &'static str)> {
        if k.len() != 16 || n.len() < 16 || n.len() > 128 {
            return Err((400, "k (16 hex) and n (a nonce) are needed"));
        }
        let mut hash = self
            .devices()
            .devices
            .iter()
            .find(|d| d.kind != "cli" && d.hash.starts_with(k))
            .map(|d| d.hash.clone());
        if hash.is_none() {
            hash = self
                .token
                .as_deref()
                .map(hash_token)
                .filter(|h| h.starts_with(k));
        }
        let hash = hash.ok_or((404, "unknown"))?;
        Ok(hex(&hmac_sha256(hash.as_bytes(), n.as_bytes())))
    }
}

fn parse_devices(v: &Value) -> Vec<Device> {
    v.get("devices")
        .map(Value::arr)
        .unwrap_or_default()
        .iter()
        .map(|d| Device {
            id: d.s("id").into(),
            name: d.s("name").into(),
            kind: d.s("kind").into(),
            role: d.s("role").into(),
            hash: d.s("hash").into(),
            created: d.n("created") as i64,
            last_seen: d.n("seen") as i64,
        })
        .filter(|d| !d.id.is_empty() && !d.hash.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_addresses_only() {
        for ok in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "172.31.255.1",
            "192.168.1.20",
            "169.254.1.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:10.0.0.5",
        ] {
            assert!(home_addr(ok.parse().unwrap()), "{ok}");
        }
        for no in [
            "8.8.8.8",
            "172.32.0.1",
            "100.64.0.1",
            "2001:db8::1",
            "fd7a:115c:a1e0::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!home_addr(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn tailnet_addresses() {
        for ok in [
            "100.64.0.1",
            "100.100.0.7",
            "100.127.0.254",
            "fd7a:115c:a1e0::1",
        ] {
            assert!(tailnet_addr(ok.parse().unwrap()), "{ok}");
        }
        for no in [
            "100.63.0.1",
            "100.128.0.1",
            "10.0.0.5",
            "fd00::1",
            "8.8.8.8",
        ] {
            assert!(!tailnet_addr(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn home_host_names_only() {
        for ok in [
            "10.0.0.5:8790",
            "[fe80::1]:8790",
            "fe80::1",
            "media",
            "media:8790",
            "media.local",
            "box.lan:8790",
            "",
        ] {
            assert!(home_host(ok), "{ok}");
        }
        for no in ["example.com", "evil.example.com:8790"] {
            assert!(!home_host(no), "{no}");
        }
    }

    #[test]
    fn secrets_compare_exactly() {
        assert!(same_secret(b"abc", b"abc"));
        assert!(!same_secret(b"abc", b"abd"));
        assert!(!same_secret(b"ab", b"abc"));
        assert!(!same_secret(b"", b"x"));
        assert!(same_secret(b"", b""));
    }
}
