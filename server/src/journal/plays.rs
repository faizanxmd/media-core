//! Each playing, from both sides: what the app says of it, and the connections the server
//! sent it over. Both name it by the id the app made up for it, so they meet by that.
//!
//! The newest are here in memory; `keeping` has them for some days more. The bytes shown are
//! bytes sent, never bytes watched: what the viewer saw is where the app says it is.

use super::book::Book;
use super::health::{engine_build, Played};
use super::keeping::{self, Snapshot};
use super::sending::{Sending, Start};
use super::{add, events, lock};
use shared::bytes::SourceStats;
use shared::json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use streaming::Coverage;

/// How many are remembered, open and past.
pub const MAX_SENDINGS: usize = 200;
pub const MAX_ATTEMPTS: usize = 100;
/// Events kept of one app report.
const MAX_EVENTS: usize = 200;
/// A playing the app hasn't spoken of for this long isn't live any more.
pub const LIVE_FOR: Duration = Duration::from_secs(45);
/// And for this long, with nothing being sent for it either, it is lost. Apps report every
/// half minute, paused or not, so that is twenty reports missed.
pub const LOST_AFTER: Duration = Duration::from_secs(10 * 60);
/// HTTP requests of one device for one film this close together are one sending.
const SAME_HTTP: Duration = Duration::from_secs(30);
/// Those are numbered from here on, away from the connections.
const HTTP_IDS: u64 = 1 << 48;
/// How often what is open is written down.
const CHECKPOINT: Duration = Duration::from_secs(15);

/// What is kept of an app's report (`playback::player::report`). Anything else is dropped.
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
const WORDS: &[(&str, usize)] = &[
    ("outcome", 24),
    ("cause", 24),
    ("error", 200),
    ("video_decoder", 80),
    ("audio_path", 80),
];
const YES_OR_NO: &[&str] = &["playing", "prewarmed", "ui_telemetry"];

/// One playing, as the app tells it.
struct Attempt {
    id: String,
    device: Option<String>,
    platform: String,
    app_version: String,
    path: String,
    began: Instant,
    began_unix_ms: i64,
    heard: Instant,
    reports: i64,
    /// The latest report.
    report: Value,
    written: Written,
    /// Sound and subtitle choices up to here (ms into the playing) have been handed on.
    choices_to: i64,
}

/// What `health` has of a playing.
#[derive(Clone, Copy, PartialEq)]
enum Written {
    No,
    /// As `unfinished`. A last report, should it come, takes that line's place.
    Lost,
    Ended,
}

/// What a report brings besides the live view.
#[derive(Debug, Default, PartialEq)]
pub struct Heard {
    /// The playing has just ended.
    pub ended: Option<Played>,
    /// The item played.
    pub title: String,
    /// The sound and subtitle choices not told before.
    pub choices: Vec<Choice>,
}

#[derive(Debug, PartialEq)]
pub struct Choice {
    /// `audio` or `subtitle`.
    pub kind: String,
    pub what: String,
    /// By the viewer, not by the player.
    pub picked: bool,
}

#[derive(Default)]
struct Now {
    sendings: VecDeque<Sending>,
    attempts: VecDeque<Attempt>,
    http_ids: u64,
    checkpoint: Option<Instant>,
}

/// The default one is kept nowhere.
#[derive(Default)]
pub struct Plays {
    now: Mutex<Now>,
    book: Arc<Book>,
    /// Tells this run of the server apart: connections are numbered from 1 in each.
    run: String,
}

/// One HTTP request being answered. Dropped when the answer is out, or the player gone.
pub struct Answering {
    plays: Weak<Plays>,
    conn: u64,
}

impl Drop for Answering {
    fn drop(&mut self) {
        if let Some(plays) = self.plays.upgrade() {
            plays.change(self.conn, |s| {
                s.active = s.active.saturating_sub(1);
                if s.active == 0 {
                    s.closed = Some((Instant::now(), "ok".into()));
                }
            });
        }
    }
}

impl Plays {
    pub fn kept_in(book: Arc<Book>) -> Plays {
        Plays {
            book,
            run: crate::doors::auth::rand_hex(12),
            ..Plays::default()
        }
    }

