//! Human-readable summary, replayable scenario exporter, and local HTTP fetch for `core-engine diag`.

use crate::json::Value;
use std::time::Duration;

/// A connection's upstream figures for the summary: the wait for headers, and anything
/// that went wrong.
fn upstream_text(e: &Value) -> String {
    let mut t = String::new();
    if let Some(u) = e.get("upstream") {
        if u.get("first_byte_ms").is_some() {
            t += &format!(" upstream_first_byte={}ms", u.n("first_byte_ms"));
        }
        for k in ["timeouts", "fallbacks", "reconnects"] {
            if u.n(k) > 0.0 {
                t += &format!(" upstream_{k}={}", u.n(k));
            }
        }
    }
    t
}

pub(super) fn running(outcome: &str) -> bool {
    matches!(outcome, "starting" | "playing")
}

/// `/api/v2/diag` as a few plain lines, newest first: for `core-engine diag` and agents.
pub fn summary(v: &Value) -> String {
    fn mb(n: f64) -> String {
        format!("{:.1} MB", n / 1e6)
    }
    let mut out = String::new();
    for (label, key) in [("LIVE", "live"), ("RECENT", "recent")] {
        for a in v.get(key).map(Value::arr).unwrap_or_default() {
            let c = a.get("client").cloned().unwrap_or_else(Value::obj);
            let mut line = format!(
                "{label:6} {} {} {:<15}",
                a.s("platform"),
                match a.s("device") {
                    "" => "local",
                    d => d,
                },
                c.s("outcome")
            );
            if c.get("first_frame_ms").and_then(Value::num).is_some() {
                line += &format!(" start={:.1}s", c.n("first_frame_ms") / 1000.0);
            }
            for k in ["seeks", "stalls", "errors"] {
                if c.n(k) > 0.0 {
                    line += &format!(" {k}={}", c.n(k));
                }
            }
            if c.get("position_ms").is_some() {
                line += &format!(" playhead={}s", (c.n("position_ms") / 1000.0) as i64);
            }
            if !c.s("cause").is_empty() {
                line += &format!(" cause={} error=\"{}\"", c.s("cause"), c.s("error"));
            }
            for e in a.get("engine").map(Value::arr).unwrap_or_default() {
                line += &if e.s("kind") == "http" {
                    format!(
                        " | engine http requests={} asked={}",
                        e.n("requests"),
                        mb(e.n("bytes_asked"))
                    )
                } else {
                    format!(
                        " | engine {} {} open={}ms sent={}",
                        e.s("kind"),
                        e.s("warmth"),
                        e.n("open_ms"),
                        mb(e.n("media_bytes_sent"))
                    )
                };
                line += &upstream_text(e);
                if !e.s("end").is_empty() && e.s("end") != "ok" {
                    line += &format!(" end=\"{}\"", e.s("end"));
                }
            }
            line += &format!(" path={}", a.s("path"));
            out += line.trim_end();
            out.push('\n');
        }
    }
    let lone = v.get("engine_only").map(Value::arr).unwrap_or_default();
    for e in lone.iter().take(10) {
        out += &format!(
            "ENGINE {} {} open={} sent={}{} end={} path={}\n",
            e.s("kind"),
            match e.s("device") {
                "" => "local",
                d => d,
            },
            e.get("open").and_then(Value::bool).unwrap_or(false),
            mb(e.n("media_bytes_sent")),
            upstream_text(e),
            match e.s("end") {
                "" => "-",
                x => x,
            },
            e.s("path")
        );
    }
    if out.is_empty() {
        out = "no recent playback attempts\n".into();
    }
    out
}

/// Attempt `id`'s app events (from `/api/v2/diag`) as a scenario Core Player's tests replay
/// (`coreplayer::engine::diag::parse_scenario`): its commands as steps, everything else (the
/// outcome, stalls, network trouble, errors) as comments. None: no such attempt.
pub fn scenario(v: &Value, id: &str) -> Option<String> {
    const COMMANDS: &[&str] = &[
        "play",
        "pause",
        "seek",
        "skip",
        "scrub",
        "commit_scrub",
        "audio",
        "subtitle",
    ];
    let a = ["live", "recent"]
        .iter()
        .flat_map(|k| v.get(k).map(Value::arr).unwrap_or_default())
        .find(|a| a.s("attempt") == id)?;
    let c = a.get("client").cloned().unwrap_or_else(Value::obj);
    let mut out = format!(
        "# attempt {id}: {} {}, {}",
        a.s("platform"),
        a.s("app_version"),
        c.s("outcome")
    );
    if !c.s("cause").is_empty() {
        out += &format!(" ({}: {})", c.s("cause"), c.s("error"));
    }
    out.push('\n');
    for e in c.get("events").map(Value::arr).unwrap_or_default() {
        let f = e.arr();
        let (Some(ms), Some(kind)) = (
            f.first().and_then(Value::num),
            f.get(1).and_then(Value::str),
        ) else {
            continue;
        };
        let detail = f.get(2).and_then(Value::str).unwrap_or("");
        if COMMANDS.contains(&kind) {
            let arg = detail
                .split_once('=')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .map(|n| format!(" {n}"))
                .unwrap_or_default();
            out += &format!("{} {kind}{arg}\n", ms as u64);
        } else {
            out += &format!("# {} {kind} {detail}\n", ms as u64);
        }
    }
    Some(out)
}

/// Asks the engine on this computer (`addr`, its HTTP API) for `/api/v2/diag`.
pub fn fetch_local(addr: &str, token: Option<&str>) -> Result<Value, String> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(addr).map_err(|e| format!("{addr}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    write!(
        s,
        "GET /api/v2/diag HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n"
    )
    .map_err(|e| e.to_string())?;
    let mut resp = String::new();
    s.read_to_string(&mut resp).map_err(|e| e.to_string())?;
    let (head, body) = resp.split_once("\r\n\r\n").ok_or("no answer")?;
    let status = head.split(' ').nth(1).unwrap_or("");
    if status != "200" {
        return Err(format!(
            "HTTP {status}: {} (run on the server; give CORE_ENGINE_TOKEN or start it with --open)",
            body.trim()
        ));
    }
    // A chunked body never comes from this server's API: one JSON document.
    crate::json::parse(body.trim()).map_err(|e| e.to_string())
}
