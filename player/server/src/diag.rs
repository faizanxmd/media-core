//! Playback diagnostics: what the engine saw of each `core://` connection, and what the apps
//! report of each playback attempt, tied together for `/api/v2/diag`.
//!
//! Live records are bounded by `MAX_ENGINE` and `MAX_ATTEMPTS`. With playback health on,
//! local snapshots survive restarts. The engine side is updated a few times
//! per connection (open, start, every few hundred packets, close), never per packet.
//!
//! An attempt is matched to the engine's connections by device, the path asked for, and
//! time. The bytes the engine sent are shown as sent, never as watched: what the viewer saw
//! is the app's playhead.

mod history;
pub(crate) use history::Snapshot;

use crate::json::Value;
use coreplayer::io::{ByteSource, CacheCoverage, SourceStats, UpstreamEvent};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Engine connections remembered (open and recent).
pub const MAX_ENGINE: usize = 200;
/// App reports remembered.
pub const MAX_ATTEMPTS: usize = 100;
/// Events kept from one app report.
const MAX_REPORT_EVENTS: usize = 200;
/// Events kept per engine connection (seeks, scrubs, upstream waits/timeouts/reconnects).
const MAX_ENGINE_EVENTS: usize = 1000;
/// Sustained viewing window after navigation to count playback as recovered without stalling.
const SUSTAINED_WINDOW_MS: i64 = 3_000;

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}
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
    /// Cloud films read through the disk cache: cache coverage when the connection opened.
    pub cache_before: Option<CacheCoverage>,
}

/// Where a connection's upstream figures are read, and what they were when it opened: the
/// cached file is shared, so a connection's share is the difference.
#[derive(Clone, Debug)]
pub struct Upstream {
    source: Weak<dyn ByteSource>,
    base: SourceStats,
    /// Sequence number of the last upstream event already drained (starts at open).
    seq: u64,
}

