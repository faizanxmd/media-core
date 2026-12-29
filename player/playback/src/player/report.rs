//! What one playing was like, for the server's Journal: when it opened, when the first picture
//! and sound came, every seek, stall and error, and how it ended.
//!
//! The player writes it from its own events (`Core::emit`) and the app's commands, so every
//! platform gets the same. Nothing here is sent anywhere: the app asks for `Player::report()`
//! and posts it to its server. It is bounded (`MAX_EVENTS`; older events are counted, not
//! kept) and costs one short lock per event, never per frame or per packet.
//!
//! An unexplained failure stays `unknown`: a read that failed is a `connection` failure, not
//! "Wi-Fi", since nobody here can tell where between the server and the screen it broke.

use super::state::lock;
use super::{Event, Phase, Snapshot};
use shared::json::Value;
use shared::media::Kind;
use shared::time::Us;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Events kept; older ones are dropped and counted.
const MAX_EVENTS: usize = 200;
/// Longest error text kept.
const MAX_MESSAGE: usize = 160;
/// What the app may say about its own screen.
const ON_SCREEN: [&str; 3] = ["ui_spinner", "ui_warning", "ui_freeze"];

/// What the app asked for, recorded beside what the player did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Play,
    Pause,
    Seek,
    Skip,
    Scrub,
    CommitScrub,
    Audio,
    Subtitle,
}

impl Command {
    pub fn from_name(s: &str) -> Option<Command> {
        Some(match s {
            "play" => Command::Play,
            "pause" => Command::Pause,
            "seek" => Command::Seek,
            "skip" => Command::Skip,
            "scrub" => Command::Scrub,
            "commit_scrub" => Command::CommitScrub,
            "audio" => Command::Audio,
            "subtitle" => Command::Subtitle,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Command::Play => "play",
            Command::Pause => "pause",
            Command::Seek => "seek",
            Command::Skip => "skip",
            Command::Scrub => "scrub",
            Command::CommitScrub => "commit_scrub",
            Command::Audio => "audio",
            Command::Subtitle => "subtitle",
        }
    }
}

/// Where a failure came from, as far as the error says. Never guesses at the network path.
fn cause(kind: &str) -> &'static str {
    match kind {
        "io" => "connection",
        "http" => "server",
        "malformed" => "file",
        "unsupported" => "unsupported",
        "platform" => "device",
        "bug" => "player",
        _ => "unknown",
    }
}

/// Which part of the device a `platform` error names, when no lane said (`Report::fault`).
fn device_part(message: &str) -> &'static str {
    let m = message.to_ascii_lowercase();
    let names = |words: &[&str]| words.iter().any(|w| m.contains(w));
    if names(&["video decoder", "producing pictures", "making pictures"]) {
        "video_decoder"
    } else if names(&["audio decoder", "sound decoder"]) {
        "audio_decoder"
    } else if names(&["audio output", "audiotrack"]) {
        "audio_output"
    } else {
        "device"
    }
}

/// A track as choices name it: language (`und` unknown), codec label, `forced` for forced
/// subtitles. `|` separates the parts, so it is kept out of them.
fn describe(t: &super::TrackInfo) -> String {
    let clean = |s: &str| s.replace('|', "/").chars().take(32).collect::<String>();
    let lang = if t.language.is_empty() {
        "und".to_string()
    } else {
        clean(&t.language)
    };
    let mut s = format!("{lang}|{}", clean(&t.codec));
    if t.forced {
        s.push_str("|forced");
    }
    s
}

/// How things stood when something happened.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    pub position: Us,
    pub ahead: Us,
    pub bytes: usize,
    pub frames_shown: u64,
    pub frames_dropped: u64,
    pub video_stalls: u32,
    /// Bytes a second when the player has room (0: not known), and whether the server itself is
    /// waiting for the film. Together they say whose fault a stall is.
    pub flat_out: u64,
    pub server_waits: bool,
}

