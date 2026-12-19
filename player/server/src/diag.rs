//! Playback diagnostics: what the engine saw of each `core://` connection, and what the apps
//! report of each playback attempt, tied together for `/api/v2/diag`.
//!
//! Kept in memory only and bounded (`MAX_ENGINE`, `MAX_ATTEMPTS`): a restart forgets it, and
//! nothing here is written to disk or sent anywhere. The engine side is updated a few times
//! per connection (open, start, every few hundred packets, close), never per packet.
//!
//! An attempt is matched to the engine's connections by device, the path asked for, and
//! time. The bytes the engine sent are shown as sent, never as watched: what the viewer saw
//! is the app's playhead.

use crate::json::Value;
use coreplayer::io::{ByteSource, SourceStats};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

/// Engine connections remembered (open and recent).
pub const MAX_ENGINE: usize = 200;
/// App reports remembered.
pub const MAX_ATTEMPTS: usize = 100;
/// Events kept from one app report.
const MAX_REPORT_EVENTS: usize = 200;
/// An attempt not heard from in this long is listed as recent, not live.
const LIVE_FOR: Duration = Duration::from_secs(45);
/// How far before an attempt's start its connections may have opened (a prewarm).
const MATCH_SLACK: Duration = Duration::from_secs(150);
/// A connection may open a little after an attempt's latest report (a reconnect between
/// reports is caught by the next one; a finished attempt's window closes here).
const REPORT_GRACE: Duration = Duration::from_secs(5);
/// A starting or playing attempt not heard from in this long, with none of its engine
/// connections still open, is kept as `unfinished`. The apps report every 30 s while a
/// session lives, paused or not, so this is twenty missed reports.
pub const UNFINISHED_AFTER: Duration = Duration::from_secs(10 * 60);

/// How a connection began on the engine.
#[derive(Clone, Debug, Default)]
pub struct Start {
    pub kind: &'static str,
    pub session: u64,
    /// The session's media payload counter (`PlaybackGuard::media_bytes`).
    pub media_bytes: Option<Arc<AtomicU64>>,
    /// OPEN to manifest sent.
    pub open_ms: u64,
    /// Whether the parsed film was ready (`hot`, `forked`) or read afresh (`cold`).
    pub warmth: &'static str,
    /// Cloud films: read through the disk cache.
    pub cached: Option<bool>,
    /// Cloud films: opening the upstream source.
    pub source_ms: Option<u64>,
    /// Cloud films read through the disk cache: what its upstream requests met.
    pub upstream: Option<Upstream>,
}

/// Where a connection's upstream figures are read, and what they were when it opened: the
/// cached file is shared, so a connection's share is the difference.
#[derive(Clone, Debug)]
pub struct Upstream {
    source: Weak<dyn ByteSource>,
    base: SourceStats,
}

impl Upstream {
    /// None for a source that keeps no upstream figures (a direct link, a local file).
    pub fn of(src: &Arc<dyn ByteSource>) -> Option<Upstream> {
        let base = src.stats();
        base.upstream.map(|_| Upstream {
            source: Arc::downgrade(src),
            base,
        })
    }
}

/// One connection's share of the cloud origin's figures (`UpstreamStats`), apart from the
/// app's own reconnects to the engine.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct UpShare {
    requests: i64,
    first_byte_ms_total: i64,
    /// The latest wait, when there was one in this share.
    first_byte_ms_last: Option<i64>,
    timeouts: i64,
    fallbacks: i64,
    reconnects: i64,
}

impl UpShare {
    fn between(base: &SourceStats, now: &SourceStats) -> Option<UpShare> {
        let (b, n) = (base.upstream?, now.upstream?);
        let d = |x: u64, y: u64| x.saturating_sub(y) as i64;
        let requests = d(n.answered.into(), b.answered.into());
        Some(UpShare {
            requests,
            first_byte_ms_total: d(n.first_byte_ms_total, b.first_byte_ms_total),
            first_byte_ms_last: (requests > 0).then_some(n.first_byte_ms_last.into()),
            timeouts: d(n.timeouts.into(), b.timeouts.into()),
            fallbacks: d(n.fallbacks.into(), b.fallbacks.into()),
            reconnects: d(now.reconnects.into(), base.reconnects.into()),
        })
    }

    fn add(self, o: UpShare) -> UpShare {
        UpShare {
            requests: self.requests + o.requests,
            first_byte_ms_total: self.first_byte_ms_total + o.first_byte_ms_total,
            first_byte_ms_last: o.first_byte_ms_last.or(self.first_byte_ms_last),
            timeouts: self.timeouts + o.timeouts,
            fallbacks: self.fallbacks + o.fallbacks,
            reconnects: self.reconnects + o.reconnects,
        }
    }

    /// The mean wait for headers; none when no request was answered.
    fn first_byte_ms(&self) -> Option<i64> {
        (self.requests > 0).then(|| self.first_byte_ms_total / self.requests)
    }

    fn to_json(self) -> Value {
        let mut o = Value::obj();
        o.push("requests", self.requests);
        if let Some(ms) = self.first_byte_ms() {
            o.push("first_byte_ms", ms);
        }
        if let Some(ms) = self.first_byte_ms_last {
            o.push("first_byte_last_ms", ms);
        }
        o.push("timeouts", self.timeouts);
        o.push("fallbacks", self.fallbacks);
        o.push("reconnects", self.reconnects);
        o
    }
}