    // What the server sends.

    /// An app opened a connection for `path`.
    pub fn opened(&self, conn: u64, device: Option<String>, path: &str, attempt: &str) {
        let attempt = is_id(attempt).then(|| attempt.to_string());
        let mut now = lock(&self.now);
        let s = now.add(Sending::new(conn, device, plain_path(path), attempt));
        self.keep(s);
    }

    /// Whose it is, once the key was looked at.
    pub fn from_device(&self, conn: u64, device: Option<String>) {
        self.change(conn, |s| s.device = device);
    }

    /// The film is open and on its way.
    pub fn started(&self, conn: u64, start: Start) {
        let mut detail = format!("open_ms={} warmth={}", start.open_ms, start.warmth);
        if let Some(cached) = start.cached {
            detail += &format!(" cached={cached}");
        }
        if let Some(c) = start.cache_before {
            detail += &format!(" cache_b={}/{}", c.cached_bytes, c.total_bytes);
        }
        self.change(conn, |s| {
            s.start = Some(start);
            s.note("manifest", &detail);
        });
    }

    /// Something happened on a connection: a seek, a scrub.
    pub fn note(&self, conn: u64, kind: &'static str, detail: &str) {
        self.with(conn, |s| s.note(kind, detail));
    }

    /// Seeks and scrubs since the last call.
    pub fn moved(&self, conn: u64, seeks: u64, scrubs: u64) {
        if seeks + scrubs > 0 {
            self.with(conn, |s| {
                s.seeks += seeks;
                s.scrubs += scrubs;
            });
        }
    }

    /// The connection is about to let go of the film: what it had of it.
    pub fn let_go(&self, conn: u64, source: SourceStats, stored: Option<Coverage>) {
        self.with(conn, |s| {
            s.catch_up();
            s.upstream_after = Some(source);
            s.cache_after = stored;
        });
    }

    /// The connection ended. Err: not because the player left.
    pub fn closed(&self, conn: u64, how: Result<(), String>) {
        let how = how.map_or_else(|e| short(&e, 200), |()| "ok".to_string());
        self.change(conn, |s| {
            s.note("close", &format!("end={how}"));
            s.closed = Some((Instant::now(), how));
        });
    }

    /// A film is asked for over HTTP. A player asks for it in many parts; while they keep
    /// coming they are one sending.
    pub fn asked(
        self: &Arc<Self>,
        device: Option<String>,
        path: &str,
        bytes: u64,
        cloud: bool,
    ) -> Answering {
        let path = plain_path(path);
        let mut now = lock(&self.now);
        let mut latest = now.sendings.iter_mut().rev();
        let same = latest.position(|s| {
            let lately = |(at, _): &(Instant, String)| at.elapsed() < SAME_HTTP;
            let recent = s.closed.as_ref().is_none_or(lately);
            s.conn >= HTTP_IDS && s.device == device && s.path == path && recent
        });
        let s = match same {
            Some(back) => {
                let i = now.sendings.len() - 1 - back;
                &mut now.sendings[i]
            }
            None => {
                now.http_ids += 1;
                let conn = HTTP_IDS + now.http_ids;
                let s = now.add(Sending::new(conn, device, path, None));
                s.start = Some(Start {
                    kind: "http",
                    cached: cloud.then_some(true),
                    ..Start::default()
                });
                s
            }
        };
        s.requests += 1;
        s.active += 1;
        s.bytes_asked += bytes;
        s.closed = None;
        self.keep(s);
        Answering {
            plays: Arc::downgrade(self),
            conn: s.conn,
        }
    }

    fn with(&self, conn: u64, f: impl FnOnce(&mut Sending)) {
        let mut now = lock(&self.now);
        if let Some(s) = now.sendings.iter_mut().rev().find(|s| s.conn == conn) {
            f(s);
        }
    }

    /// `with`, for what should outlive a restart at once.
    fn change(&self, conn: u64, f: impl FnOnce(&mut Sending)) {
        self.with(conn, |s| {
            f(s);
            self.keep(s);
        });
    }

    fn keep(&self, s: &Sending) {
        if self.book.keeps_plays() {
            self.snapshot(s, Instant::now()).keep(&self.book);
        }
    }