impl std::fmt::Display for Sample {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (at, ahead) = (self.position.ms(), self.ahead.ms());
        write!(f, "pos_ms={at} buf_ms={ahead} buf_b={}", self.bytes)?;
        let (shown, dropped) = (self.frames_shown, self.frames_dropped);
        write!(f, " shown={shown} dropped={dropped}")?;
        if self.video_stalls > 0 {
            write!(f, " vstalls={}", self.video_stalls)?;
        }
        if self.flat_out > 0 {
            write!(f, " in_mbps={}", self.flat_out * 8 / 1_000_000)?;
        }
        if self.server_waits {
            write!(f, " server_waits")?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    /// When (in ms), what, and the detail: a phase, an error's text, a target time.
    events: VecDeque<(u64, &'static str, String)>,
    dropped: u64,
    first_frame_ms: Option<u64>,
    first_audio_ms: Option<u64>,
    phase: Option<Phase>,
    /// Ready once since the last open or seek: later buffering is a stall.
    settled: bool,
    /// A seek or skip the app asked for, not yet answered by a picture.
    seeking: bool,
    stall_since: Option<u64>,
    stalls: u32,
    stall_ms: u64,
    seeks: u32,
    errors: u32,
    /// The last error's cause and text.
    last_error: Option<(&'static str, String)>,
    /// The film's sound and subtitle tracks, described by language and codec (track ids mean
    /// nothing across files), for the choices recorded.
    tracks: HashMap<u32, String>,
    /// The app asked for another sound or subtitle track, not yet in effect.
    asked_audio: bool,
    asked_subtitle: bool,
    /// The part of the device the next `platform` error comes from (`Report::fault`).
    fault: Option<&'static str>,
    network_trouble: u32,
    /// The app says what its screen shows (`ON_SCREEN`).
    screen_told: bool,
    closed: bool,
}

impl State {
    fn push(&mut self, ms: u64, kind: &'static str, detail: impl Into<String>) {
        if self.events.len() >= MAX_EVENTS {
            self.events.pop_front();
            self.dropped += 1;
        }
        self.events.push_back((ms, kind, detail.into()));
    }

    /// The stall, if there is one, ends here.
    fn end_stall(&mut self, ms: u64) -> bool {
        let since = self.stall_since.take();
        self.stall_ms += since.map_or(0, |t| ms.saturating_sub(t));
        since.is_some()
    }

    fn phase(&mut self, ms: u64, p: Phase, now: Sample) {
        if self.phase.replace(p) == Some(p) {
            return;
        }
        if p == Phase::Buffering && self.settled && !self.seeking && self.stall_since.is_none() {
            self.stalls += 1;
            self.stall_since = Some(ms);
            return self.push(ms, "stall", now.to_string());
        }
        let went_on = p != Phase::Buffering && self.end_stall(ms);
        self.settled |= p == Phase::Ready;
        let telling = p == Phase::Buffering || (went_on && p == Phase::Ready);
        let detail = match telling {
            true => format!("{} {now}", p.name()),
            false => p.name().into(),
        };
        self.push(ms, "phase", detail);
    }

    /// A track choice: `<language>|<codec>[|forced]` or `off`, then `|picked` when the viewer
    /// chose it (else the player did, from preferences).
    fn choice(&mut self, ms: u64, kind: &'static str, track: Option<u32>, picked: bool) {
        let what = match track {
            Some(id) => self.tracks.get(&id).map_or("und|?", String::as_str),
            None => "off",
        };
        let how = if picked { "picked" } else { "auto" };
        let detail = format!("{what}|{how}");
        self.push(ms, kind, detail);
    }

    /// How the playing ended, or stands.
    fn outcome(&self) -> &'static str {
        let started = self.first_frame_ms.is_some();
        match self.phase {
            Some(Phase::Failed) if started => "failed",
            Some(Phase::Failed) => "failed_start",
            Some(Phase::Ended) => "ended",
            // Closed by the app, with no error.
            _ if self.closed && started => "closed",
            _ if self.closed => "abandoned_start",
            _ if started => "playing",
            _ => "starting",
        }
    }
}

/// One playing's record. Shared by the player's threads.
pub struct Report {
    id: String,
    /// What was opened, as the server names it: the address's path, unescaped for
    /// `core://`, without any query (keys, signatures).
    path: String,
    started: Instant,
    state: Mutex<State>,
}

/// An id unique enough to tie this attempt's reports and the server's records together: no
/// randomness source is needed, only uniqueness on this device over a few days.
pub(super) fn new_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let pid = u64::from(std::process::id());
    // A cheap mix so ids from one boot don't look sequential.
    let x = (t ^ (pid << 40) ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_mul(0xBF58_476D_1CE4_E5B9);
    format!("{x:016x}")
}

/// The path part of `uri`, as the server sees it.
fn uri_path(uri: &str) -> String {
    if crate::source::is_stream(uri) {
        return crate::source::parse_uri(uri)
            .map(|(_, p)| p.split(['?', '#']).next().unwrap_or("").to_string())
            .unwrap_or_default();
    }
    let rest = uri.split_once("://").map_or(uri, |(_, r)| r);
    let path = rest.find('/').map_or("", |i| &rest[i..]);
    path.split(['?', '#']).next().unwrap_or("").to_string()
}

impl Report {
    pub fn new(uri: &str, id: String) -> Report {
        Report {
            id,
            path: uri_path(uri),
            started: Instant::now(),
            state: Mutex::default(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    fn ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Something the player told the app (`Core::emit`), and how things stood.
    pub fn event(&self, e: &Event, now: Sample) {
        let ms = self.ms();
        let mut st = lock(&self.state);
        match e {
            Event::Opened(o) => {
                let d = o.duration.map_or(-1, Us::ms);
                st.push(ms, "opened", format!("duration_ms={d}"));
                let heard_or_read = o.tracks.iter().filter(|t| t.kind != Kind::Video);
                st.tracks = heard_or_read.map(|t| (t.id, describe(t))).collect();
                // What the player chose by itself, from the app's language preferences.
                st.choice(ms, "choice_audio", o.audio, false);
                st.choice(ms, "choice_subtitle", o.subtitle, false);
            }
            Event::Phase(p) => st.phase(ms, *p, now),
            Event::FirstFrame => {
                st.seeking = false;
                if st.first_frame_ms.is_some() {
                    st.push(ms, "seek_frame", now.to_string());
                } else {
                    st.first_frame_ms = Some(ms);
                    st.push(ms, "first_frame", "");
                }
            }
            Event::Network { trouble, .. } => {
                st.network_trouble += u32::from(*trouble);
                let how = if *trouble { "trouble" } else { "recovered" };
                st.push(ms, "network", format!("{how} {now}"));
            }
            Event::Error { kind, message } => {
                st.errors += 1;
                let cause = match *kind {
                    "platform" => st.fault.take().unwrap_or_else(|| device_part(message)),
                    kind => cause(kind),
                };
                let text = format!("{kind}: {}", redact(message));
                st.last_error = Some((cause, text.clone()));
                st.push(ms, "error", text);
            }
            Event::TracksChanged { audio, subtitle } => {
                let id = |t: &Option<u32>| t.map_or(-1, i64::from);
                let now = format!("audio={} subtitle={}", id(audio), id(subtitle));
                st.push(ms, "tracks", now);
                if std::mem::take(&mut st.asked_audio) {
                    st.choice(ms, "choice_audio", *audio, true);
                }
                if std::mem::take(&mut st.asked_subtitle) {
                    st.choice(ms, "choice_subtitle", *subtitle, true);
                }
            }
            Event::Cues(_) | Event::VideoSize { .. } => {}
        }
    }

    /// The video decoder stopped producing pictures while it had input.
    pub fn video_stall(&self, now: Sample) {
        lock(&self.state).push(self.ms(), "video_stall", now.to_string());
    }

    /// What the app says its screen shows (`ON_SCREEN`), or that it will say so.
    pub fn on_screen(&self, kind: &str, detail: &str) {
        let known = ON_SCREEN.into_iter().find(|k| *k == kind);
        let mut st = lock(&self.state);
        st.screen_told |= known.is_some() || kind == "ui_telemetry";
        if let Some(kind) = known {
            st.push(self.ms(), kind, redact(detail));
        }
    }

    /// A decoder or output is failing: `video_decoder`, `audio_decoder` or `audio_output`.
    /// Names the cause of the `platform` error that follows. None: it was dealt with.
    pub fn fault(&self, part: Option<&'static str>) {
        lock(&self.state).fault = part;
    }

    /// A step on the way to the first picture (`start_…`), told once and only until then: the
    /// time between two of them says what a start waited for.
    pub fn start(&self, step: &'static str, detail: impl Into<String>) {
        let ms = self.ms();
        let mut st = lock(&self.state);
        if st.first_frame_ms.is_none() && st.events.iter().all(|e| e.1 != step) {
            st.push(ms, step, detail);
        }
    }

    /// Sound is ready to play (the first time, or after a seek).
    pub fn audio_ready(&self) {
        let ms = self.ms();
        let mut st = lock(&self.state);
        if st.first_audio_ms.is_none() {
            st.first_audio_ms = Some(ms);
            st.push(ms, "first_audio", "");
        }
    }

    /// A command from the app. `at`: the target of a seek, or how far a skip goes.
    pub fn command(&self, c: Command, at: Option<Us>, now: Sample) {
        let ms = self.ms();
        let mut st = lock(&self.state);
        // Scrub steps come many a second: only the first of a drag is kept.
        if c == Command::Scrub && st.events.back().is_some_and(|e| e.1 == "scrub") {
            return;
        }
        let mut detail = Vec::new();
        if let Some(at) = at {
            let key = if c == Command::Skip { "by_ms" } else { "to_ms" };
            detail.push(format!("{key}={}", at.ms()));
        }
        match c {
            Command::Seek | Command::Skip | Command::CommitScrub => {
                st.seeks += 1;
                st.seeking = true;
                // Running dry at a seek isn't a stall.
                st.end_stall(ms);
                detail.push(now.to_string());
            }
            Command::Audio => st.asked_audio = true,
            Command::Subtitle => st.asked_subtitle = true,
            _ => {}
        }
        st.push(ms, c.name(), detail.join(" "));
    }

    /// The app closed the player.
    pub fn closed(&self) {
        let ms = self.ms();
        let mut st = lock(&self.state);
        if !std::mem::replace(&mut st.closed, true) {
            st.end_stall(ms);
            st.push(ms, "close", "");
        }
    }

    /// The record as it goes to the server, with the live numbers from `snap`.
    pub fn to_json(&self, snap: &Snapshot) -> String {
        let ms = self.ms();
        let st = lock(&self.state);
        let s = &snap.stats;
        let stalled_now = st.stall_since.map_or(0, |t| ms.saturating_sub(t));
        let event = |(ms, kind, detail): &(u64, &str, String)| {
            Value::Arr(vec![(*ms).into(), (*kind).into(), detail.as_str().into()])
        };
        let mut o = Value::obj();
        o.push("v", 1);
        o.push("attempt", self.id.as_str());
        o.push("age_ms", ms);
        o.push("outcome", st.outcome());
        o.push("path", self.path.as_str());
        if let Some((cause, text)) = &st.last_error {
            o.push("cause", *cause);
            o.push("error", text.as_str());
        }
        o.push("first_frame_ms", st.first_frame_ms);
        o.push("first_audio_ms", st.first_audio_ms);
        o.push("startup_ms", s.startup_ms);
        o.push("last_seek_ms", s.last_seek_ms);
        o.push("position_ms", snap.position.ms());
        o.push("duration_ms", snap.duration.map_or(-1, Us::ms));
        o.push("buffer_ahead_ms", s.buffer_ahead_ms);
        o.push("buffer_bytes", s.buffer_bytes);
        o.push("playing", snap.playing);
        o.push("seeks", st.seeks);
        o.push("stalls", st.stalls);
        o.push("stall_ms", st.stall_ms + stalled_now);
        o.push("video_stalls", s.video_stalls);
        o.push("errors", st.errors);
        o.push("network_trouble", st.network_trouble);
        o.push("network_bytes", s.network_bytes);
        o.push("network_rate", s.network_rate);
        o.push("network_flat_out", s.network_flat_out);
        o.push("reconnects", s.reconnects);
        o.push("frames_shown", s.frames_shown);
        o.push("frames_dropped", s.frames_dropped);
        o.push("head_started", s.head_started);
        o.push("ui_telemetry", st.screen_told);
        o.push("video_decoder", s.video_decoder.as_str());
        o.push("audio_path", s.audio_path.as_str());
        o.push("dropped_events", st.dropped);
        o.push("events", Value::Arr(st.events.iter().map(event).collect()));
        o.to_json()
    }
}

/// One step of a replayable scenario: what the app asked for, and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub at_ms: u64,
    pub command: Command,
    /// A seek's or scrub's target, or a skip's distance, in ms.
    pub arg_ms: Option<i64>,
}

/// Reads a scenario: a line a step, `<ms> <command> [<target or distance ms>]`, `#` comments.
/// `core-engine diag --scenario <attempt>` writes them from an app's report.
pub fn parse_scenario(text: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let bad = || format!("line {}: {line:?}", n + 1);
        let mut w = line.split_whitespace();
        let at_ms = w.next().and_then(|t| t.parse().ok()).ok_or_else(bad)?;
        let command = w.next().and_then(Command::from_name).ok_or_else(bad)?;
        let arg_ms = match w.next() {
            Some(a) => Some(a.parse().map_err(|_| bad())?),
            None => None,
        };
        steps.push(Step {
            at_ms,
            command,
            arg_ms,
        });
    }
    steps.sort_by_key(|s| s.at_ms);
    Ok(steps)
}

/// Does `step` on `p`. Targets wrap into `clip_ms`, so a report from a two-hour film replays
/// on a short test clip (the timings and order are what is reproduced, not the film).
pub fn replay_step(p: &super::Player, step: &Step, clip_ms: i64) {
    let at = |ms: i64| Us::from_ms(ms.rem_euclid(clip_ms.max(1)));
    match (step.command, step.arg_ms) {
        (Command::Play, _) => p.play(),
        (Command::Pause, _) => p.pause(),
        (Command::Seek, Some(t)) => p.seek(at(t), super::SeekMode::Keyframe),
        (Command::Skip, Some(d)) => p.skip(Us::from_ms(d)),
        (Command::Scrub, Some(t)) => p.scrub(at(t)),
        (Command::CommitScrub, Some(t)) => p.commit_scrub(at(t), super::SeekMode::Keyframe),
        // Track switches name tracks of the original film: replayed as no change.
        _ => {}
    }
}

/// Error text without what a URL may carry after `?` (keys, signed links), and short.
pub fn redact(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len().min(MAX_MESSAGE));
    for (i, word) in msg.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        match word.find('?') {
            Some(q) if word.contains("://") || word.contains('=') => {
                out.push_str(&word[..q]);
                out.push_str("?…");
            }
            _ => out.push_str(word),
        }
    }
    if out.chars().count() > MAX_MESSAGE {
        out = out.chars().take(MAX_MESSAGE).collect();
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> Report {
        Report::new("", new_id())
    }

    fn json(log: &Report) -> Value {
        shared::json::parse(&log.to_json(&Snapshot::default())).unwrap()
    }

    fn happens(log: &Report, events: &[Event]) {
        for e in events {
            log.event(e, Sample::default());
        }
    }

    fn asked(log: &Report, c: Command, at: Option<Us>) {
        log.command(c, at, Sample::default());
    }

    fn error(kind: &'static str, message: &str) -> Event {
        Event::Error {
            kind,
            message: message.into(),
        }
    }

    fn kinds(log: &Report) -> Vec<&'static str> {
        lock(&log.state).events.iter().map(|e| e.1).collect()
    }

    #[test]
    fn a_start_a_stall_and_a_seek() {
        let ready = Event::Phase(Phase::Ready);
        let dry = Event::Phase(Phase::Buffering);
        let log = log();
        happens(&log, std::slice::from_ref(&dry));
        assert_eq!(json(&log).s("outcome"), "starting");
        log.audio_ready();
        happens(&log, &[Event::FirstFrame, ready.clone()]);
        assert_eq!(json(&log).s("outcome"), "playing");
        // Running dry while playing: a stall.
        happens(&log, &[dry.clone(), ready.clone()]);
        // A seek's loading isn't one.
        asked(&log, Command::Seek, Some(Us::from_secs(60)));
        happens(&log, &[dry, Event::FirstFrame, ready]);
        log.closed();
        log.closed();
        let j = json(&log);
        assert_eq!(j.s("outcome"), "closed");
        assert_eq!((j.n("stalls"), j.n("seeks")), (1.0, 1.0));
        assert!(j.to_json().contains("\"seek\",\"to_ms=60000 pos_ms=0 "));
        assert_eq!(
            kinds(&log),
            [
                "phase",
                "first_audio",
                "first_frame",
                "phase",
                "stall",
                "phase",
                "seek",
                "phase",
                "seek_frame",
                "phase",
                "close"
            ]
        );
    }

    #[test]
    fn steps_of_a_start_are_told_once_and_only_until_the_first_picture() {
        let log = log();
        log.start("start_source", "");
        log.start("start_source", "again");
        happens(&log, &[Event::FirstFrame]);
        log.start("start_fed", "");
        assert_eq!(kinds(&log), ["start_source", "first_frame"]);
    }

    #[test]
    fn a_failed_start_names_its_cause_without_guessing_wifi() {
        let log = log();
        let lost = "read failed: \"reset\" http://10.0.0.2/x?token=abc";
        happens(&log, &[error("io", lost), Event::Phase(Phase::Failed)]);
        let j = json(&log);
        assert_eq!(j.s("outcome"), "failed_start");
        assert_eq!(j.s("cause"), "connection");
        assert_eq!(
            j.s("error"),
            "io: read failed: \"reset\" http://10.0.0.2/x?…"
        );
        assert_eq!(cause("something new"), "unknown");
    }

    #[test]
    fn scenarios_parse_in_time_order_and_reject_junk() {
        let s = parse_scenario(
            "# from a report\n900 seek 60000\n100 pause\n\n500 skip -10000 # back\n",
        )
        .unwrap();
        assert_eq!(
            s.iter()
                .map(|s| (s.at_ms, s.command, s.arg_ms))
                .collect::<Vec<_>>(),
            [
                (100, Command::Pause, None),
                (500, Command::Skip, Some(-10_000)),
                (900, Command::Seek, Some(60_000))
            ]
        );
        assert!(parse_scenario("10 dance").is_err());
        assert!(parse_scenario("x seek 1").is_err());
        assert!(parse_scenario("1 seek soon").is_err());
    }

    #[test]
    fn the_path_never_carries_a_query() {
        let path = |uri| json(&Report::new(uri, new_id())).s("path").to_string();
        assert_eq!(
            path("core://10.0.0.2:8791/Movies/A%20B.mkv?k=v"),
            "Movies/A B.mkv"
        );
        assert_eq!(
            path("http://10.0.0.2:8790/api/v1/stream/x?token=k"),
            "/api/v1/stream/x"
        );
        assert_eq!(path("/srv/media/film.mkv"), "/srv/media/film.mkv");
    }

    #[test]
    fn device_failures_name_the_part() {
        let log = log();
        let cause = |message| {
            happens(&log, &[error("platform", message)]);
            json(&log).s("cause").to_string()
        };
        log.fault(Some("audio_output"));
        assert_eq!(cause("device: write failed"), "audio_output");
        // What a lane said counts once.
        assert_eq!(cause("device: something else"), "device");
        assert_eq!(cause("device: no video decoder"), "video_decoder");
        assert_eq!(cause("device: no audio decoder"), "audio_decoder");
    }

    #[test]
    fn closing_before_the_first_picture_is_an_abandoned_start() {
        let log = log();
        happens(&log, &[Event::Phase(Phase::Opening)]);
        log.closed();
        assert_eq!(json(&log).s("outcome"), "abandoned_start");
    }

    #[test]
    fn it_stays_bounded_and_a_drag_is_one_event() {
        let log = log();
        for i in 0..50 {
            asked(&log, Command::Scrub, Some(Us::from_secs(i)));
        }
        assert_eq!(kinds(&log), ["scrub"]);
        for _ in 0..(MAX_EVENTS + 25) {
            asked(&log, Command::Play, None);
        }
        assert_eq!(kinds(&log).len(), MAX_EVENTS);
        assert_eq!(json(&log).n("dropped_events"), 26.0);
    }
}