struct EngineRec {
    conn: u64,
    device: Option<String>,
    path: String,
    opened: Instant,
    start: Option<Start>,
    seeks: u64,
    scrubs: u64,
    /// When it closed, and how: `ok` (the player left), or the error.
    closed: Option<(Instant, String)>,
    /// The counter's last value, kept once the session is gone.
    media_final: u64,
    /// HTTP only: range requests folded into this record, how many are being answered
    /// now, and the bytes they asked for (what was sent may be less: a player may hang up).
    requests: u64,
    active: u64,
    bytes_asked: u64,
    /// The upstream figures as the connection ended (`engine_upstream`).
    upstream_final: Option<SourceStats>,
}

impl EngineRec {
    /// This connection's share of the upstream figures: final once it ended, else live.
    fn upstream(&self) -> Option<UpShare> {
        let up = self.start.as_ref()?.upstream.as_ref()?;
        let now = match self.upstream_final {
            Some(f) => f,
            None => up.source.upgrade()?.stats(),
        };
        UpShare::between(&up.base, &now)
    }
}

/// HTTP requests of one device for one path this close together are one record.
const HTTP_FOLD: Duration = Duration::from_secs(30);
/// HTTP records count from here, apart from `core://` connection ids.
const HTTP_IDS: u64 = 1 << 48;

/// One HTTP stream request being answered; dropping it (the response written or the player
/// gone) closes its share of the record.
pub struct HttpGuard {
    diag: std::sync::Weak<Diag>,
    conn: u64,
}

impl Drop for HttpGuard {
    fn drop(&mut self) {
        if let Some(d) = self.diag.upgrade() {
            d.with(self.conn, |e| {
                e.active = e.active.saturating_sub(1);
                if e.active == 0 {
                    e.closed = Some((Instant::now(), "ok".into()));
                    e.media_final = e.bytes_asked;
                }
            });
        }
    }
}