    fn snapshot(&self, s: &Sending, now: Instant) -> Snapshot {
        let play = s.attempt.as_ref().map(|a| play_id(&s.device, a));
        Snapshot::new(format!("e:{}:{}", self.run, s.conn), play, s.to_json(now))
    }

    /// Writes down what is open now and then, should the server go down.
    pub fn checkpoint(&self) {
        let mut now = lock(&self.now);
        if now.checkpoint.is_some_and(|t| t.elapsed() < CHECKPOINT) {
            return;
        }
        now.checkpoint = Some(Instant::now());
        for s in now.sendings.iter_mut().filter(|s| s.is_open()) {
            s.catch_up();
            self.keep(s);
        }
    }

    // What the apps say.

    /// An app's report of one playing. Err: what is wrong with it.
    pub fn heard(&self, device: Option<String>, body: &Value) -> Result<Heard, String> {
        let id = body.s("attempt");
        if !is_id(id) {
            return Err("attempt must be 8-64 letters, digits, - or _".into());
        }
        let Some(told) = body.get("report").filter(|r| matches!(r, Value::Obj(_))) else {
            return Err("report must be an object".into());
        };
        let report = trimmed(told);
        let heard = Instant::now();
        let mut now = lock(&self.now);
        let same = |a: &Attempt| a.id == id && a.device == device;
        let i = match now.attempts.iter().position(same) {
            Some(i) => {
                let a = &mut now.attempts[i];
                // A report that was held up on its way doesn't undo how the playing ended.
                if a.written == Written::Ended && is_running(&report) {
                    return Ok(Heard::default());
                }
                if a.written == Written::Lost {
                    a.written = Written::No;
                }
                a.heard = heard;
                a.reports += 1;
                a.report = report;
                i
            }
            None => {
                if now.attempts.len() >= MAX_ATTEMPTS {
                    now.attempts.pop_front();
                }
                let age = told.n("age_ms").clamp(0.0, 86_400_000.0) as u64;
                let began = heard.checked_sub(Duration::from_millis(age));
                let path = Some(body.s("path")).filter(|p| !p.is_empty());
                now.attempts.push_back(Attempt {
                    id: id.to_string(),
                    device,
                    platform: short(body.s("platform"), 24),
                    app_version: short(body.s("app_version"), 40),
                    path: plain_path(path.unwrap_or(told.s("path"))),
                    began: began.unwrap_or(heard),
                    began_unix_ms: unix_now_ms() - age as i64,
                    heard,
                    reports: 1,
                    report,
                    written: Written::No,
                    choices_to: -1,
                });
                now.attempts.len() - 1
            }
        };
        if self.book.keeps_plays() {
            now.attempts[i].snapshot(heard).keep(&self.book);
        }
        let a = &now.attempts[i];
        let outcome = a.report.s("outcome");
        let ends = a.written != Written::Ended && !outcome.is_empty() && !is_running(&a.report);
        let ended = ends.then(|| now.played(a, outcome, a.report.s("cause"), true));
        let a = &mut now.attempts[i];
        if ends {
            a.written = Written::Ended;
        }
        Ok(Heard {
            ended,
            title: a.item().to_string(),
            choices: a.new_choices(),
        })
    }

    /// The playings that went quiet while starting or playing, with nothing being sent for
    /// them either; each once, until it is heard of again. The app may have been closed, or
    /// the TV turned off: it isn't a crash.
    pub fn lost(&self, at: Instant) -> Vec<Played> {
        let mut now = lock(&self.now);
        let is_lost = |a: &Attempt| {
            a.written == Written::No
                && is_running(&a.report)
                && at.saturating_duration_since(a.heard) >= LOST_AFTER
                && !now.sent_for(a).any(Sending::is_open)
        };
        let lost: Vec<usize> = (0..now.attempts.len())
            .filter(|&i| is_lost(&now.attempts[i]))
            .collect();
        let mut out = Vec::new();
        for i in lost {
            let a = &now.attempts[i];
            out.push(now.played(a, "unfinished", a.report.s("outcome"), false));
            now.attempts[i].written = Written::Lost;
        }
        out
    }

