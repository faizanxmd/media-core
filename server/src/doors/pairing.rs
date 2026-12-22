//! Device pairing and first-admin setup claim, as the first server did it.
//!
//! A new device asks for a 6-character code (`POST /api/v1/pair/start`) and polls with a
//! 32-byte secret (`POST /api/v1/pair/poll`). An admin approves or denies the code
//! (`POST /api/pair/approve`, `POST /api/pair/deny`). Seeing the code on a screen is never
//! enough to collect the key.

use crate::doors::auth::{hash_token, rand_bytes, rand_hex, same_secret, Auth};
use crate::json::{self, Value};
use crate::library::catalog::write_atomic_private;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PAIR_TTL: Duration = Duration::from_secs(10 * 60);
const PAIR_MAX_PENDING: usize = 20;
const PAIR_MAX_PER_ADDR: usize = 3;
const PAIR_STARTS_PER_MIN: usize = 10;

const SETUP_TRIES: usize = 10;
const SETUP_LOCK: Duration = Duration::from_secs(15 * 60);
const SETUP_ALL_TRIES: usize = 100;

/// 31 unambiguous letters: no 0/O or 1/I/L.
const CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";

#[derive(Clone, Debug, PartialEq, Eq)]
enum PairState {
    Pending,
    Approved,
    Denied,
}

#[derive(Clone, Debug)]
pub struct PendingPair {
    pub code: String,
    poll: String,
    pub name: String,
    pub kind: String,
    pub ip: String,
    created: Instant,
    state: PairState,
    role: String,
}

impl PendingPair {
    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("code", show_code(&self.code));
        v.push("name", self.name.as_str());
        v.push("kind", self.kind.as_str());
        v.push("address", self.ip.as_str());
        v.push("age_s", self.created.elapsed().as_secs() as i64);
        v
    }
}

pub enum PollResult {
    Pending,
    Denied,
    Expired,
    Approved {
        token: String,
        role: String,
        name: String,
        kind: String,
    },
}

#[derive(Default)]
struct State {
    by_code: HashMap<String, PendingPair>,
    starts: HashMap<String, Vec<Instant>>,
    tries: HashMap<String, usize>,
    lock_until: HashMap<String, Instant>,
    wrong_at: Vec<Instant>,
}

pub struct Pairing {
    state: Mutex<State>,
    setup_path: Option<PathBuf>,
}

impl Pairing {
    pub fn new(setup_path: Option<PathBuf>) -> Pairing {
        Pairing {
            state: Mutex::default(),
            setup_path,
        }
    }

    /// Generates a new 8-character setup code, writes its SHA-256 hash (`0600`) to `setup_path`,
    /// and returns the formatted code (`XXXX-XXXX`).
    pub fn generate_setup_code(&self) -> std::io::Result<String> {
        let path = self
            .setup_path
            .as_ref()
            .ok_or_else(|| std::io::Error::other("no state dir configured for setup.code"))?;
        create_setup_code(path)
    }

    /// `POST /api/v1/pair/start`.
    pub fn start(
        &self,
        kind: &str,
        name: &str,
        peer: IpAddr,
        host: &str,
    ) -> Result<Value, (u16, &'static str)> {
        let def_name = match kind {
            "tv" => "TV",
            "phone" => "Phone",
            "macos" => "Mac",
            "web" => "Browser",
            _ => return Err((400, "kind must be tv, phone, macos or web")),
        };
        let ip = peer.to_canonical().to_string();
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        expire_locked(&mut g);

        let now = Instant::now();
        let recent = g.starts.entry(ip.clone()).or_default();
        recent.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if recent.len() >= PAIR_STARTS_PER_MIN {
            return Err((429, "Too many codes asked for. Wait a minute."));
        }
        let mine = g.by_code.values().filter(|v| v.ip == ip).count();
        if g.by_code.len() >= PAIR_MAX_PENDING || mine >= PAIR_MAX_PER_ADDR {
            return Err((
                429,
                "Too many devices are waiting to pair. Approve or wait for one, then try again.",
            ));
        }
        g.starts.entry(ip.clone()).or_default().push(now);

        let mut code = rand_code(6);
        while g.by_code.contains_key(&code) {
            code = rand_code(6);
        }
        let poll = rand_hex(32);
        let clean = clean_name(name, def_name);
        let pp = PendingPair {
            code: code.clone(),
            poll: poll.clone(),
            name: clean,
            kind: kind.to_string(),
            ip,
            created: now,
            state: PairState::Pending,
            role: "player".to_string(),
        };
        g.by_code.insert(code.clone(), pp);

        let host_clean = if host.is_empty() { "localhost" } else { host };
        let mut out = Value::obj();
        out.push("code", show_code(&code));
        out.push("poll", poll);
        out.push("expires_in", PAIR_TTL.as_secs() as i64);
        out.push("interval", 2i64);
        out.push("url", format!("http://{host_clean}/#/pair/{code}"));
        Ok(out)
    }