struct Attempt {
    id: String,
    device: Option<String>,
    platform: String,
    app_version: String,
    path: String,
    /// When this attempt began, from the report's age.
    began: Instant,
    heard: Instant,
    reports: u32,
    /// The latest report, trimmed to the fields below.
    report: Value,
    /// What playback health has of it so far.
    recorded: Recorded,
    /// Track choices up to this time (ms into the attempt) have been handed on.
    choices_upto: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recorded {
    No,
    /// Kept as `unfinished`: a later final report replaces that row.
    Unfinished,
    /// Its final report is kept.
    Final,
}

/// What one app report adds beyond the live view.
#[derive(Debug, Default, PartialEq)]
pub struct Reported {
    /// The attempt just finished: its playback health row.
    pub health: Option<crate::telemetry::AttemptRow>,
    /// The item played (the path, less `/api/v1/stream/` for HTTP).
    pub title: String,
    /// Sound and subtitle choices not handed on before: (`audio`|`subtitle`, what, picked
    /// by the viewer).
    pub choices: Vec<(String, String, bool)>,
}

#[derive(Default)]
struct Inner {
    engine: VecDeque<EngineRec>,
    attempts: VecDeque<Attempt>,
    next_http: u64,
}

#[derive(Default)]
pub struct Diag {
    inner: Mutex<Inner>,
}

/// The fields of the Core Player report kept (`coreplayer::engine::diag`). Anything else a
/// client sends is dropped.
const NUMBERS: &[&str] = &[
    "age_ms",
    "first_frame_ms",
    "first_audio_ms",
    "startup_ms",
    "last_seek_ms",
    "position_ms",
    "duration_ms",
    "buffer_ahead_ms",
    "buffer_bytes",
    "seeks",
    "stalls",
    "stall_ms",
    "video_stalls",
    "errors",
    "network_trouble",
    "network_bytes",
    "network_rate",
    "reconnects",
    "frames_shown",
    "frames_dropped",
    "dropped_events",
];
const STRINGS: &[(&str, usize)] = &[
    ("outcome", 24),
    ("cause", 24),
    ("error", 200),
    ("video_decoder", 80),
    ("audio_path", 80),
    ("shadow_read_ahead", 10),
];
const BOOLS: &[&str] = &["playing", "prewarmed"];

/// A path as both sides name it: no leading `/`, no query or fragment.
pub fn norm_path(p: &str) -> String {
    let p = p.split(['?', '#']).next().unwrap_or("");
    p.trim_start_matches('/').chars().take(300).collect()
}

fn short(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Diag {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A `core://` OPEN arrived for `path`.
    pub fn engine_open(&self, conn: u64, device: Option<String>, path: &str) {
        let mut g = self.lock();
        Self::make_room(&mut g);
        g.engine.push_back(EngineRec {
            conn,
            device,
            path: norm_path(path),
            opened: Instant::now(),
            start: None,
            seeks: 0,
            scrubs: 0,
            closed: None,
            media_final: 0,
            requests: 0,
            active: 0,
            bytes_asked: 0,
            upstream_final: None,
        });
    }

    fn make_room(g: &mut Inner) {
        if g.engine.len() >= MAX_ENGINE {
            // The oldest closed one goes; with every one still open, the oldest.
            let i = g
                .engine
                .iter()
                .position(|e| e.closed.is_some())
                .unwrap_or(0);
            g.engine.remove(i);
        }
    }

    /// An HTTP stream request (`/api/v1/stream/…`) is being answered with `bytes`. A
    /// player's range requests for one film fold into one record while they keep coming.
    pub fn http_request(
        self: &Arc<Self>,
        device: Option<String>,
        path: &str,
        bytes: u64,
        cloud: bool,
    ) -> HttpGuard {
        let path = norm_path(path);
        let now = Instant::now();
        let mut g = self.lock();
        let fold = g.engine.iter_mut().rev().find(|e| {
            e.conn >= HTTP_IDS
                && e.device == device
                && e.path == path
                && e.closed
                    .as_ref()
                    .is_none_or(|(at, _)| now.duration_since(*at) < HTTP_FOLD)
        });
        let conn = match fold {
            Some(e) => {
                e.requests += 1;
                e.active += 1;
                e.bytes_asked += bytes;
                e.closed = None;
                e.conn
            }
            None => {
                Self::make_room(&mut g);
                g.next_http += 1;
                let conn = HTTP_IDS + g.next_http;
                g.engine.push_back(EngineRec {
                    conn,
                    device,
                    path,
                    opened: now,
                    start: Some(Start {
                        kind: "http",
                        cached: cloud.then_some(true),
                        ..Default::default()
                    }),
                    seeks: 0,
                    scrubs: 0,
                    closed: None,
                    media_final: 0,
                    requests: 1,
                    active: 1,
                    bytes_asked: bytes,
                    upstream_final: None,
                });
                conn
            }
        };
        HttpGuard {
            diag: Arc::downgrade(self),
            conn,
        }
    }

    /// Who it turned out to be, once the key was checked.
    pub fn engine_device(&self, conn: u64, device: Option<String>) {
        self.with(conn, |e| e.device = device);
    }

    fn with(&self, conn: u64, f: impl FnOnce(&mut EngineRec)) {
        let mut g = self.lock();
        if let Some(e) = g.engine.iter_mut().rev().find(|e| e.conn == conn) {
            f(e);
        }
    }

    /// The manifest went out: the film is open.
    pub fn engine_started(&self, conn: u64, start: Start) {
        self.with(conn, |e| e.start = Some(start));
    }

    /// Seeks and scrubs since the last call.
    pub fn engine_progress(&self, conn: u64, seeks: u64, scrubs: u64) {
        if seeks > 0 || scrubs > 0 {
            self.with(conn, |e| {
                e.seeks += seeks;
                e.scrubs += scrubs;
            });
        }
    }

    /// The upstream figures as the connection lets its source go.
    pub fn engine_upstream(&self, conn: u64, stats: SourceStats) {
        self.with(conn, |e| e.upstream_final = Some(stats));
    }

    /// The connection ended: `Ok` when the player left, else why.
    pub fn engine_closed(&self, conn: u64, result: Result<(), String>) {
        self.with(conn, |e| {
            e.media_final = e
                .start
                .as_ref()
                .and_then(|s| s.media_bytes.as_ref())
                .map_or(0, |m| m.load(Ordering::Relaxed));
            let how = match result {
                Ok(()) => "ok".to_string(),
                Err(m) => short(&m, 200),
            };
            e.closed = Some((Instant::now(), how));
        });
    }

    /// An app's report of one attempt (`POST /api/v1/diag`). `device` is who sent it. The
    /// first report saying the attempt finished also comes back as a playback health row.
    pub fn report(&self, device: Option<String>, body: &Value) -> Result<Reported, String> {
        let id = body.s("attempt");
        if !valid_id(id) {
            return Err("attempt must be 8-64 letters, digits, - or _".into());
        }
        let Some(rep) = body.get("report").filter(|r| matches!(r, Value::Obj(_))) else {
            return Err("report must be an object".into());
        };
        let mut kept = Value::obj();
        for k in NUMBERS {
            if let Some(n) = rep.get(k).and_then(Value::num) {
                kept.push(k, n);
            }
        }
        for (k, n) in STRINGS {
            if let Some(s) = rep.get(k).and_then(Value::str) {
                kept.push(k, short(s, *n));
            }
        }
        for k in BOOLS {
            if let Some(b) = rep.get(k).and_then(Value::bool) {
                kept.push(k, b);
            }
        }
        let events: Vec<Value> = rep
            .get("events")
            .map(Value::arr)
            .unwrap_or_default()
            .iter()
            .rev()
            .take(MAX_REPORT_EVENTS)
            .rev()
            .filter_map(|e| {
                let a = e.arr();
                let ms = a.first()?.num()?;
                let kind = short(a.get(1)?.str()?, 24);
                let detail = short(a.get(2).and_then(Value::str).unwrap_or(""), 200);
                Some(Value::Arr(vec![ms.into(), kind.into(), detail.into()]))
            })
            .collect();
        kept.push("events", events);
        let now = Instant::now();
        let age = Duration::from_millis(rep.n("age_ms").clamp(0.0, 86_400_000.0) as u64);
        let began = now.checked_sub(age).unwrap_or(now);
        let mut g = self.lock();
        let same = |a: &Attempt| a.id == id && a.device == device;
        if let Some(i) = g.attempts.iter().position(same) {
            let a = &mut g.attempts[i];
            a.heard = now;
            a.reports += 1;
            a.report = kept;
            // Heard from again after it was kept as unfinished: still going, or about to say
            // how it ended; either way its row is replaced, never added to.
            if a.recorded == Recorded::Unfinished {
                a.recorded = Recorded::No;
            }
            return Ok(reported(&mut g, i));
        }
        if g.attempts.len() >= MAX_ATTEMPTS {
            g.attempts.pop_front();
        }
        g.attempts.push_back(Attempt {
            id: id.to_string(),
            device,
            platform: short(body.s("platform"), 24),
            app_version: short(body.s("app_version"), 40),
            path: norm_path(match body.s("path") {
                "" => rep.s("path"),
                p => p,
            }),
            began,
            heard: now,
            reports: 1,
            report: kept,
            recorded: Recorded::No,
            choices_upto: -1.0,
        });
        let i = g.attempts.len() - 1;
        Ok(reported(&mut g, i))
    }

    /// Attempts that stopped reporting while starting or playing, with none of their engine
    /// connections still open, as `unfinished` health rows: once each, until heard from again.
    /// Not a crash: the app may have been closed, lost the network or the TV turned off.
    pub fn sweep_unfinished(&self) -> Vec<crate::telemetry::AttemptRow> {
        self.sweep_unfinished_at(Instant::now())
    }

    /// `sweep_unfinished`, saying what time it is.
    pub fn sweep_unfinished_at(&self, now: Instant) -> Vec<crate::telemetry::AttemptRow> {
        let mut g = self.lock();
        let quiet: Vec<usize> = (0..g.attempts.len())
            .filter(|&i| {
                let a = &g.attempts[i];
                a.recorded == Recorded::No
                    && running(a.report.s("outcome"))
                    && now.saturating_duration_since(a.heard) >= UNFINISHED_AFTER
            })
            .collect();
        if quiet.is_empty() {
            return Vec::new();
        }
        let owner = assign(&g);
        let mut rows = Vec::new();
        for i in quiet {
            let busy = g.engine.iter().enumerate().any(|(ei, e)| {
                owner[ei] == Owner::Attempt(i) && (e.closed.is_none() || e.active > 0)
            });
            if busy {
                continue;
            }
            let last = g.attempts[i].report.s("outcome").to_string();
            rows.push(health_row(&g, &owner, i, "unfinished", &last, false));
            g.attempts[i].recorded = Recorded::Unfinished;
        }
        rows
    }

    /// Live and recent attempts, newest first, each with the engine connections it used;
    /// then engine connections no report claimed (older apps, refusals, prewarms not played).
    pub fn to_json(&self) -> Value {
        let g = self.lock();
        let now = Instant::now();
        let owner = assign(&g);
        let mut live = Vec::new();
        let mut recent = Vec::new();
        for (ai, a) in g.attempts.iter().enumerate().rev() {
            let mut o = Value::obj();
            o.push("attempt", a.id.as_str());
            if let Some(d) = &a.device {
                o.push("device", d.as_str());
            }
            o.push("platform", a.platform.as_str());
            o.push("app_version", a.app_version.as_str());
            o.push("path", a.path.as_str());
            o.push("began_s_ago", now.duration_since(a.began).as_secs() as i64);
            o.push("heard_s_ago", now.duration_since(a.heard).as_secs() as i64);
            o.push("reports", a.reports as i64);
            o.push("client", a.report.clone());
            let mut engine = Vec::new();
            for (i, e) in g.engine.iter().enumerate() {
                if owner[i] == Owner::Attempt(ai) {
                    engine.push(engine_json(e, now));
                }
            }
            o.push("engine", engine);
            if running(a.report.s("outcome")) && now.duration_since(a.heard) < LIVE_FOR {
                live.push(o);
            } else {
                recent.push(o);
            }
        }
        let unclaimed: Vec<Value> = g
            .engine
            .iter()
            .enumerate()
            .rev()
            .filter(|(i, _)| !matches!(owner[*i], Owner::Attempt(_)))
            .map(|(i, e)| {
                let mut o = engine_json(e, now);
                if owner[i] == Owner::Ambiguous {
                    o.push("ambiguous", true);
                }
                o
            })
            .collect();
        let mut v = Value::obj();
        v.push("live", live);
        v.push("recent", recent);
        v.push("engine_only", unclaimed);
        v
    }
}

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

fn running(outcome: &str) -> bool {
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
        out = "no playback attempts since the engine started\n".into();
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
                .map(|(_, n)| format!(" {n}"))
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

/// Who an engine record belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    None,
    Attempt(usize),
    /// Several attempts could own it and nothing tells them apart: left unmatched.
    Ambiguous,
}

/// Whether `e` could belong to `a`: the same device and path, opened from a little before
/// the attempt began (a prewarm) to just after its latest report.
fn could_own(a: &Attempt, e: &EngineRec) -> bool {
    let near = e.opened + MATCH_SLACK >= a.began && e.opened <= a.heard + REPORT_GRACE;
    !a.path.is_empty() && e.path == a.path && e.device == a.device && near
}

/// Gives each engine record to at most one attempt. Of the candidates, the one that began
/// most recently before the connection opened owns it (a retry owns its own connections,
/// not its predecessor's); a connection opened before every candidate began (a prewarm)
/// goes to the earliest. Without a device id (the token, this computer) players can't be
/// told apart, so a record with more than one candidate is left ambiguous rather than
/// guessed.
fn assign(g: &Inner) -> Vec<Owner> {
    g.engine
        .iter()
        .map(|e| {
            let cands: Vec<(usize, &Attempt)> = g
                .attempts
                .iter()
                .enumerate()
                .filter(|(_, a)| could_own(a, e))
                .collect();
            match cands.len() {
                0 => return Owner::None,
                1 => return Owner::Attempt(cands[0].0),
                _ if e.device.is_none() => return Owner::Ambiguous,
                _ => {}
            }
            let before = cands
                .iter()
                .filter(|(_, a)| a.began <= e.opened)
                .max_by_key(|(_, a)| a.began);
            let pick = before.or_else(|| cands.iter().min_by_key(|(_, a)| a.began));
            pick.map_or(Owner::None, |(i, _)| Owner::Attempt(*i))
        })
        .collect()
}

fn reported(g: &mut Inner, i: usize) -> Reported {
    let health = finished(g, i);
    let a = &mut g.attempts[i];
    let title = a
        .path
        .strip_prefix("api/v1/stream/")
        .unwrap_or(&a.path)
        .to_string();
    let mut choices = Vec::new();
    let mut upto = a.choices_upto;
    for e in a.report.get("events").map(Value::arr).unwrap_or_default() {
        let f = e.arr();
        let (Some(ms), Some(kind)) = (
            f.first().and_then(Value::num),
            f.get(1).and_then(Value::str),
        ) else {
            continue;
        };
        let Some(which) = kind.strip_prefix("choice_") else {
            continue;
        };
        if ms <= a.choices_upto {
            continue;
        }
        upto = upto.max(ms);
        let detail = f.get(2).and_then(Value::str).unwrap_or("");
        let (what, how) = detail.rsplit_once('|').unwrap_or((detail, "auto"));
        choices.push((which.to_string(), what.to_string(), how == "picked"));
    }
    a.choices_upto = upto;
    Reported {
        health,
        title,
        choices,
    }
}

/// The health row for attempt `i` if it has just finished: no title, path or device.
fn finished(g: &mut Inner, i: usize) -> Option<crate::telemetry::AttemptRow> {
    let a = &g.attempts[i];
    let outcome = a.report.s("outcome");
    if a.recorded == Recorded::Final || outcome.is_empty() || running(outcome) {
        return None;
    }
    let owner = assign(g);
    let (outcome, cause) = (outcome.to_string(), a.report.s("cause").to_string());
    let row = health_row(g, &owner, i, &outcome, &cause, true);
    g.attempts[i].recorded = Recorded::Final;
    Some(row)
}

/// Attempt `i`'s health row from its latest report and the engine connection it used.
/// Figures the report didn't carry stay unknown.
fn health_row(
    g: &Inner,
    owner: &[Owner],
    i: usize,
    outcome: &str,
    cause: &str,
    final_report: bool,
) -> crate::telemetry::AttemptRow {
    let a = &g.attempts[i];
    let engine = g
        .engine
        .iter()
        .enumerate()
        .rev()
        .find(|(ei, _)| owner[*ei] == Owner::Attempt(i))
        .map(|(_, e)| e);
    let started = engine.and_then(|e| e.start.as_ref());
    // Every connection of the attempt that kept upstream figures; none known: unknown.
    let upstream = g
        .engine
        .iter()
        .enumerate()
        .filter(|(ei, _)| owner[*ei] == Owner::Attempt(i))
        .filter_map(|(_, e)| e.upstream())
        .reduce(UpShare::add);
    let source = match engine {
        Some(_) => started.map_or("not_started", |s| s.kind),
        None if a.path.starts_with("api/v1/stream/") => "http",
        None => "unknown",
    };
    let r = &a.report;
    let num = |k: &str| r.get(k).and_then(Value::num).map(|n| n as i64);
    let n = |k: &str| num(k).unwrap_or(0);
    crate::telemetry::AttemptRow {
        attempt: a.id.clone(),
        final_report,
        engine_version: crate::VERSION.to_string(),
        engine_build: crate::telemetry::engine_build().to_string(),
        platform: a.platform.clone(),
        app_version: a.app_version.clone(),
        source: source.to_string(),
        outcome: outcome.to_string(),
        cause: cause.to_string(),
        startup_ms: num("first_frame_ms"),
        stalls: n("stalls"),
        stall_ms: n("stall_ms"),
        seeks: n("seeks"),
        errors: n("errors"),
        reconnects: n("reconnects"),
        seek_ms: (n("seeks") > 0 && n("last_seek_ms") > 0).then(|| n("last_seek_ms")),
        played_ms: num("first_frame_ms").map(|f| (n("age_ms") - f).max(0)),
        open_ms: started.map(|s| s.open_ms as i64),
        warmth: started.map_or("", |s| s.warmth).to_string(),
        shadow_read_ahead: r.s("shadow_read_ahead").to_string(),
        network_rate: num("network_rate"),
        network_trouble: num("network_trouble"),
        buffer_ahead_ms: num("buffer_ahead_ms"),
        frames_shown: num("frames_shown"),
        frames_dropped: num("frames_dropped"),
        video_decoder: r.s("video_decoder").to_string(),
        audio_path: r.s("audio_path").to_string(),
        upstream_first_byte_ms: upstream.and_then(|u| u.first_byte_ms()),
        upstream_timeouts: upstream.map(|u| u.timeouts),
        upstream_fallbacks: upstream.map(|u| u.fallbacks),
        upstream_reconnects: upstream.map(|u| u.reconnects),
    }
}

fn engine_json(e: &EngineRec, now: Instant) -> Value {
    let mut o = Value::obj();
    o.push("conn", e.conn as i64);
    if let Some(d) = &e.device {
        o.push("device", d.as_str());
    }
    o.push("path", e.path.as_str());
    o.push(
        "opened_s_ago",
        now.duration_since(e.opened).as_secs() as i64,
    );
    match &e.start {
        Some(s) => {
            o.push("kind", s.kind);
            o.push("session_id", s.session as i64);
            o.push("open_ms", s.open_ms as i64);
            o.push("warmth", s.warmth);
            if let Some(c) = s.cached {
                o.push("cached", c);
            }
            if let Some(ms) = s.source_ms {
                o.push("source_ms", ms as i64);
            }
            if let Some(u) = e.upstream() {
                o.push("upstream", u.to_json());
            }
            if s.kind == "http" {
                o.push("requests", e.requests as i64);
                o.push("bytes_asked", e.bytes_asked as i64);
            } else {
                let sent = match (&e.closed, &s.media_bytes) {
                    (None, Some(m)) => m.load(Ordering::Relaxed),
                    _ => e.media_final,
                };
                o.push("media_bytes_sent", sent as i64);
            }
        }
        None => o.push("kind", "not_started"),
    }
    o.push("seeks", e.seeks as i64);
    o.push("scrubs", e.scrubs as i64);
    match &e.closed {
        Some((at, how)) => {
            o.push("open", false);
            o.push("secs", at.duration_since(e.opened).as_secs() as i64);
            o.push("end", how.as_str());
        }
        None => {
            o.push("open", true);
            o.push("secs", now.duration_since(e.opened).as_secs() as i64);
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    fn body(id: &str, path: &str, outcome: &str) -> Value {
        parse(&format!(
            r#"{{"attempt":"{id}","platform":"tv","app_version":"1.2","path":"{path}",
            "report":{{"outcome":"{outcome}","age_ms":1500,"position_ms":4000,
            "secret":"dropped","events":[[0,"phase","opening"],[900,"first_frame",""],"junk"]}}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn track_choices_are_handed_on_once_each() {
        let d = Diag::default();
        let with = |events: &str| {
            parse(&format!(
                r#"{{"attempt":"0123456789abcdef","platform":"tv","path":"/api/v1/stream/film-7",
                "report":{{"outcome":"playing","age_ms":1000,"events":[{events}]}}}}"#
            ))
            .unwrap()
        };
        let first = d
            .report(
                None,
                &with(r#"[10,"choice_audio","eng|aac|auto"],[20,"first_frame",""]"#),
            )
            .unwrap();
        assert_eq!(first.title, "film-7");
        assert_eq!(first.choices, [("audio".into(), "eng|aac".into(), false)]);
        let next = d
            .report(
                None,
                &with(
                    r#"[10,"choice_audio","eng|aac|auto"],[500,"choice_subtitle","off|picked"],
                    [600,"choice_audio","fre|ac3|picked"]"#,
                ),
            )
            .unwrap();
        assert_eq!(
            next.choices,
            [
                ("subtitle".into(), "off".into(), true),
                ("audio".into(), "fre|ac3".into(), true)
            ]
        );
        assert!(d
            .report(None, &with(r#"[600,"choice_audio","fre|ac3|picked"]"#))
            .unwrap()
            .choices
            .is_empty());
    }

    #[test]
    fn a_report_joins_its_engine_connection_and_keeps_only_known_fields() {
        let d = Diag::default();
        let tv = Some("tv-1".to_string());
        d.engine_open(7, tv.clone(), "/item-42");
        let counter = Arc::new(AtomicU64::new(0));
        d.engine_started(
            7,
            Start {
                kind: "local_core",
                session: 3,
                media_bytes: Some(counter.clone()),
                open_ms: 12,
                warmth: "hot",
                ..Default::default()
            },
        );
        counter.store(5_000, Ordering::Relaxed);
        d.engine_progress(7, 2, 0);
        // Another device's connection to the same film isn't this attempt's.
        d.engine_open(8, Some("phone".into()), "item-42");
        d.report(
            tv.clone(),
            &body("abcdef0123456789", "/item-42?x=1", "playing"),
        )
        .unwrap();
        let v = d.to_json();
        let live = v.get("live").unwrap().arr();
        assert_eq!(live.len(), 1, "{}", v.to_json());
        let a = &live[0];
        assert!(a.get("client").unwrap().get("secret").is_none());
        assert_eq!(a.get("client").unwrap().n("position_ms"), 4000.0);
        assert_eq!(
            a.get("client").unwrap().get("events").unwrap().arr().len(),
            2
        );
        let eng = a.get("engine").unwrap().arr();
        assert_eq!(eng.len(), 1);
        assert_eq!(eng[0].n("media_bytes_sent"), 5000.0);
        assert_eq!(eng[0].n("seeks"), 2.0);
        assert_eq!(v.get("engine_only").unwrap().arr().len(), 1);

        // Closing keeps the final count; a finished attempt moves to recent.
        d.engine_closed(7, Ok(()));
        counter.store(9_999, Ordering::Relaxed);
        let row = d
            .report(tv.clone(), &body("abcdef0123456789", "item-42", "closed"))
            .unwrap()
            .health
            .expect("a finished attempt becomes a health row");
        assert_eq!(
            (
                row.source.as_str(),
                row.outcome.as_str(),
                row.platform.as_str()
            ),
            ("local_core", "closed", "tv")
        );
        // Only once.
        let again = d.report(tv, &body("abcdef0123456789", "item-42", "closed"));
        assert_eq!(again.unwrap().health, None);
        let v = d.to_json();
        assert!(v.get("live").unwrap().arr().is_empty());
        let r = &v.get("recent").unwrap().arr()[0];
        assert_eq!(r.n("reports"), 3.0);
        let eng = &r.get("engine").unwrap().arr()[0];
        assert_eq!((eng.n("media_bytes_sent"), eng.s("end")), (5000.0, "ok"));
    }

    #[test]
    fn bad_reports_are_refused_and_memory_stays_bounded() {
        let d = Diag::default();
        assert!(d.report(None, &body("short", "x", "playing")).is_err());
        assert!(d
            .report(None, &body("has space in it", "x", "playing"))
            .is_err());
        let no_report = parse(r#"{"attempt":"abcdef0123456789"}"#).unwrap();
        assert!(d.report(None, &no_report).is_err());
        for i in 0..(MAX_ATTEMPTS + 10) {
            d.report(None, &body(&format!("attempt{i:06}"), "x", "ended"))
                .unwrap();
        }
        for i in 0..(MAX_ENGINE as u64 + 10) {
            d.engine_open(i, None, "x");
        }
        let g = d.lock();
        assert_eq!(
            (g.attempts.len(), g.engine.len()),
            (MAX_ATTEMPTS, MAX_ENGINE)
        );
    }

    #[test]
    fn the_summary_is_one_line_an_attempt() {
        let d = Diag::default();
        d.engine_open(1, None, "x");
        d.report(None, &body("abcdef0123456789", "x", "failed_start"))
            .unwrap();
        let s = summary(&d.to_json());
        assert_eq!(s.lines().count(), 1, "{s}");
        assert!(s.starts_with("RECENT tv local failed_start"), "{s}");
        assert!(
            s.contains("| engine not_started") && s.contains("path=x"),
            "{s}"
        );
        assert!(summary(&Diag::default().to_json()).starts_with("no playback"));
    }

    #[test]
    fn a_report_becomes_a_scenario() {
        let d = Diag::default();
        let b = parse(
            r#"{"attempt":"abcdef0123456789","platform":"tv","app_version":"2",
            "report":{"outcome":"failed","cause":"connection","error":"io: reset",
            "events":[[0,"phase","opening"],[1200,"seek","to_ms=600000"],[1300,"skip","by_ms=-10000"],
            [1500,"stall",""],[1600,"pause",""]]}}"#,
        )
        .unwrap();
        d.report(None, &b).unwrap();
        let s = scenario(&d.to_json(), "abcdef0123456789").unwrap();
        assert_eq!(
            s,
            "# attempt abcdef0123456789: tv 2, failed (connection: io: reset)\n\
             # 0 phase opening\n1200 seek 600000\n1300 skip -10000\n# 1500 stall \n1600 pause\n"
        );
        assert!(scenario(&d.to_json(), "nope").is_none());
    }

    /// Sets when engine record `conn` opened and when attempt `id` began, `secs` ago.
    fn at(d: &Diag, conn: Option<(u64, u64)>, attempt: Option<(&str, u64)>) {
        let now = Instant::now();
        let mut g = d.lock();
        if let Some((c, secs)) = conn {
            let e = g.engine.iter_mut().find(|e| e.conn == c).unwrap();
            e.opened = now - Duration::from_secs(secs);
        }
        if let Some((id, secs)) = attempt {
            let a = g.attempts.iter_mut().find(|a| a.id == id).unwrap();
            a.began = now - Duration::from_secs(secs);
        }
    }

    fn owners(d: &Diag) -> Vec<(String, Vec<i64>)> {
        let v = d.to_json();
        ["live", "recent"]
            .iter()
            .flat_map(|k| v.get(k).unwrap().arr().to_vec())
            .map(|a| {
                let mut c: Vec<i64> = a
                    .get("engine")
                    .unwrap()
                    .arr()
                    .iter()
                    .map(|e| e.n("conn") as i64)
                    .collect();
                c.sort();
                (a.s("attempt").to_string(), c)
            })
            .collect()
    }

    #[test]
    fn a_retry_owns_its_own_connections_and_a_prewarm_goes_to_the_first() {
        let d = Diag::default();
        let tv = Some("tv".to_string());
        for c in [1, 2, 3] {
            d.engine_open(c, tv.clone(), "film");
        }
        d.report(tv.clone(), &body("attempt-first-1", "film", "failed_start"))
            .unwrap();
        d.report(tv.clone(), &body("attempt-retry-2", "film", "playing"))
            .unwrap();
        // conn 1: a prewarm 100 s ago; conn 2: the first attempt's, 60 s ago; conn 3: the retry's.
        at(&d, Some((1, 100)), Some(("attempt-first-1", 60)));
        at(&d, Some((2, 59)), Some(("attempt-retry-2", 20)));
        at(&d, Some((3, 19)), None);
        let o = owners(&d);
        assert!(o.contains(&("attempt-retry-2".into(), vec![3])), "{o:?}");
        assert!(o.contains(&("attempt-first-1".into(), vec![1, 2])), "{o:?}");
    }

    #[test]
    fn players_without_a_device_are_not_guessed_between() {
        let d = Diag::default();
        d.engine_open(1, None, "film");
        d.report(None, &body("local-player-a", "film", "playing"))
            .unwrap();
        d.report(None, &body("local-player-b", "film", "playing"))
            .unwrap();
        let v = d.to_json();
        assert!(owners(&d).iter().all(|(_, c)| c.is_empty()));
        let lone = &v.get("engine_only").unwrap().arr()[0];
        assert_eq!(lone.get("ambiguous").unwrap().bool(), Some(true));
        // A connection opened after a finished attempt's last report isn't its.
        let d = Diag::default();
        d.report(None, &body("local-player-c", "film", "closed"))
            .unwrap();
        d.engine_open(2, None, "film");
        at(&d, Some((2, 0)), Some(("local-player-c", 120)));
        d.lock().attempts[0].heard = Instant::now() - Duration::from_secs(60);
        assert!(owners(&d)[0].1.is_empty());
    }

    #[test]
    fn paths_compare_without_slashes_or_queries() {
        assert_eq!(norm_path("/Movies/A.mkv?token=x"), "Movies/A.mkv");
        assert_eq!(norm_path("id#frag"), "id");
    }

    #[test]
    fn a_quiet_attempt_is_kept_once_as_unfinished_unless_its_connection_is_open() {
        let d = Diag::default();
        let tv = Some("tv".to_string());
        let playing = parse(
            r#"{"attempt":"attempt-quiet-1","platform":"tv","app_version":"1","path":"film",
            "report":{"outcome":"playing","age_ms":60000,"first_frame_ms":900,
            "network_rate":2500000,"buffer_ahead_ms":30000,"video_decoder":"c2.hw.hevc"}}"#,
        )
        .unwrap();
        d.engine_open(1, tv.clone(), "film");
        assert_eq!(d.report(tv.clone(), &playing).unwrap().health, None);
        let later = Instant::now() + UNFINISHED_AFTER + Duration::from_secs(1);
        // Still streaming from the engine: active playback, not lost.
        assert!(d.sweep_unfinished_at(later).is_empty());
        assert!(d.sweep_unfinished_at(Instant::now()).is_empty());
        d.engine_closed(1, Ok(()));
        let rows = d.sweep_unfinished_at(later);
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(
            (r.outcome.as_str(), r.cause.as_str(), r.final_report),
            ("unfinished", "playing", false)
        );
        assert_eq!(
            (r.network_rate, r.buffer_ahead_ms, r.frames_dropped),
            (Some(2_500_000), Some(30_000), None)
        );
        assert_eq!(r.video_decoder, "c2.hw.hevc");
        assert_eq!(r.engine_version, crate::VERSION);
        assert!(d.sweep_unfinished_at(later).is_empty(), "once only");
        // The final report comes after all: the same attempt, now final.
        let closed = parse(
            r#"{"attempt":"attempt-quiet-1","platform":"tv","path":"film",
            "report":{"outcome":"closed","age_ms":70000,"first_frame_ms":900}}"#,
        )
        .unwrap();
        let fin = d.report(tv.clone(), &closed).unwrap().health.unwrap();
        assert_eq!(
            (fin.attempt.as_str(), fin.final_report),
            ("attempt-quiet-1", true)
        );
        assert!(d.report(tv, &closed).unwrap().health.is_none());
        assert!(d.sweep_unfinished_at(later).is_empty());
    }

    /// A cached cloud source whose upstream figures the test sets.
    struct Upstreamed(Mutex<SourceStats>);

    impl ByteSource for Upstreamed {
        fn len(&self) -> Option<u64> {
            Some(1)
        }
        fn read_at(&self, _: u64, _: &mut [u8]) -> coreplayer::Result<usize> {
            Ok(0)
        }
        fn stats(&self) -> SourceStats {
            *self.0.lock().unwrap()
        }
    }

    #[test]
    fn a_connections_upstream_share_reaches_the_view_and_the_health_row() {
        use coreplayer::io::UpstreamStats;
        let at = |answered, total, last, timeouts, fallbacks, reconnects| SourceStats {
            reconnects,
            upstream: Some(UpstreamStats {
                answered,
                first_byte_ms_total: total,
                first_byte_ms_last: last,
                first_byte_ms_max: last,
                timeouts,
                fallbacks,
            }),
            ..Default::default()
        };
        // A prewarm already met the origin once: only what came after is this connection's.
        let src = Arc::new(Upstreamed(Mutex::new(at(1, 900, 900, 0, 0, 0))));
        let dyn_src: Arc<dyn ByteSource> = src.clone();
        let d = Diag::default();
        let tv = Some("tv".to_string());
        d.engine_open(1, tv.clone(), "film");
        d.engine_started(
            1,
            Start {
                kind: "cloud_core",
                upstream: Upstream::of(&dyn_src),
                ..Default::default()
            },
        );
        *src.0.lock().unwrap() = at(4, 900 + 1400 + 1500 + 1300, 1300, 1, 1, 2);
        let v = d.to_json();
        let up = v.get("engine_only").unwrap().arr()[0]
            .get("upstream")
            .cloned()
            .unwrap();
        assert_eq!(
            (
                up.n("requests"),
                up.n("first_byte_ms"),
                up.n("first_byte_last_ms")
            ),
            (3.0, 1400.0, 1300.0)
        );
        assert_eq!(
            (up.n("timeouts"), up.n("fallbacks"), up.n("reconnects")),
            (1.0, 1.0, 2.0)
        );
        assert!(summary(&v).contains("upstream_first_byte=1400ms upstream_timeouts=1"));
        // Kept as the connection let go of its source, after which it can't be read.
        d.engine_upstream(1, src.stats());
        drop((src, dyn_src));
        d.engine_closed(1, Ok(()));
        let closed = parse(
            r#"{"attempt":"attempt-up-1","platform":"tv","app_version":"1","path":"film",
            "report":{"outcome":"closed","age_ms":60000,"first_frame_ms":900,"reconnects":0}}"#,
        )
        .unwrap();
        let r = d.report(tv, &closed).unwrap().health.unwrap();
        assert_eq!(r.reconnects, 0, "the app's own reconnects stay apart");
        assert_eq!(
            (
                r.upstream_first_byte_ms,
                r.upstream_timeouts,
                r.upstream_fallbacks,
                r.upstream_reconnects
            ),
            (Some(1400), Some(1), Some(1), Some(2))
        );

        // A local film keeps no upstream figures: unknown, not zero.
        d.engine_open(2, Some("tv".into()), "local");
        d.engine_started(
            2,
            Start {
                kind: "local_core",
                ..Default::default()
            },
        );
        d.engine_closed(2, Ok(()));
        let local = parse(
            r#"{"attempt":"attempt-up-2","platform":"tv","app_version":"1","path":"local",
            "report":{"outcome":"closed","age_ms":60000,"first_frame_ms":900}}"#,
        )
        .unwrap();
        let r = d.report(Some("tv".into()), &local).unwrap().health.unwrap();
        assert_eq!(
            (r.upstream_first_byte_ms, r.upstream_fallbacks),
            (None, None)
        );
    }
}