impl Upstream {
    /// None for a source that keeps no upstream figures (a direct link, a local file).
    pub fn of(src: &Arc<dyn ByteSource>) -> Option<Upstream> {
        let base = src.stats();
        let (_, seq, _) = src.upstream_events(u64::MAX);
        base.upstream.map(|_| Upstream {
            source: Arc::downgrade(src),
            base,
            seq,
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
    /// Explicit attempt id sent in `OPEN` by newer clients (prewarm, play, reconnect).
    attempt: Option<String>,
    opened: Instant,
    opened_unix_ms: i64,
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
    /// Cloud cache coverage when the connection closed (if cached).
    cache_after: Option<CacheCoverage>,
    /// Timestamped engine/cache/upstream events (`ms` since `opened`, `kind`, `detail`).
    events: VecDeque<(u64, String, String)>,
    dropped_events: u64,
}

impl EngineRec {
    fn push_event(&mut self, ms: u64, kind: &str, detail: String) {
        if self.events.len() >= MAX_ENGINE_EVENTS {
            self.events.pop_front();
            self.dropped_events += 1;
        }
        self.events
            .push_back((ms, short(kind, 24), short(&detail, 200)));
    }

    /// Pulls any new timestamped upstream events from the shared source into `self.events`.
    fn drain_upstream(&mut self) {
        let (events, next_seq, dropped) = {
            let Some(up) = self.start.as_mut().and_then(|s| s.upstream.as_mut()) else {
                return;
            };
            let Some(src) = up.source.upgrade() else {
                return;
            };
            let (evs, next, drop_n) = src.upstream_events(up.seq);
            up.seq = next;
            (evs, next, drop_n)
        };
        let _ = next_seq;
        self.dropped_events += dropped;
        for UpstreamEvent {
            at, kind, detail, ..
        } in events
        {
            let ms = at.saturating_duration_since(self.opened).as_millis() as u64;
            self.push_event(ms, kind, detail);
        }
    }

    /// This connection's share of the upstream figures: final once it ended, else live.
    fn upstream(&self) -> Option<UpShare> {
        let up = self.start.as_ref()?.upstream.as_ref()?;
        let now = match self.upstream_final {
            Some(f) => f,
            None => up.source.upgrade()?.stats(),
        };
        UpShare::between(&up.base, &now)
    }

    /// Delta of (disk_bytes, mem_bytes, net_bytes) served through the cached source during this connection.
    fn io_bytes(&self) -> Option<(u64, u64, u64)> {
        let up = self.start.as_ref()?.upstream.as_ref()?;
        let now = match self.upstream_final {
            Some(f) => f,
            None => up.source.upgrade()?.stats(),
        };
        Some((
            now.disk_bytes.saturating_sub(up.base.disk_bytes),
            now.mem_bytes.saturating_sub(up.base.mem_bytes),
            now.net_bytes.saturating_sub(up.base.net_bytes),
        ))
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
            d.change(self.conn, |e| {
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
    began_unix_ms: i64,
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
    checkpoint: Option<Instant>,
}

#[derive(Default)]
pub struct Diag {
    inner: Mutex<Inner>,
    history: Option<history::History>,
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
const BOOLS: &[&str] = &["playing", "prewarmed", "ui_telemetry"];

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
        self.engine_open_attempt(conn, device, path, None);
    }

    /// A `core://` OPEN arrived for `path`, optionally carrying the client's explicit `attempt` id.
    pub fn engine_open_attempt(
        &self,
        conn: u64,
        device: Option<String>,
        path: &str,
        attempt: Option<String>,
    ) {
        let attempt = attempt.filter(|a| valid_id(a));
        let mut g = self.lock();
        Self::make_room(&mut g);
        g.engine.push_back(EngineRec {
            conn,
            device,
            path: norm_path(path),
            attempt,
            opened: Instant::now(),
            opened_unix_ms: unix_now_ms(),
            start: None,
            seeks: 0,
            scrubs: 0,
            closed: None,
            media_final: 0,
            requests: 0,
            active: 0,
            bytes_asked: 0,
            upstream_final: None,
            cache_after: None,
            events: VecDeque::new(),
            dropped_events: 0,
        });
        self.save_engine(&g, conn);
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
                    attempt: None,
                    opened: now,
                    opened_unix_ms: unix_now_ms(),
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
                    cache_after: None,
                    events: VecDeque::new(),
                    dropped_events: 0,
                });
                conn
            }
        };
        self.save_engine(&g, conn);
        HttpGuard {
            diag: Arc::downgrade(self),
            conn,
        }
    }

    /// Who it turned out to be, once the key was checked.
    pub fn engine_device(&self, conn: u64, device: Option<String>) {
        self.change(conn, |e| e.device = device);
    }

    fn with(&self, conn: u64, f: impl FnOnce(&mut EngineRec)) {
        let mut g = self.lock();
        if let Some(e) = g.engine.iter_mut().rev().find(|e| e.conn == conn) {
            f(e);
        }
    }

    fn change(&self, conn: u64, f: impl FnOnce(&mut EngineRec)) {
        let mut g = self.lock();
        if let Some(e) = g.engine.iter_mut().rev().find(|e| e.conn == conn) {
            f(e);
            self.save_engine(&g, conn);
        }
    }

    /// The manifest went out: the film is open.
    pub fn engine_started(&self, conn: u64, start: Start) {
        self.change(conn, |e| {
            let ms = e.opened.elapsed().as_millis() as u64;
            let mut detail = format!("open_ms={} warmth={}", start.open_ms, start.warmth);
            if let Some(c) = start.cached {
                detail += &format!(" cached={c}");
            }
            if let Some(cov) = start.cache_before {
                detail += &format!(" cache_b={}/{}", cov.cached_bytes, cov.total_bytes);
            }
            e.start = Some(start);
            e.push_event(ms, "manifest", detail);
            e.drain_upstream();
        });
    }

    /// Records a timestamped engine event (seek, scrub, etc.) on connection `conn`.
    pub fn engine_event(&self, conn: u64, kind: &str, detail: String) {
        self.with(conn, |e| {
            e.drain_upstream();
            let ms = e.opened.elapsed().as_millis() as u64;
            e.push_event(ms, kind, detail);
        });
    }

    /// Records the cloud cache coverage as the connection ends.
    pub fn engine_cache_after(&self, conn: u64, cov: CacheCoverage) {
        self.with(conn, |e| e.cache_after = Some(cov));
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
        self.with(conn, |e| {
            e.drain_upstream();
            e.upstream_final = Some(stats);
        });
    }

    /// The connection ended: `Ok` when the player left, else why.
    pub fn engine_closed(&self, conn: u64, result: Result<(), String>) {
        self.change(conn, |e| {
            e.drain_upstream();
            e.media_final = e
                .start
                .as_ref()
                .and_then(|s| s.media_bytes.as_ref())
                .map_or(0, |m| m.load(Ordering::Relaxed));
            let how = match result {
                Ok(()) => "ok".to_string(),
                Err(m) => short(&m, 200),
            };
            let ms = e.opened.elapsed().as_millis() as u64;
            e.push_event(ms, "close", format!("end={how}"));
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
        let now_unix_ms = unix_now_ms();
        let age_ms = rep.n("age_ms").clamp(0.0, 86_400_000.0) as u64;
        let age = Duration::from_millis(age_ms);
        let began = now.checked_sub(age).unwrap_or(now);
        let began_unix_ms = now_unix_ms.saturating_sub(age_ms as i64);
        let mut g = self.lock();
        let same = |a: &Attempt| a.id == id && a.device == device;
        if let Some(i) = g.attempts.iter().position(same) {
            let a = &mut g.attempts[i];
            // A delayed heartbeat must not replace the final persisted outcome.
            if a.recorded == Recorded::Final && running(kept.s("outcome")) {
                return Ok(Reported::default());
            }
            a.heard = now;
            a.reports += 1;
            a.report = kept;
            // Heard from again after it was kept as unfinished: still going, or about to say
            // how it ended; either way its row is replaced, never added to.
            if a.recorded == Recorded::Unfinished {
                a.recorded = Recorded::No;
            }
            self.save_attempt(&g, i);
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
            began_unix_ms,
            heard: now,
            reports: 1,
            report: kept,
            recorded: Recorded::No,
            choices_upto: -1.0,
        });
        let i = g.attempts.len() - 1;
        self.save_attempt(&g, i);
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
        let mut g = self.lock();
        let now = Instant::now();
        for e in g.engine.iter_mut() {
            if e.closed.is_none() {
                e.drain_upstream();
            }
        }
        let owner = assign(&g);
        let attempts = g
            .attempts
            .iter()
            .rev()
            .map(|a| Snapshot::attempt(a, now))
            .collect();
        let engine = g
            .engine
            .iter()
            .enumerate()
            .rev()
            .map(|(i, e)| self.engine_snapshot(&g, e, owner[i], now))
            .collect();
        drop(g);
        // Never hold the playback lock across SQLite reads.
        let history = self
            .history
            .as_ref()
            .map(|h| h.store.diagnostics())
            .unwrap_or_default();
        history::combine(attempts, engine, history)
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

/// Who an engine record belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    None,
    Attempt(usize),
    /// Several attempts could own it and nothing tells them apart: left unmatched.
    Ambiguous,
}

/// Whether `e` could belong to `a` under the legacy heuristic: the same device and path,
/// opened from a little before the attempt began (a prewarm) to just after its latest report.
/// Finished attempts never claim connections opened after their final report (e.g. a next
/// prewarm opened seconds after close).
fn could_own(a: &Attempt, e: &EngineRec) -> bool {
    if let Some(aid) = &e.attempt {
        return a.id == *aid && (e.device.is_none() || a.device == e.device);
    }
    let end_limit = if running(a.report.s("outcome")) {
        a.heard + REPORT_GRACE
    } else {
        a.heard
    };
    let near = e.opened + MATCH_SLACK >= a.began && e.opened <= end_limit;
    !a.path.is_empty() && e.path == a.path && e.device == a.device && near
}

/// Gives each engine record to at most one attempt. When the connection carried an explicit
/// `attempt` id, it matches ONLY that attempt (or stays unclaimed if no report exists, e.g.
/// an unplayed prewarm). Otherwise, the legacy fallback picks the candidate that began most
/// recently before the connection opened (or the earliest candidate for a prewarm), without
/// attributing a connection opened after a closed attempt to that closed attempt.
fn assign(g: &Inner) -> Vec<Owner> {
    g.engine.iter().map(|e| owner_of(g, e)).collect()
}

fn owner_of(g: &Inner, e: &EngineRec) -> Owner {
    if let Some(aid) = &e.attempt {
        let mut matches = g
            .attempts
            .iter()
            .enumerate()
            .filter(|(_, a)| a.id == *aid && (e.device.is_none() || a.device == e.device));
        return match (matches.next(), matches.next()) {
            (Some((i, _)), None) => Owner::Attempt(i),
            (Some(_), Some(_)) => Owner::Ambiguous,
            (None, _) => Owner::None,
        };
    }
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

fn coverage_json(c: CacheCoverage) -> Value {
    let mut o = Value::obj();
    o.push("cached_bytes", c.cached_bytes as i64);
    o.push("total_bytes", c.total_bytes as i64);
    if c.total_bytes > 0 {
        let pct = (c.cached_bytes as f64 / c.total_bytes as f64 * 1000.0).round() / 10.0;
        o.push("pct", pct);
    }
    o.push("mem_bytes", c.mem_bytes as i64);
    o.push("disk_degraded", c.disk_degraded);
    o
}

fn engine_json(e: &EngineRec, now: Instant) -> Value {
    let mut o = Value::obj();
    o.push("conn", e.conn as i64);
    if let Some(d) = &e.device {
        o.push("device", d.as_str());
    }
    if let Some(aid) = &e.attempt {
        o.push("attempt_id", aid.as_str());
    }
    o.push("path", e.path.as_str());
    o.push(
        "opened_s_ago",
        now.duration_since(e.opened).as_secs() as i64,
    );
    o.push("opened_unix_ms", e.opened_unix_ms);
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
            if let Some(cov) = s.cache_before {
                o.push("cache_before", coverage_json(cov));
            }
            if let Some(cov) = e.cache_after {
                o.push("cache_after", coverage_json(cov));
            }
            if let Some((disk_b, mem_b, net_b)) = e.io_bytes() {
                o.push("disk_bytes", disk_b as i64);
                o.push("mem_bytes", mem_b as i64);
                o.push("net_bytes", net_b as i64);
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
    if !e.events.is_empty() {
        let mut evs: Vec<(u64, &str, &str)> = e
            .events
            .iter()
            .map(|(ms, k, d)| (*ms, k.as_str(), d.as_str()))
            .collect();
        evs.sort_by_key(|(ms, _, _)| *ms);
        let arr: Vec<Value> = evs
            .into_iter()
            .map(|(ms, k, d)| Value::Arr(vec![(ms as i64).into(), k.into(), d.into()]))
            .collect();
        o.push("events", arr);
    }
    if e.dropped_events > 0 {
        o.push("dropped_events", e.dropped_events as i64);
    }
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

/// Merges overlapping `[start, end)` intervals (ms) and returns sorted disjoint intervals.
fn merge_intervals(mut ivs: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    ivs.retain(|(s, e)| e > s);
    ivs.sort_by_key(|(s, e)| (*s, *e));
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (s, e) in ivs {
        if let Some(last) = out.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        out.push((s, e));
    }
    out
}

fn intervals_total(ivs: &[(i64, i64)]) -> i64 {
    ivs.iter().map(|(s, e)| (e - s).max(0)).sum()
}

fn p_sorted(sorted: &[i64], pct: usize) -> i64 {
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

/// Computes a deterministic Quality of Experience summary from an attempt's client report
/// and linked engine connections. Never invents zeros for unavailable metrics: missing
/// signals stay omitted / `unknown`.
pub(super) fn qoe_summary(client: &Value, engines: &[Value]) -> Value {
    let mut q = Value::obj();
    let events = client.get("events").map(Value::arr).unwrap_or_default();
    let age_ms = client
        .get("age_ms")
        .and_then(Value::num)
        .map(|n| n.max(0.0) as i64);
    let first_frame_ms = client
        .get("first_frame_ms")
        .and_then(Value::num)
        .map(|n| n.max(0.0) as i64);
    let dropped_events = client
        .get("dropped_events")
        .and_then(Value::num)
        .map(|n| n.max(0.0) as i64)
        .unwrap_or(0);
    let end_ms = age_ms.unwrap_or_else(|| {
        events
            .last()
            .and_then(|e| e.arr().first()?.num())
            .map_or(0, |n| n.max(0.0) as i64)
    });

    let mut ui_reported = client
        .get("ui_telemetry")
        .and_then(Value::bool)
        .unwrap_or(false);

    let mut viewing_interruptions: Vec<(i64, i64)> = Vec::new();
    let mut nav_intervals: Vec<(i64, i64)> = Vec::new();
    let mut pause_intervals: Vec<(i64, i64)> = Vec::new();
    let mut spinner_intervals: Vec<(i64, i64)> = Vec::new();
    let mut warning_intervals: Vec<(i64, i64)> = Vec::new();
    let mut freeze_intervals: Vec<(i64, i64)> = Vec::new();

    let mut nav_starts: Vec<(i64, Option<i64>, Option<i64>)> = Vec::new(); // (start, seek_frame, ready)
    let mut open_stall: Option<i64> = None;
    let mut open_nav: Option<i64> = None;
    let mut open_pause: Option<i64> = None;
    let mut open_spinner: Option<(i64, bool)> = None; // (start, is_nav)
    let mut open_warning: Option<i64> = None;
    let mut open_freeze: Option<i64> = None;
    let mut open_net: Option<i64> = None;

    let mut viewing_stalls: i64 = 0;
    let mut warning_count: i64 = 0;
    let mut freeze_count: i64 = 0;
    let mut confirmed_net_events: i64 = 0;

    for ev in events {
        let a = ev.arr();
        let (Some(ms_f), Some(kind)) = (
            a.first().and_then(Value::num),
            a.get(1).and_then(Value::str),
        ) else {
            continue;
        };
        let ms = ms_f.max(0.0) as i64;
        let detail = a.get(2).and_then(Value::str).unwrap_or("");
        let phase_name = detail.split_whitespace().next().unwrap_or("");

        match kind {
            "seek" | "skip" | "commit_scrub" => {
                if let Some(s) = open_stall.take() {
                    viewing_interruptions.push((s, ms));
                }
                if let Some(s) = open_nav.replace(ms) {
                    nav_intervals.push((s, ms));
                }
                nav_starts.push((ms, None, None));
            }
            "seek_frame" => {
                if let Some(last) = nav_starts.last_mut() {
                    if last.1.is_none() {
                        last.1 = Some(ms);
                    }
                }
            }
            "stall" => {
                viewing_stalls += 1;
                if open_stall.is_none() {
                    open_stall = Some(ms);
                }
            }
            "phase" if phase_name == "ready" => {
                if let Some(s) = open_stall.take() {
                    viewing_interruptions.push((s, ms));
                }
                if let Some(s) = open_nav.take() {
                    nav_intervals.push((s, ms));
                }
                if let Some(last) = nav_starts.last_mut() {
                    if last.2.is_none() {
                        last.2 = Some(ms);
                    }
                }
            }
            "phase" if matches!(phase_name, "ended" | "failed") => {
                if let Some(s) = open_stall.take() {
                    viewing_interruptions.push((s, ms));
                }
                if let Some(s) = open_nav.take() {
                    nav_intervals.push((s, ms));
                }
            }
            "pause" => {
                if open_pause.is_none() {
                    open_pause = Some(ms);
                }
            }
            "play" => {
                if let Some(s) = open_pause.take() {
                    pause_intervals.push((s, ms));
                }
            }
            "network" => {
                if phase_name == "trouble" {
                    confirmed_net_events += 1;
                    if open_net.is_none() {
                        open_net = Some(ms);
                    }
                } else if phase_name == "recovered" {
                    if let Some(s) = open_net.take() {
                        if open_nav.is_none() {
                            viewing_interruptions.push((s, ms));
                        }
                    }
                }
            }
            "ui_spinner" => {
                ui_reported = true;
                if detail.starts_with("shown") {
                    let is_nav = detail.contains("|nav");
                    if open_spinner.is_none() {
                        open_spinner = Some((ms, is_nav));
                    }
                } else if detail.starts_with("hidden") {
                    if let Some((s, is_nav)) = open_spinner.take() {
                        spinner_intervals.push((s, ms));
                        if !is_nav {
                            viewing_interruptions.push((s, ms));
                        }
                    }
                }
            }
            "ui_warning" => {
                ui_reported = true;
                if detail.starts_with("shown") {
                    warning_count += 1;
                    if let Some(prev) = open_warning.replace(ms) {
                        warning_intervals.push((prev, ms));
                    }
                } else if detail.starts_with("hidden") {
                    if let Some(s) = open_warning.take() {
                        warning_intervals.push((s, ms));
                    }
                }
            }
            "ui_freeze" => {
                ui_reported = true;
                if detail.starts_with("started") {
                    freeze_count += 1;
                    if open_freeze.is_none() {
                        open_freeze = Some(ms);
                    }
                } else if detail.starts_with("ended") {
                    if let Some(s) = open_freeze.take() {
                        freeze_intervals.push((s, ms));
                        viewing_interruptions.push((s, ms));
                    }
                }
            }
            "close" => {
                if let Some(s) = open_stall.take() {
                    viewing_interruptions.push((s, ms));
                }
                if let Some(s) = open_nav.take() {
                    nav_intervals.push((s, ms));
                }
                if let Some(s) = open_pause.take() {
                    pause_intervals.push((s, ms));
                }
                if let Some((s, is_nav)) = open_spinner.take() {
                    spinner_intervals.push((s, ms));
                    if !is_nav {
                        viewing_interruptions.push((s, ms));
                    }
                }
                if let Some(s) = open_warning.take() {
                    warning_intervals.push((s, ms));
                }
                if let Some(s) = open_freeze.take() {
                    freeze_intervals.push((s, ms));
                    viewing_interruptions.push((s, ms));
                }
                if let Some(s) = open_net.take() {
                    if open_nav.is_none() {
                        viewing_interruptions.push((s, ms));
                    }
                }
            }
            _ => {}
        }
    }
    // Close any intervals still open at `end_ms`.
    if let Some(s) = open_stall.take() {
        viewing_interruptions.push((s, end_ms));
    }
    if let Some(s) = open_nav.take() {
        nav_intervals.push((s, end_ms));
    }
    if let Some(s) = open_pause.take() {
        pause_intervals.push((s, end_ms));
    }
    if let Some((s, is_nav)) = open_spinner.take() {
        spinner_intervals.push((s, end_ms));
        if !is_nav {
            viewing_interruptions.push((s, end_ms));
        }
    }
    if let Some(s) = open_warning.take() {
        warning_intervals.push((s, end_ms));
    }
    if let Some(s) = open_freeze.take() {
        freeze_intervals.push((s, end_ms));
        viewing_interruptions.push((s, end_ms));
    }

    let merged_interruptions = merge_intervals(viewing_interruptions);
    let merged_nav = merge_intervals(nav_intervals);
    let merged_spinner = merge_intervals(spinner_intervals);
    let merged_warning = merge_intervals(warning_intervals);
    let merged_freeze = merge_intervals(freeze_intervals);

    // Interruption time without double counting: prefer merged event intervals when events
    // exist and none were dropped; otherwise fall back to reported `stall_ms` if larger.
    let reported_stall_ms = client
        .get("stall_ms")
        .and_then(Value::num)
        .map(|n| n.max(0.0) as i64);
    let interruption_ms = if !merged_interruptions.is_empty() {
        let ev_ms = intervals_total(&merged_interruptions);
        if dropped_events > 0 {
            ev_ms.max(reported_stall_ms.unwrap_or(0))
        } else {
            ev_ms
        }
    } else {
        reported_stall_ms.unwrap_or_default()
    };
    q.push("interruption_ms", interruption_ms);
    q.push(
        "viewing_stalls",
        client
            .get("stalls")
            .and_then(Value::num)
            .map_or(viewing_stalls, |n| (n.max(0.0) as i64).max(viewing_stalls)),
    );
    q.push("navigation_count", nav_starts.len() as i64);
    q.push("navigation_ms", intervals_total(&merged_nav));

    // Seek-to-frame and time-to-sustained playback after navigation.
    let mut seek_to_frame: Vec<i64> = Vec::new();
    let mut time_to_sustained: Vec<i64> = Vec::new();
    for (idx, &(start, sf, ready)) in nav_starts.iter().enumerate() {
        if let Some(f) = sf {
            seek_to_frame.push((f - start).max(0));
        }
        let next_nav = nav_starts
            .get(idx + 1)
            .map_or(end_ms, |(ns, _, _)| *ns)
            .max(start);
        if let Some(r) = ready {
            let mut candidate = r;
            // Advance past any viewing interruption that starts within SUSTAINED_WINDOW_MS of
            // `candidate` before the next navigation or end of attempt.
            for &(is, ie) in &merged_interruptions {
                if ie <= candidate {
                    continue;
                }
                if is >= next_nav {
                    break;
                }
                if is - candidate < SUSTAINED_WINDOW_MS {
                    candidate = ie.min(next_nav);
                } else {
                    break;
                }
            }
            // A short observation or pause cannot prove sustained playback.
            let until = candidate.saturating_add(SUSTAINED_WINDOW_MS);
            if until <= next_nav
                && !pause_intervals
                    .iter()
                    .any(|&(s, e)| s < until && e > candidate)
            {
                time_to_sustained.push((candidate - start).max(0));
            }
        }
    }
    if !seek_to_frame.is_empty() {
        seek_to_frame.sort_unstable();
        q.push("seek_to_frame_p50_ms", p_sorted(&seek_to_frame, 50));
        q.push("seek_to_frame_max_ms", *seek_to_frame.last().unwrap());
    }
    if !time_to_sustained.is_empty() {
        time_to_sustained.sort_unstable();
        q.push("time_to_sustained_p50_ms", p_sorted(&time_to_sustained, 50));
        q.push(
            "time_to_sustained_max_ms",
            *time_to_sustained.last().unwrap(),
        );
    }

    // Longest uninterrupted viewing stretch (from first_frame_ms to end_ms, excluding
    // viewing interruptions, navigation loading, and pauses). Unknown if first_frame_ms missing.
    if let Some(ff) = first_frame_ms.filter(|&ff| end_ms >= ff && dropped_events == 0) {
        let mut breaks = Vec::new();
        breaks.extend_from_slice(&merged_interruptions);
        breaks.extend_from_slice(&merged_nav);
        breaks.extend_from_slice(&merge_intervals(pause_intervals));
        let breaks = merge_intervals(breaks);
        let mut cur = ff;
        let mut best = 0i64;
        for (bs, be) in breaks {
            if be <= ff {
                continue;
            }
            let s = bs.max(ff);
            if s > cur {
                best = best.max(s - cur);
            }
            cur = cur.max(be.min(end_ms));
        }
        if end_ms > cur {
            best = best.max(end_ms - cur);
        }
        q.push("longest_uninterrupted_ms", best);
    }

    let net_trouble = client
        .get("network_trouble")
        .and_then(Value::num)
        .map(|n| (n.max(0.0) as i64).max(confirmed_net_events))
        .unwrap_or(confirmed_net_events);
    q.push("confirmed_network_trouble", net_trouble);

    if let Some(vs) = client.get("video_stalls").and_then(Value::num) {
        q.push("decoder_stalls", vs.max(0.0) as i64);
    }
    if let (Some(shown), Some(dropped)) = (
        client.get("frames_shown").and_then(Value::num),
        client.get("frames_dropped").and_then(Value::num),
    ) {
        q.push("frames_shown", shown.max(0.0) as i64);
        q.push("frames_dropped", dropped.max(0.0) as i64);
    }

    // UI telemetry: only report counts/durations when the app build actually reports UI events;
    // otherwise explicitly mark as "unknown" so historical sessions are never misread as 0 warnings.
    if ui_reported {
        q.push("ui_telemetry", "reported");
        q.push("ui_spinner_ms", intervals_total(&merged_spinner));
        q.push("ui_warning_count", warning_count);
        q.push("ui_warning_ms", intervals_total(&merged_warning));
        q.push("ui_freeze_count", freeze_count);
        q.push("ui_freeze_ms", intervals_total(&merged_freeze));
    } else {
        q.push("ui_telemetry", "unknown");
    }

    if dropped_events > 0 {
        q.push("omitted_events", dropped_events);
        q.push("incomplete", true);
    }

    if let Some(pw) = client.get("prewarmed").and_then(Value::bool) {
        q.push("prewarmed", pw);
    }
    if let Some(e) = engines.first() {
        let w = e.s("warmth");
        q.push("index_warmth", if w.is_empty() { "unknown" } else { w });
        if let Some(cb) = e.get("cache_before").filter(|c| c.n("total_bytes") > 0.0) {
            let pct = cb.n("pct");
            let label = if cb.n("cached_bytes") == 0.0 && cb.n("mem_bytes") == 0.0 {
                "cold"
            } else if cb.n("cached_bytes") >= cb.n("total_bytes") {
                "warm"
            } else {
                "partial"
            };
            q.push("cache_warmth", label);
            q.push("cache_before_pct", pct);
            if let Some(ca) = e.get("cache_after") {
                q.push("cache_after_pct", ca.n("pct"));
            }
        } else {
            q.push("cache_warmth", "unknown");
        }
    } else {
        q.push("index_warmth", "unknown");
        q.push("cache_warmth", "unknown");
    }
    q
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
        assert_eq!(
            summary(&Diag::default().to_json()),
            "no recent playback attempts\n"
        );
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

    #[test]
    fn regression_reopened_film_with_prewarm_and_unplayed_trailing_prewarm() {
        // Synthetic fixture matching diag-log:
        // Play 1 (28s, cold) closes; 2s later prewarm conn 1 opens; 11s later Play 2 (199s,
        // prewarmed) runs on conn 1 and closes; 2s later unplayed prewarm conn 2 opens.
        // Verify BOTH explicit attempt correlation AND legacy fallback.
        for explicit in [true, false] {
            let d = Diag::default();
            let tv = Some("tv-living-room".to_string());
            let now = Instant::now();

            // conn 0: Play 1 (cold), opened 300s ago, closed 272s ago
            d.engine_open_attempt(
                10,
                tv.clone(),
                "cloud_film_a",
                explicit.then(|| "attempt-play1-762c".into()),
            );
            d.engine_started(
                10,
                Start {
                    kind: "cloud_core",
                    warmth: "cold",
                    cached: Some(true),
                    open_ms: 1200,
                    ..Default::default()
                },
            );
            d.engine_closed(10, Ok(()));

            // conn 1: Prewarm for Play 2, opened 270s ago (2s after Play 1 closed)
            d.engine_open_attempt(
                11,
                tv.clone(),
                "cloud_film_a",
                explicit.then(|| "attempt-play2-2153".into()),
            );
            d.engine_started(
                11,
                Start {
                    kind: "cloud_core",
                    warmth: "forked",
                    cached: Some(true),
                    open_ms: 40,
                    cache_before: Some(CacheCoverage {
                        cached_bytes: 500_000_000,
                        total_bytes: 2_000_000_000,
                        present_chunks: 100,
                        total_chunks: 400,
                        mem_bytes: 0,
                        disk_degraded: false,
                        punch_hole_supported: true,
                    }),
                    ..Default::default()
                },
            );
            d.engine_cache_after(
                11,
                CacheCoverage {
                    cached_bytes: 1_500_000_000,
                    total_bytes: 2_000_000_000,
                    present_chunks: 300,
                    total_chunks: 400,
                    mem_bytes: 0,
                    disk_degraded: false,
                    punch_hole_supported: true,
                },
            );
            d.engine_closed(11, Ok(()));

            // conn 2: Trailing unplayed prewarm opened 58s ago (2s after Play 2 closed)
            d.engine_open_attempt(
                12,
                tv.clone(),
                "cloud_film_a",
                explicit.then(|| "attempt-unplayed-9999".into()),
            );
            d.engine_started(
                12,
                Start {
                    kind: "cloud_core",
                    warmth: "forked",
                    cached: Some(true),
                    open_ms: 35,
                    ..Default::default()
                },
            );
            d.engine_closed(12, Ok(()));

            let p1 = parse(
                r#"{"attempt":"attempt-play1-762c","platform":"tv","app_version":"2.0",
                "path":"cloud_film_a","report":{"outcome":"closed","age_ms":28000,
                "first_frame_ms":2000,"prewarmed":false}}"#,
            )
            .unwrap();
            let p2 = parse(
                r#"{"attempt":"attempt-play2-2153","platform":"tv","app_version":"2.0",
                "path":"cloud_film_a","report":{"outcome":"closed","age_ms":199000,
                "first_frame_ms":600,"prewarmed":true}}"#,
            )
            .unwrap();
            d.report(tv.clone(), &p1).unwrap();
            d.report(tv.clone(), &p2).unwrap();

            // Position timestamps accurately on the timeline.
            {
                let mut g = d.lock();
                g.engine[0].opened = now - Duration::from_secs(300);
                g.engine[1].opened = now - Duration::from_secs(270);
                g.engine[2].opened = now - Duration::from_secs(58);
                g.attempts[0].began = now - Duration::from_secs(300);
                g.attempts[0].heard = now - Duration::from_secs(272);
                g.attempts[1].began = now - Duration::from_secs(259);
                g.attempts[1].heard = now - Duration::from_secs(60);
            }

            let o = owners(&d);
            assert!(
                o.contains(&("attempt-play1-762c".into(), vec![10])),
                "explicit={explicit} owners={o:?}"
            );
            assert!(
                o.contains(&("attempt-play2-2153".into(), vec![11])),
                "explicit={explicit} owners={o:?}"
            );
            let v = d.to_json();
            let lone = v.get("engine_only").unwrap().arr();
            assert_eq!(
                lone.len(),
                1,
                "trailing unplayed prewarm must stay unclaimed"
            );
            assert_eq!(lone[0].n("conn"), 12.0);
            let play2 = v
                .get("recent")
                .unwrap()
                .arr()
                .iter()
                .find(|a| a.s("attempt") == "attempt-play2-2153")
                .unwrap();
            let qoe = play2.get("qoe").unwrap();
            assert_eq!(qoe.get("prewarmed").unwrap().bool(), Some(true));
            assert_eq!(qoe.s("index_warmth"), "forked");
            assert_eq!(qoe.s("cache_warmth"), "partial");
            assert_eq!(qoe.n("cache_before_pct"), 25.0);
            assert_eq!(qoe.n("cache_after_pct"), 75.0);
        }
    }

    #[test]
    fn regression_eight_stalls_zero_network_events_unknown_historical_ui_warnings() {
        // Synthetic fixture matching diag-log attempt 2153:
        // 8 stalls totalling 19,890 ms, zero network events, no UI telemetry (historical app).
        let d = Diag::default();
        let rep = parse(
            r#"{"attempt":"attempt-2153-qoe","platform":"tv","app_version":"2.0.3-dev.86",
            "path":"cloud_film_b","report":{
              "outcome":"closed","age_ms":199000,"first_frame_ms":600,"stalls":8,"stall_ms":19890,
              "network_trouble":0,"frames_shown":2751,"frames_dropped":23,"video_stalls":0,"prewarmed":true,
              "events":[
                [0,"phase","opening"],[600,"first_frame",""],[700,"phase","ready"],
                [3000,"commit_scrub","to_ms=508000"],[5000,"seek_frame",""],[5200,"phase","ready"],
                [12900,"stall",""],[15500,"phase","ready"],
                [22000,"commit_scrub","to_ms=2371000"],[23000,"seek_frame",""],[23200,"phase","ready"],
                [33700,"stall",""],[36900,"phase","ready"],
                [45000,"skip","by_ms=19000"],[46100,"seek_frame",""],[46300,"phase","ready"],
                [48000,"stall",""],[52500,"phase","ready"],
                [57000,"commit_scrub","to_ms=6271000"],[58800,"seek_frame",""],[59000,"phase","ready"],
                [73000,"stall",""],[74700,"phase","ready"],
                [119000,"commit_scrub","to_ms=4915000"],[120600,"seek_frame",""],[120800,"phase","ready"],
                [128000,"stall",""],[130500,"phase","ready"],
                [132000,"skip","by_ms=19000"],[133000,"seek_frame",""],[133200,"phase","ready"],
                [134000,"stall",""],[135200,"phase","ready"],
                [138000,"skip","by_ms=19000"],[139000,"seek_frame",""],[139200,"phase","ready"],
                [140000,"stall",""],[141190,"phase","ready"],
                [145000,"skip","by_ms=-40000"],[146000,"seek_frame",""],[146200,"phase","ready"],
                [147000,"stall",""],[150000,"phase","ready"],
                [199000,"close",""]
              ]
            }}"#,
        )
        .unwrap();
        d.report(Some("tv".into()), &rep).unwrap();
        let v = d.to_json();
        let a = &v.get("recent").unwrap().arr()[0];
        let q = a.get("qoe").unwrap();
        assert_eq!(q.n("interruption_ms"), 19890.0);
        assert_eq!(q.n("viewing_stalls"), 8.0);
        assert_eq!(q.n("confirmed_network_trouble"), 0.0);
        assert_eq!(q.n("navigation_count"), 8.0);
        assert_eq!(
            q.s("ui_telemetry"),
            "unknown",
            "historical builds must mark UI warnings as unknown, never 0"
        );
        assert!(q.get("ui_warning_count").is_none());
        assert!(
            q.n("time_to_sustained_max_ms") > q.n("seek_to_frame_max_ms"),
            "post-seek stalls must push time-to-sustained past seek-to-frame: {q:?}"
        );
        assert!(q.n("longest_uninterrupted_ms") >= 40_000.0);
    }

    #[test]
    fn qoe_requires_observed_playback_and_exact_cache_coverage() {
        let client = parse(
            r#"{"age_ms":9000,"events":[[0,"seek",""],[100,"phase","ready"],
            [500,"pause",""],[5000,"play",""],[8000,"skip",""],[8500,"phase","ready"]]}"#,
        )
        .unwrap();
        let engine =
            parse(r#"{"cache_before":{"cached_bytes":4096,"total_bytes":45000000000,"pct":0}}"#)
                .unwrap();
        let q = qoe_summary(&client, &[engine]);
        assert!(q.get("time_to_sustained_p50_ms").is_none());
        assert_eq!(q.s("cache_warmth"), "partial");
    }

    #[test]
    fn qoe_deduplicates_overlapping_spinner_freeze_and_stall_intervals() {
        let d = Diag::default();
        let rep = parse(
            r#"{"attempt":"attempt-dedup-01","platform":"tv","app_version":"2.1",
            "path":"cloud_film_c","report":{
              "outcome":"closed","age_ms":40000,"first_frame_ms":1000,"stalls":1,"stall_ms":5000,
              "network_trouble":0,"ui_telemetry":true,
              "events":[
                [0,"phase","opening"],[1000,"first_frame",""],[1100,"phase","ready"],
                [10000,"stall","pos_ms=9000 buf_ms=0"],
                [10000,"ui_spinner","shown|viewing"],
                [11000,"ui_freeze","started|pos_ms=9000"],
                [12000,"ui_warning","shown|kind=buffering|net=false"],
                [14000,"ui_freeze","ended|dur_ms=3000|pos_ms=9000"],
                [15000,"phase","ready pos_ms=9100 buf_ms=2500"],
                [15000,"ui_spinner","hidden|dur_ms=5000"],
                [15000,"ui_warning","hidden|kind=buffering|dur_ms=3000"],
                [40000,"close",""]
              ]
            }}"#,
        )
        .unwrap();
        d.report(Some("tv".into()), &rep).unwrap();
        let v = d.to_json();
        let q = v.get("recent").unwrap().arr()[0].get("qoe").unwrap();
        assert_eq!(
            q.n("interruption_ms"),
            5000.0,
            "must not double count overlaps"
        );
        assert_eq!(q.s("ui_telemetry"), "reported");
        assert_eq!(q.n("ui_warning_count"), 1.0);
        assert_eq!(q.n("ui_warning_ms"), 3000.0);
        assert_eq!(q.n("ui_spinner_ms"), 5000.0);
        assert_eq!(q.n("ui_freeze_count"), 1.0);
        assert_eq!(q.n("ui_freeze_ms"), 3000.0);
        assert_eq!(q.n("longest_uninterrupted_ms"), 25000.0);
    }
}
