//! The plays as text, from what `/api/v2/journal/plays` answers: for `core-engine diag`, and for
//! whoever looks into a problem.

use super::events;
use super::plays::short;
use shared::json::Value;
use std::io::{Read, Write};
use std::time::Duration;

fn list<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k).map(Value::arr).unwrap_or_default()
}

fn or<'a>(s: &'a str, instead: &'a str) -> &'a str {
    if s.is_empty() {
        instead
    } else {
        s
    }
}

fn megabytes(n: f64) -> String {
    format!("{:.1} MB", n / 1e6)
}

/// A line for each playing, newest first.
pub fn summary(v: &Value) -> String {
    let mut out = String::new();
    for (label, key) in [("LIVE", "live"), ("RECENT", "recent")] {
        for play in list(v, key) {
            out += &format!("{label:6} {}\n", play_line(play));
        }
    }
    for s in list(v, "engine_only").iter().take(10) {
        out += &format!(
            "ENGINE {} {} open={} sent={}{} end={} path={}\n",
            s.s("kind"),
            or(s.s("device"), "local"),
            s.get("open").and_then(Value::bool).unwrap_or(false),
            megabytes(s.n("media_bytes_sent")),
            upstream(s),
            or(s.s("end"), "-"),
            s.s("path")
        );
    }
    if out.is_empty() {
        out = "no recent playback attempts\n".into();
    }
    out
}

/// Every crash the apps told of, newest first, with its stack.
pub fn crashes(v: &Value) -> String {
    let mut out = String::new();
    for c in list(v, "crashes") {
        out += &format!(
            "{} at={} {} {} ({})\n{}\n{}\n\n",
            c.s("kind"),
            c.n("at") as i64,
            c.s("platform"),
            c.s("app_version"),
            c.s("system"),
            c.s("message"),
            c.s("detail")
        );
    }
    if out.is_empty() {
        out = "no crashes\n".into();
    }
    out
}

fn play_line(play: &Value) -> String {
    let nothing = Value::obj();
    let report = play.get("client").unwrap_or(&nothing);
    let device = or(play.s("device"), "local");
    let outcome = report.s("outcome");
    let mut line = format!("{} {device} {outcome:<15}", play.s("platform"));
    if let Some(ms) = report.get("first_frame_ms").and_then(Value::num) {
        line += &format!(" start={:.1}s", ms / 1000.0);
    }
    for k in ["seeks", "stalls", "errors"] {
        if report.n(k) > 0.0 {
            line += &format!(" {k}={}", report.n(k));
        }
    }
    if let Some(ms) = report.get("position_ms").and_then(Value::num) {
        line += &format!(" playhead={}s", (ms / 1000.0) as i64);
    }
    if !report.s("cause").is_empty() {
        let (cause, error) = (report.s("cause"), report.s("error"));
        line += &format!(" cause={cause} error=\"{error}\"");
    }
    for s in list(play, "engine") {
        line += &format!(" | engine {}", s.s("kind"));
        line += &if s.s("kind") == "http" {
            let asked = megabytes(s.n("bytes_asked"));
            format!(" requests={} asked={asked}", s.n("requests"))
        } else {
            let sent = megabytes(s.n("media_bytes_sent"));
            format!(" {} open={}ms sent={sent}", s.s("warmth"), s.n("open_ms"))
        };
        line += &upstream(s);
        if !matches!(s.s("end"), "" | "ok") {
            line += &format!(" end=\"{}\"", s.s("end"));
        }
    }
    line + &format!(" path={}", play.s("path"))
}

/// How TorBox did: its mean wait for an answer, and whatever went wrong.
fn upstream(sending: &Value) -> String {
    let mut text = String::new();
    let Some(up) = sending.get("upstream") else {
        return text;
    };
    if let Some(ms) = up.get("first_byte_ms").and_then(Value::num) {
        text += &format!(" upstream_first_byte={ms}ms");
    }
    for k in ["timeouts", "fallbacks", "reconnects"] {
        if up.n(k) > 0.0 {
            text += &format!(" upstream_{k}={}", up.n(k));
        }
    }
    text
}

/// What the viewer did in one playing, as a script the player's tests can play again
/// (`playback::player::report::parse_scenario`). The rest is in there as comments. None:
/// there is no such playing.
pub fn scenario(v: &Value, id: &str) -> Option<String> {
    let mut plays = list(v, "live").iter().chain(list(v, "recent"));
    let play = plays.find(|p| p.s("attempt") == id)?;
    let report = play.get("client")?;
    let (platform, version) = (play.s("platform"), play.s("app_version"));
    let mut out = format!(
        "# attempt {id}: {platform} {version}, {}",
        report.s("outcome")
    );
    if !report.s("cause").is_empty() {
        out += &format!(" ({}: {})", report.s("cause"), report.s("error"));
    }
    out.push('\n');
    for (ms, kind, detail) in events(report) {
        out += &match kind {
            "play" | "pause" | "seek" | "skip" | "scrub" | "commit_scrub" | "audio"
            | "subtitle" => {
                // `to_ms=600000 pos_ms=…` is told by its first number.
                let first = detail.split_whitespace().next();
                let to = first.and_then(|w| w.split_once('='));
                let to = to.map(|(_, n)| format!(" {n}")).unwrap_or_default();
                format!("{ms} {kind}{to}\n")
            }
            _ => format!("# {ms} {kind} {detail}\n"),
        };
    }
    Some(out)
}

/// Asks the server on this computer. `addr` is where its web page is.
pub fn ask_server(addr: &str, key: Option<&str>, what: &str) -> Result<Value, String> {
    let mut s = std::net::TcpStream::connect(addr).map_err(|e| format!("{addr}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let key = key.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
    let ask = format!(
        "GET /api/v2/journal/{what} HTTP/1.1\r\nHost: localhost\r\n{key}Connection: close\r\n\r\n"
    );
    let mut answer = String::new();
    s.write_all(ask.as_bytes())
        .and_then(|()| s.read_to_string(&mut answer))
        .map_err(|e| e.to_string())?;
    let (head, body) = answer.split_once("\r\n\r\n").ok_or("no answer")?;
    let body = body.trim();
    match head.split(' ').nth(1).unwrap_or("") {
        "200" => shared::json::parse(body),
        status => Err(format!(
            "HTTP {status}: {} (run on the server; give CORE_ENGINE_TOKEN or start it with --open)",
            short(body, 200)
        )),
    }
}