    /// Every playing, live and recent, newest first, with the connections it had; then the
    /// connections no app has spoken of.
    pub fn to_json(&self) -> Value {
        let at = Instant::now();
        let mut now = lock(&self.now);
        let open = now.sendings.iter_mut().filter(|s| s.is_open());
        open.for_each(Sending::catch_up);
        let attempts = now.attempts.iter().rev().map(|a| a.snapshot(at)).collect();
        let sendings = now.sendings.iter().rev();
        let sendings = sendings.map(|s| self.snapshot(s, at)).collect();
        // Films don't wait while the disk is read.
        drop(now);
        keeping::tell(attempts, sendings, keeping::kept(&self.book))
    }

    /// Forgets all but what goes on now.
    pub fn clear_recent(&self) {
        let mut now = lock(&self.now);
        now.sendings.retain(Sending::is_open);
        now.attempts
            .retain(|a| is_running(&a.report) && a.heard.elapsed() < LIVE_FOR);
    }
}

impl Now {
    /// The oldest closed one makes room; with all of them open, the oldest.
    fn add(&mut self, s: Sending) -> &mut Sending {
        if self.sendings.len() >= MAX_SENDINGS {
            let closed = self.sendings.iter().position(|s| !s.is_open());
            self.sendings.remove(closed.unwrap_or(0));
        }
        self.sendings.push_back(s);
        self.sendings.back_mut().expect("just added")
    }

    fn sent_for<'a>(&'a self, a: &'a Attempt) -> impl DoubleEndedIterator<Item = &'a Sending> {
        let of_this = |s: &&Sending| s.attempt.as_ref() == Some(&a.id) && s.device == a.device;
        self.sendings.iter().filter(of_this)
    }

    /// The line `health` keeps of a playing. What the app didn't say stays unknown.
    fn played(&self, a: &Attempt, outcome: &str, cause: &str, last: bool) -> Played {
        let latest = self.sent_for(a).next_back();
        let start = latest.and_then(|s| s.start.as_ref());
        let source = match (latest, start) {
            (_, Some(start)) => start.kind,
            (Some(_), None) => "not_started",
            (None, _) if a.path.starts_with(HTTP) => "http",
            (None, _) => "unknown",
        };
        let sources: Vec<SourceStats> = self.sent_for(a).filter_map(Sending::upstream).collect();
        let sum = |fact: fn(&SourceStats) -> u64| {
            (!sources.is_empty()).then(|| sources.iter().map(fact).sum::<u64>() as i64)
        };
        let waits = sum(|s| s.upstream.map_or(0, |u| u.first_byte_ms_total));
        let answered = sum(|s| s.upstream.map_or(0, |u| u.answered.into())).filter(|&n| n > 0);
        let r = &a.report;
        let known = |k: &str| r.get(k).and_then(Value::num).map(|n| n as i64);
        let count = |k: &str| known(k).unwrap_or(0);
        let first_frame = known("first_frame_ms");
        Played {
            day: 0,
            attempt: a.id.clone(),
            final_report: last,
            engine_version: crate::VERSION.to_string(),
            engine_build: engine_build().to_string(),
            platform: a.platform.clone(),
            app_version: a.app_version.clone(),
            source: source.to_string(),
            outcome: outcome.to_string(),
            cause: cause.to_string(),
            startup_ms: first_frame,
            stalls: count("stalls"),
            stall_ms: count("stall_ms"),
            seeks: count("seeks"),
            errors: count("errors"),
            reconnects: count("reconnects"),
            seek_ms: known("last_seek_ms").filter(|&ms| ms > 0 && count("seeks") > 0),
            played_ms: first_frame.map(|f| (count("age_ms") - f).max(0)),
            open_ms: start.map(|s| s.open_ms as i64),
            warmth: start.map_or("", |s| s.warmth).to_string(),
            network_rate: known("network_rate"),
            network_trouble: known("network_trouble"),
            buffer_ahead_ms: known("buffer_ahead_ms"),
            frames_shown: known("frames_shown"),
            frames_dropped: known("frames_dropped"),
            video_decoder: r.s("video_decoder").to_string(),
            audio_path: r.s("audio_path").to_string(),
            upstream_first_byte_ms: waits.zip(answered).map(|(ms, n)| ms / n),
            upstream_timeouts: sum(|s| s.upstream.map_or(0, |u| u.timeouts.into())),
            upstream_fallbacks: sum(|s| s.upstream.map_or(0, |u| u.fallbacks.into())),
            upstream_reconnects: sum(|s| s.reconnects.into()),
        }
    }
}