    /// `POST /api/v1/pair/poll`.
    pub fn poll(&self, poll_secret: &str, auth: &Auth) -> Result<PollResult, (u16, String)> {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        expire_locked(&mut g);

        let found_code = g
            .by_code
            .iter()
            .find(|(_, v)| same_secret(v.poll.as_bytes(), poll_secret.as_bytes()))
            .map(|(k, _)| k.clone());
        let Some(code) = found_code else {
            return Ok(PollResult::Expired);
        };

        let pp = g.by_code.get(&code).unwrap().clone();
        match pp.state {
            PairState::Pending => Ok(PollResult::Pending),
            PairState::Denied => {
                g.by_code.remove(&code);
                Ok(PollResult::Denied)
            }
            PairState::Approved => {
                let (token, _) = auth
                    .add_device(&pp.name, &pp.kind, &pp.role)
                    .map_err(|e| (500, e.to_string()))?;
                g.by_code.remove(&code);
                Ok(PollResult::Approved {
                    token,
                    role: pp.role,
                    name: pp.name,
                    kind: pp.kind,
                })
            }
        }
    }

    /// All currently pending pairing requests (for `GET /api/devices`).
    pub fn waiting(&self) -> Vec<PendingPair> {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        expire_locked(&mut g);
        let mut out: Vec<PendingPair> = g
            .by_code
            .values()
            .filter(|v| v.state == PairState::Pending)
            .cloned()
            .collect();
        out.sort_by_key(|v| v.created);
        out
    }

    /// `GET /api/pair/{code}`.
    pub fn info(&self, code: &str) -> Option<PendingPair> {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        expire_locked(&mut g);
        let norm = norm_code(code);
        g.by_code
            .get(&norm)
            .filter(|v| v.state == PairState::Pending)
            .cloned()
    }

    /// `POST /api/pair/approve`.
    pub fn approve(&self, code: &str, name: &str, role: &str) -> Result<PendingPair, &'static str> {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        expire_locked(&mut g);
        let norm = norm_code(code);
        let Some(pp) = g.by_code.get_mut(&norm) else {
            return Err("No device is waiting with that code. Codes last 10 minutes.");
        };
        if pp.state != PairState::Pending {
            return Err("No device is waiting with that code. Codes last 10 minutes.");
        }
        pp.state = PairState::Approved;
        pp.role = if role == "admin" {
            "admin".to_string()
        } else {
            "player".to_string()
        };
        pp.name = clean_name(name, &pp.name);
        Ok(pp.clone())
    }

    /// `POST /api/pair/deny`.
    pub fn deny(&self, code: &str) -> bool {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        expire_locked(&mut g);
        let norm = norm_code(code);
        if let Some(pp) = g.by_code.get_mut(&norm) {
            if pp.state == PairState::Pending {
                pp.state = PairState::Denied;
                return true;
            }
        }
        false
    }

    /// Seconds remaining if `peer` is locked out of setup claim, or 0.
    pub fn setup_locked_s(&self, peer: IpAddr) -> i64 {
        let ip = peer.to_canonical().to_string();
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let until = locked_until(&mut g, &ip);
        until
            .and_then(|u| u.checked_duration_since(Instant::now()))
            .map_or(0, |d| d.as_secs() as i64)
    }

    /// `POST /api/setup/claim`: turns the single-use setup code into the first admin device.
    pub fn claim(
        &self,
        code: &str,
        name: &str,
        peer: IpAddr,
        auth: &Auth,
    ) -> Result<(String, Value), (u16, String)> {
        if auth.claimed() {
            return Err((
                409,
                "This server is already set up. Pair this device from one that's signed in.".into(),
            ));
        }
        let ip = peer.to_canonical().to_string();
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(until) = locked_until(&mut g, &ip) {
            if until > Instant::now() {
                let left = (until - Instant::now()).as_secs();
                return Err((429, format!("Too many wrong codes. Try again in {left}s.")));
            }
        }
        let Some(path) = &self.setup_path else {
            return Err((400, "No setup code is available on this server.".into()));
        };
        let raw = std::fs::read_to_string(path).map_err(|_| {
            (
                400,
                "No setup code is waiting. Generate one first.".to_string(),
            )
        })?;
        let parsed =
            json::parse(&raw).map_err(|_| (400, "Setup code file is invalid.".to_string()))?;
        let expected_hash = parsed.s("hash");
        let expires = parsed.n("expires") as i64;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        if expected_hash.is_empty() || (expires > 0 && now_unix > expires) {
            return Err((410, "Setup code has expired.".into()));
        }

        let norm = norm_code(code);
        let got_hash = hash_token(&norm);
        if !same_secret(got_hash.as_bytes(), expected_hash.as_bytes()) {
            let now = Instant::now();
            g.wrong_at.push(now);
            let tries = g.tries.entry(ip.clone()).or_insert(0);
            *tries += 1;
            let locked = *tries >= SETUP_TRIES;
            if locked {
                *tries = 0;
                g.lock_until.insert(ip, now + SETUP_LOCK);
            }
            return Err((403, "Wrong setup code.".into()));
        }

        let dev_name = clean_name(name, "Admin");
        let (tok, dev) = auth
            .add_device(&dev_name, "web", "admin")
            .map_err(|e| (500, e.to_string()))?;
        let _ = std::fs::remove_file(path);
        g.tries.clear();
        g.lock_until.clear();
        g.wrong_at.clear();

        let mut out = Value::obj();
        out.push("ok", true);
        out.push("device", dev.to_public_json());
        out.push("token", tok.as_str());
        Ok((tok, out))
    }
}

