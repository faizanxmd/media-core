//! Finding the server, getting the apps, and which devices and people belong to it.

use crate::doors::ask::{done, done_with, json, list, map, not_found, refuse, say, say_value};
use crate::doors::ask::{Answer, Ask};
use crate::doors::auth::{Device, Who};
use crate::doors::http::{serve_file, Body, Response};
use crate::doors::pairing::{PendingPair, PollResult};
use crate::json::Value;
use crate::library::profiles::Profile;
use crate::Handle;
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

// The Android apps, as the build left them for this server to hand out.

const APK: &str = "application/vnd.android.package-archive";

pub fn tv_app_version(ask: &Ask) -> Answer {
    app_file(ask, "media-core.json", "application/json")
}

pub fn tv_app(ask: &Ask) -> Answer {
    app_file(ask, "media-core.apk", APK)
}

pub fn phone_app_version(ask: &Ask) -> Answer {
    app_file(ask, "media-core-phone.json", "application/json")
}

pub fn phone_app(ask: &Ask) -> Answer {
    app_file(ask, "media-core-phone.apk", APK)
}

fn app_file(ask: &Ask, name: &str, mime: &str) -> Answer {
    let Some(state) = &ask.app.state else {
        return not_found();
    };
    let r = serve_file(ask.req, &state.join("app").join(name), mime);
    Ok(r.header_if_served("Cache-Control", "no-store"))
}

// First-time setup, and pairing a device: it shows a code, and an admin lets it in.

const NO_SUCH_CODE: &str = "No device is waiting with that code. Codes last 10 minutes.";

fn session_cookie_header(key: &str) -> String {
    format!("mc_session={key}; HttpOnly; SameSite=Strict; Path=/; Max-Age=31536000")
}

pub fn setup_state(ask: &Ask) -> Answer {
    let app = ask.app;
    let mut pairs = vec![
        ("claimed", app.auth.claimed().into()),
        ("name", app.name.as_str().into()),
    ];
    let locked = app.pairing.setup_locked_s(ask.req.peer);
    if locked > 0 {
        pairs.push(("locked_s", locked.into()));
    }
    say(pairs)
}

pub fn setup_claim(ask: &Ask) -> Answer {
    let b = ask.json()?;
    let app = ask.app;
    let (code, name) = (b.s("code"), b.s("name"));
    let (key, out) = app.pairing.claim(code, name, ask.req.peer, &app.auth)?;
    Ok(json(200, &out).header("Set-Cookie", &session_cookie_header(&key)))
}

pub fn pair_start(ask: &Ask) -> Answer {
    let b = ask.json()?;
    let host = ask.req.header("host").unwrap_or("localhost");
    let (kind, name) = (b.s("kind"), b.s("name"));
    say_value(&ask.app.pairing.start(kind, name, ask.req.peer, host)?)
}

/// What a waiting device asks again and again. A browser is let in with a cookie, an app
/// with a key of its own.
pub fn pair_poll(ask: &Ask) -> Answer {
    let b = ask.json()?;
    match ask.app.pairing.poll(b.s("poll"), &ask.app.auth)? {
        PollResult::Pending => say(vec![("state", "pending".into())]),
        PollResult::Denied => say(vec![("state", "denied".into())]),
        PollResult::Expired => Ok(json(404, &map(vec![("state", "expired".into())]))),
        PollResult::Approved {
            token,
            role,
            name,
            kind,
        } => {
            let mut out = vec![
                ("state", "approved".into()),
                ("role", role.into()),
                ("name", name.into()),
            ];
            if kind == "web" {
                return Ok(say(out)?.header("Set-Cookie", &session_cookie_header(&token)));
            }
            out.push(("token", token.into()));
            say(out)
        }
    }
}

pub fn pair_waiting(ask: &Ask) -> Answer {
    match ask.app.pairing.info(ask.parts[0]) {
        Some(device) => say_value(&device.to_json()),
        None => refuse(404, NO_SUCH_CODE),
    }
}

pub fn pair_approve(ask: &Ask) -> Answer {
    let b = ask.json()?;
    let (code, name, role) = (b.s("code"), b.s("name"), b.s("role"));
    match ask.app.pairing.approve(code, name, role) {
        Ok(device) => done_with(vec![("device", device.to_json())]),
        Err(why) => refuse(404, why),
    }
}

pub fn pair_deny(ask: &Ask) -> Answer {
    if ask.app.pairing.deny(ask.json()?.s("code")) {
        done()
    } else {
        refuse(404, NO_SUCH_CODE)
    }
}

pub fn devices(ask: &Ask) -> Answer {
    let paired = ask.app.auth.list_devices();
    let waiting = ask.app.pairing.waiting();
    let paired: Vec<Value> = paired.iter().map(Device::to_public_json).collect();
    let waiting: Vec<Value> = waiting.iter().map(PendingPair::to_json).collect();
    say(vec![
        ("devices", paired.into()),
        ("waiting", waiting.into()),
    ])
}

pub fn revoke(ask: &Ask) -> Answer {
    let id = ask.parts[0];
    match ask.app.auth.revoke_device(id) {
        Ok(true) => {
            ask.core.disconnect_device(id);
            done()
        }
        Ok(false) => refuse(404, "device not found"),
        Err(e) => refuse(400, e.to_string()),
    }
}

// The people who watch.

pub fn profiles(ask: &Ask) -> Answer {
    list("profiles", &ask.app.profiles.list(), Profile::to_json)
}

pub fn profile_add(ask: &Ask) -> Answer {
    let b = ask.json()?;
    say_value(&ask.app.profiles.create(b.s("name"))?.to_json())
}

pub fn profile_rename(ask: &Ask) -> Answer {
    let b = ask.json()?;
    let renamed = ask.app.profiles.rename(ask.parts[0], b.s("name"))?;
    say_value(&renamed.to_json())
}

/// Deletes a profile. Its viewing history stops being collected, then goes with it. The
/// profile is gone either way; a failure there says so, and `telemetry/delete` can retry
/// with the same id.
pub fn profile_delete(ask: &Ask) -> Answer {
    let id = ask.parts[0];
    ask.app.profiles.delete(id)?;
    let journal = &ask.app.journal;
    let stop = map(vec![("profile", id.into()), ("viewing", false.into())]);
    let stopped = journal.book.change(&stop);
    let gone = stopped.and_then(|()| journal.forget(false, true, Some(id)));
    match gone {
        Ok(()) => done(),
        Err(e) => refuse(
            500,
            format!("profile deleted, but not its viewing history: {e}"),
        ),
    }
}