const HTTP: &str = "api/v1/stream/";

/// The item a path is for.
pub fn item(path: &str) -> &str {
    path.strip_prefix(HTTP).unwrap_or(path)
}

impl Attempt {
    fn item(&self) -> &str {
        item(&self.path)
    }

    fn new_choices(&mut self) -> Vec<Choice> {
        let told = self.choices_to;
        let mut choices = Vec::new();
        for (ms, kind, detail) in events(&self.report).filter(|e| e.0 > told) {
            if let Some(kind) = kind.strip_prefix("choice_") {
                let (what, how) = detail.rsplit_once('|').unwrap_or((detail, "auto"));
                choices.push(Choice {
                    kind: kind.to_string(),
                    what: what.to_string(),
                    picked: how == "picked",
                });
                self.choices_to = self.choices_to.max(ms);
            }
        }
        choices
    }

    fn snapshot(&self, now: Instant) -> Snapshot {
        let ago = |t: Instant| now.saturating_duration_since(t).as_secs() as i64;
        let mut o = Value::obj();
        o.push("attempt", self.id.as_str());
        add(&mut o, "device", self.device.as_deref());
        o.push("platform", self.platform.as_str());
        o.push("app_version", self.app_version.as_str());
        o.push("path", self.path.as_str());
        o.push("began_s_ago", ago(self.began));
        o.push("began_unix_ms", self.began_unix_ms);
        o.push("heard_s_ago", ago(self.heard));
        o.push("reports", self.reports);
        o.push("client", self.report.clone());
        Snapshot::new(play_id(&self.device, &self.id), None, o)
    }
}

/// What a playing is kept under. The device is in it, but can't be read from it.
fn play_id(device: &Option<String>, attempt: &str) -> String {
    let device = crate::library::folder::path_id(device.as_deref().unwrap_or_default());
    format!("a:{device}:{attempt}")
}

/// A report with only what we know of, and none of it too long.
fn trimmed(told: &Value) -> Value {
    let mut o = Value::obj();
    for k in NUMBERS {
        add(&mut o, k, told.get(k).and_then(Value::num));
    }
    for (k, max) in WORDS {
        let word = told.get(k).and_then(Value::str);
        add(&mut o, k, word.map(|s| short(s, *max)));
    }
    for k in YES_OR_NO {
        add(&mut o, k, told.get(k).and_then(Value::bool));
    }
    let mut kept: Vec<Value> = events(told)
        .map(|(ms, kind, detail)| {
            let (kind, detail) = (short(kind, 24), short(detail, 200));
            Value::Arr(vec![ms.into(), kind.into(), detail.into()])
        })
        .collect();
    kept.drain(..kept.len().saturating_sub(MAX_EVENTS));
    o.push("events", kept);
    o
}

pub fn is_running(report: &Value) -> bool {
    matches!(report.s("outcome"), "starting" | "playing")
}

/// A path the way both sides write it: no `/` in front, nothing after `?` or `#`.
fn plain_path(p: &str) -> String {
    let p = p.split(['?', '#']).next().unwrap_or("");
    short(p.trim_start_matches('/'), 300)
}