pub fn create_setup_code(path: &Path) -> std::io::Result<String> {
    let code = rand_code(8);
    let expires = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
        + 24 * 3600;
    let mut obj = Value::obj();
    obj.push("hash", hash_token(&code));
    obj.push("expires", expires);
    write_atomic_private(path, obj.to_json().as_bytes())?;
    Ok(show_code(&code))
}

fn expire_locked(g: &mut State) {
    let now = Instant::now();
    g.by_code
        .retain(|_, v| now.duration_since(v.created) <= PAIR_TTL);
    g.starts.retain(|_, ts| {
        ts.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        !ts.is_empty()
    });
}

fn locked_until(g: &mut State, ip: &str) -> Option<Instant> {
    let now = Instant::now();
    g.wrong_at.retain(|t| now.duration_since(*t) < SETUP_LOCK);
    let mut until = g.lock_until.get(ip).copied();
    if g.wrong_at.len() >= SETUP_ALL_TRIES {
        let all = g.wrong_at[g.wrong_at.len() - SETUP_ALL_TRIES] + SETUP_LOCK;
        if until.is_none_or(|u| all > u) {
            until = Some(all);
        }
    }
    until
}

pub fn rand_code(n: usize) -> String {
    let limit = (256 - 256 % CODE_ALPHABET.len()) as u8;
    let mut out = String::with_capacity(n);
    let mut buf = [0u8; 32];
    while out.len() < n {
        rand_bytes(&mut buf);
        for &b in &buf {
            if b < limit && out.len() < n {
                out.push(CODE_ALPHABET[b as usize % CODE_ALPHABET.len()] as char);
            }
        }
    }
    out
}

pub fn norm_code(s: &str) -> String {
    s.to_ascii_uppercase()
        .bytes()
        .filter(|b| CODE_ALPHABET.contains(b))
        .map(|b| b as char)
        .collect()
}

pub fn show_code(c: &str) -> String {
    if c.len() == 6 {
        format!("{}-{}", &c[..3], &c[3..])
    } else if c.len() == 8 {
        format!("{}-{}", &c[..4], &c[4..])
    } else {
        c.to_string()
    }
}

fn clean_name(s: &str, def: &str) -> String {
    let joined: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed: String = joined.chars().take(60).collect();
    if trimmed.is_empty() {
        def.to_string()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_formatting_and_normalisation() {
        assert_eq!(norm_code("k7m 2xq"), "K7M2XQ");
        assert_eq!(norm_code("K7M-2XQ"), "K7M2XQ");
        assert_eq!(show_code("K7M2XQ"), "K7M-2XQ");
        assert_eq!(show_code("ABCD2345"), "ABCD-2345");
        let c = rand_code(6);
        assert_eq!(c.len(), 6);
        assert!(c.bytes().all(|b| CODE_ALPHABET.contains(&b)));
    }

    #[test]
    fn a_mac_can_pair_and_unknown_kinds_cannot() {
        let p = Pairing::new(None);
        let peer: IpAddr = "10.0.0.5".parse().unwrap();
        let v = p.start("macos", "", peer, "10.0.0.2:8790").unwrap();
        assert!(!v.s("poll").is_empty());
        let waiting = p.waiting();
        assert_eq!(waiting.len(), 1);
        assert_eq!(
            (waiting[0].kind.as_str(), waiting[0].name.as_str()),
            ("macos", "Mac")
        );
        assert!(p.start("toaster", "", peer, "10.0.0.2:8790").is_err());
    }
}
