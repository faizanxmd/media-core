//! First-time setup, and which devices belong to this server: a new one shows a code, and an
//! admin lets it in.

use crate::doors::ask::{done, done_with, json, map, refuse, say, say_value, Answer, Ask};
use crate::doors::auth::Device;
use crate::doors::pairing::{PendingPair, PollResult};
use shared::json::Value;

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

pub fn all(ask: &Ask) -> Answer {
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