pub fn short(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn is_id(id: &str) -> bool {
    let fits = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    (8..=64).contains(&id.len()) && id.bytes().all(fits)
}

pub fn unix_now_ms() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::super::sending::Upstream;
    use super::super::telling::{scenario, summary};
    use super::super::test_folder;
    use super::*;
    use shared::bytes::{ByteSource, UpstreamStats};
    use shared::json::parse;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PLAY: &str = "abcdef0123456789";

    fn told(attempt: &str, report: &str) -> Value {
        parse(&format!(
            r#"{{"attempt":"{attempt}","platform":"tv","app_version":"2","path":"/item-42?x=1",
            "report":{{{report}}}}}"#
        ))
        .unwrap()
    }

    fn tv() -> Option<String> {
        Some("tv-1".into())
    }

    fn list(v: &Value, k: &str) -> Vec<Value> {
        v.get(k).unwrap().arr().to_vec()
    }

    #[test]
    fn a_report_meets_its_connection_and_keeps_only_what_we_know_of() {
        let p = Plays::default();
        let sent = Arc::new(AtomicU64::new(0));
        p.opened(7, None, "/item-42", PLAY);
        p.from_device(7, tv());
        p.started(
            7,
            Start {
                kind: "local_core",
                media_bytes: Some(sent.clone()),
                open_ms: 12,
                warmth: "forked",
                ..Start::default()
            },
        );
        sent.store(5_000, Ordering::Relaxed);
        p.moved(7, 2, 0);
        // Another device, and a head start nobody has played yet.
        p.opened(8, Some("phone".into()), "item-42", PLAY);
        p.opened(9, tv(), "item-42", "never-played-1");
        let playing = r#""outcome":"playing","age_ms":1500,"secret":"dropped",
            "events":[[0,"phase","opening"],[900,"first_frame",""],"junk"]"#;
        assert_eq!(p.heard(tv(), &told(PLAY, playing)).unwrap().ended, None);
        let v = p.to_json();
        let live = &list(&v, "live")[0];
        let report = live.get("client").unwrap();
        assert!(report.get("secret").is_none());
        assert_eq!(list(report, "events").len(), 2);
        let eng = list(live, "engine");
        assert_eq!(eng.len(), 1);
        assert_eq!(
            (eng[0].n("media_bytes_sent"), eng[0].n("seeks")),
            (5000.0, 2.0)
        );
        assert_eq!(list(&v, "engine_only").len(), 2);

        // Its last report makes one line, once. A late one from before changes nothing.
        p.closed(7, Ok(()));
        let closed = told(PLAY, r#""outcome":"closed","age_ms":1600"#);
        let line = p.heard(tv(), &closed).unwrap().ended.unwrap();
        assert_eq!((&*line.source, &*line.outcome), ("local_core", "closed"));
        assert!(line.final_report);
        assert_eq!(p.heard(tv(), &closed).unwrap().ended, None);
        p.heard(tv(), &told(PLAY, playing)).unwrap();
        let v = p.to_json();
        assert!(list(&v, "live").is_empty());
        let recent = &list(&v, "recent")[0];
        assert_eq!(recent.get("client").unwrap().s("outcome"), "closed");
        assert_eq!(list(recent, "engine")[0].s("end"), "ok");
    }

    #[test]
    fn bad_reports_are_refused_and_memory_stays_small() {
        let p = Plays::default();
        for id in ["short", "has space in it"] {
            assert!(p.heard(None, &told(id, "")).is_err());
        }
        let no_report = parse(r#"{"attempt":"abcdef0123456789"}"#).unwrap();
        assert!(p.heard(None, &no_report).is_err());
        for i in 0..MAX_ATTEMPTS + 10 {
            let ended = told(&format!("attempt{i:06}"), r#""outcome":"ended""#);
            p.heard(None, &ended).unwrap();
        }
        for i in 0..MAX_SENDINGS as u64 + 10 {
            p.opened(i, None, "x", "");
        }
        let now = lock(&p.now);
        assert_eq!(now.attempts.len(), MAX_ATTEMPTS);
        assert_eq!(now.sendings.len(), MAX_SENDINGS);
    }

    #[test]
    fn choices_are_handed_on_once_each() {
        let p = Plays::default();
        let choices = |events: &str| -> Vec<String> {
            let report = format!(r#""outcome":"playing","events":[{events}]"#);
            let heard = p.heard(None, &told(PLAY, &report)).unwrap();
            assert_eq!(heard.title, "item-42");
            let one = |c: &Choice| format!("{} {} {}", c.kind, c.what, c.picked);
            heard.choices.iter().map(one).collect()
        };
        let first = r#"[10,"choice_audio","eng|aac|auto"],[20,"first_frame",""]"#;
        assert_eq!(choices(first), ["audio eng|aac false"]);
        let more = r#"[10,"choice_audio","eng|aac|auto"],[500,"choice_subtitle","off|picked"]"#;
        assert_eq!(choices(more), ["subtitle off true"]);
        assert!(choices(more).is_empty());
    }

    #[test]
    fn a_quiet_playing_is_lost_once_unless_something_is_still_sent_for_it() {
        let p = Plays::default();
        let playing = told(
            PLAY,
            r#""outcome":"playing","age_ms":60000,"first_frame_ms":900,"network_rate":2500000"#,
        );
        p.opened(1, tv(), "film", PLAY);
        p.heard(tv(), &playing).unwrap();
        let later = Instant::now() + LOST_AFTER + Duration::from_secs(1);
        assert!(p.lost(later).is_empty());
        p.closed(1, Ok(()));
        assert!(p.lost(Instant::now()).is_empty());
        let lost = p.lost(later);
        assert_eq!(lost.len(), 1);
        let l = &lost[0];
        assert_eq!((&*l.outcome, &*l.cause), ("unfinished", "playing"));
        assert!(!l.final_report);
        // What the app didn't say stays unknown.
        assert_eq!((l.network_rate, l.frames_dropped), (Some(2_500_000), None));
        assert!(p.lost(later).is_empty());
        // Its last report comes after all.
        let closed = told(PLAY, r#""outcome":"closed","age_ms":70000"#);
        assert!(p.heard(tv(), &closed).unwrap().ended.unwrap().final_report);
        assert!(p.lost(later).is_empty());
    }

    /// A film from TorBox whose figures the test sets.
    struct Film(Mutex<SourceStats>);

    impl ByteSource for Film {
        fn len(&self) -> Option<u64> {
            Some(1)
        }
        fn read_at(&self, _: u64, _: &mut [u8]) -> shared::Result<usize> {
            Ok(0)
        }
        fn stats(&self) -> SourceStats {
            *lock(&self.0)
        }
    }

    #[test]
    fn a_playing_is_told_only_its_own_share_of_the_film() {
        let stats = |answered, ms, timeouts, reconnects| SourceStats {
            reconnects,
            upstream: Some(UpstreamStats {
                answered,
                first_byte_ms_total: ms,
                first_byte_ms_last: 1300,
                timeouts,
                ..UpstreamStats::default()
            }),
            ..SourceStats::default()
        };
        // Someone else read this film before.
        let film = Arc::new(Film(Mutex::new(stats(1, 900, 0, 0))));
        let source: Arc<dyn ByteSource> = film.clone();
        let p = Plays::default();
        p.opened(1, tv(), "film", PLAY);
        p.started(
            1,
            Start {
                kind: "cloud_core",
                upstream: Upstream::of(&source),
                ..Start::default()
            },
        );
        *lock(&film.0) = stats(4, 900 + 4200, 1, 2);
        let v = p.to_json();
        let up = list(&v, "engine_only")[0].get("upstream").cloned().unwrap();
        assert_eq!((up.n("requests"), up.n("first_byte_ms")), (3.0, 1400.0));
        assert_eq!((up.n("timeouts"), up.n("reconnects")), (1.0, 2.0));
        assert!(summary(&v).contains("upstream_first_byte=1400ms upstream_timeouts=1"));
        // The film is gone by the time the app tells how it ended.
        let stored = Coverage {
            cached_bytes: 3,
            total_bytes: 4,
            ..Coverage::default()
        };
        p.let_go(1, film.stats(), Some(stored));
        drop((film, source));
        p.closed(1, Ok(()));
        let closed = told(PLAY, r#""outcome":"closed","reconnects":0"#);
        let l = p.heard(tv(), &closed).unwrap().ended.unwrap();
        assert_eq!(l.reconnects, 0, "the app's own stay apart");
        assert_eq!(l.upstream_first_byte_ms, Some(1400));
        assert_eq!(
            (l.upstream_timeouts, l.upstream_reconnects),
            (Some(1), Some(2))
        );
        let sent = &list(&list(&p.to_json(), "recent")[0], "engine")[0];
        assert_eq!(sent.get("cache_after").unwrap().n("pct"), 75.0);
        // A film on this server's own disk: unknown, not zero.
        p.opened(2, tv(), "local", "attempt-local-2");
        let closed = told("attempt-local-2", r#""outcome":"closed""#);
        let l = p.heard(tv(), &closed).unwrap().ended.unwrap();
        assert_eq!((l.upstream_timeouts, &*l.source), (None, "not_started"));
    }

    #[test]
    fn plays_are_told_as_text_and_as_a_script() {
        let p = Plays::default();
        assert_eq!(summary(&p.to_json()), "no recent playback attempts\n");
        p.opened(1, None, "item-42", PLAY);
        let report = r#""outcome":"failed","cause":"connection","error":"io: reset",
            "events":[[0,"phase","opening"],[1200,"seek","to_ms=600000"],
            [1300,"skip","by_ms=-10000 pos_ms=5"],[1500,"stall",""],[1600,"pause",""]]"#;
        p.heard(None, &told(PLAY, report)).unwrap();
        let v = p.to_json();
        let text = summary(&v);
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.starts_with("RECENT tv local failed "), "{text}");
        assert!(text.contains("| engine not_started") && text.contains("path=item-42"));
        assert_eq!(
            scenario(&v, PLAY).unwrap(),
            "# attempt abcdef0123456789: tv 2, failed (connection: io: reset)\n\
             # 0 phase opening\n1200 seek 600000\n1300 skip -10000\n# 1500 stall \n1600 pause\n"
        );
        assert!(scenario(&v, "nope").is_none());
    }

    #[test]
    fn plays_outlive_a_restart_without_anything_private() {
        let dir = test_folder();
        let item = "cloud_123456789abc";
        {
            let book = Arc::new(Book::open(&dir));
            let p = Arc::new(Plays::kept_in(book.clone()));
            p.opened(1, tv(), &format!("{item}?token=secret"), PLAY);
            p.closed(1, Ok(()));
            let closed = r#""outcome":"closed","first_frame_ms":320,
                "events":[[1,"choice_audio","eng|aac|auto"],[2,"error","at /srv/x.mkv"]]"#;
            let mut body = told(PLAY, closed);
            body.set("path", item);
            p.heard(tv(), &body).unwrap();
            // Still open when the server goes down.
            p.opened(2, None, "Movies/Private.mkv", "");
            p.moved(2, 3, 4);
            p.checkpoint();
            drop(p.asked(None, "api/v1/stream/abcdef123456", 12, true));
            drop(p.asked(None, "api/v1/stream/abcdef123456", 13, true));
            book.catch_up();
            // What is in memory isn't told twice.
            assert_eq!(list(&p.to_json(), "recent").len(), 1);
        }
        let book = Arc::new(Book::open(&dir));
        let p = Plays::kept_in(book.clone());
        let v = p.to_json();
        for private in ["secret", "tv-1", "Private", "eng|aac", "/srv"] {
            assert!(!v.to_json().contains(private), "{private}");
        }
        let play = &list(&v, "recent")[0];
        assert_eq!(play.s("path"), item);
        assert_eq!(play.get("client").unwrap().n("first_frame_ms"), 320.0);
        assert_eq!(list(play, "engine")[0].s("end"), "ok");
        let alone = list(&v, "engine_only");
        assert_eq!(alone.len(), 2);
        let cut = alone.iter().find(|s| s.s("end") == "unfinished").unwrap();
        assert_eq!(cut.n("seeks"), 3.0);
        let http = alone.iter().find(|s| s.s("kind") == "http").unwrap();
        assert_eq!((http.n("requests"), http.n("bytes_asked")), (2.0, 25.0));
        // Connections are numbered from 1 again: this is another one.
        p.opened(2, None, "other", "");
        book.catch_up();
        assert_eq!(list(&p.to_json(), "engine_only").len(), 3);
        // Turned off, nothing comes back after it was deleted.
        let off = parse(r#"{"diagnostics":false}"#).unwrap();
        book.change(&off).unwrap();
        book.delete(true, false, None).unwrap();
        p.closed(2, Ok(()));
        book.catch_up();
        assert!(keeping::kept(&book).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
