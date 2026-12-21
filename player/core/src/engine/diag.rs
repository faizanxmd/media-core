//! One playback attempt, as diagnostics see it: when it opened, when the first picture and
//! sound came, every seek, stall and error, and how it ended.
//!
//! The player feeds this from its own events (`Core::emit`) and the app's commands, so every
//! platform gets the same record. Nothing here is sent anywhere: the app asks for
//! `Player::diagnostics()` (compact JSON) and posts it to its server. The log is bounded
//! (`MAX_EVENTS`; older events are counted, not kept) and costs one short lock per event,
//! never per frame or per packet.
//!
//! An unexplained failure stays `unknown`: a read that failed is a `connection` failure, not
//! "Wi-Fi", since the log can't tell where between the server and the screen it broke.

use super::{Event, Phase, Snapshot};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

/// Events kept per attempt; older ones are dropped and counted.
pub const MAX_EVENTS: usize = 200;
/// Longest error text kept.
const MAX_MESSAGE: usize = 160;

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

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    ms: u64,
    kind: &'static str,
    /// Extra detail: a phase, an error's kind and text, a target time.
    detail: String,
}

/// How an attempt ended (or stands, while it runs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Still opening or loading the first picture.
    Starting,
    Playing,
    Ended,
    /// Failed before the first picture.
    FailedStart,
    /// Failed after playing.
    Failed,
    /// Closed by the app before the first picture, with no error.
    AbandonedStart,
    /// Closed by the app after playing.
    Closed,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Starting => "starting",
            Outcome::Playing => "playing",
            Outcome::Ended => "ended",
            Outcome::FailedStart => "failed_start",
            Outcome::Failed => "failed",
            Outcome::AbandonedStart => "abandoned_start",
            Outcome::Closed => "closed",
        }
    }
}

/// Where a failure came from, as far as the error says. Never guesses at the network path.
pub fn cause(kind: &str) -> &'static str {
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

/// Which part of the device failed, for a `platform` error: what the failing lane said
/// (`Log::fault`), else what the message names, else just `device`.
pub fn device_cause(hint: Option<&'static str>, message: &str) -> &'static str {
    if let Some(h) = hint {
        return h;
    }
    let m = message.to_ascii_lowercase();
    if m.contains("video decoder")
        || m.contains("producing pictures")
        || m.contains("making pictures")
    {
        "video_decoder"
    } else if m.contains("audio decoder") || m.contains("sound decoder") {
        "audio_decoder"
    } else if m.contains("audio output") || m.contains("audiotrack") {
        "audio_output"
    } else {
        "device"
    }
}

/// Lightweight condition snapshot attached to seek, stall, and network transitions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    pub pos_ms: Option<i64>,
    pub buf_ms: Option<i64>,
    pub buf_bytes: Option<u64>,
    pub frames_shown: Option<u64>,
    pub frames_dropped: Option<u64>,
    pub video_stalls: Option<u32>,
}

impl Sample {
    fn is_empty(&self) -> bool {
        self.pos_ms.is_none()
            && self.buf_ms.is_none()
            && self.buf_bytes.is_none()
            && self.frames_shown.is_none()
            && self.frames_dropped.is_none()
            && self.video_stalls.is_none()
    }

    fn format(&self) -> String {
        let mut parts = Vec::new();
        if let Some(v) = self.pos_ms {
            parts.push(format!("pos_ms={v}"));
        }
        if let Some(v) = self.buf_ms {
            parts.push(format!("buf_ms={v}"));
        }
        if let Some(v) = self.buf_bytes {
            parts.push(format!("buf_b={v}"));
        }
        if let Some(v) = self.frames_shown {
            parts.push(format!("shown={v}"));
        }
        if let Some(v) = self.frames_dropped {
            parts.push(format!("dropped={v}"));
        }
        if let Some(v) = self.video_stalls.filter(|&n| n > 0) {
            parts.push(format!("vstalls={v}"));
        }
        parts.join(" ")
    }
}

#[derive(Default)]
struct State {
    events: VecDeque<Entry>,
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
    /// The last error's kind, text and cause.
    last_error: Option<(&'static str, String, &'static str)>,
    /// The film's sound and subtitle tracks, described by language and codec (track ids mean
    /// nothing across files), for the choices recorded.
    tracks: std::collections::HashMap<u32, String>,
    /// The app asked for another sound or subtitle track, not yet in effect.
    asked_audio: bool,
    asked_subtitle: bool,
    /// The part of the device the next `platform` error comes from (`Log::fault`).
    fault: Option<&'static str>,
    network_trouble: u32,
    /// True once the app reports UI telemetry (spinner/warning/freeze support).
    ui_telemetry: bool,
    closed: bool,
}

/// The attempt's record. Shared by the player's threads.
pub struct Log {
    id: String,
    /// What was opened, as the server names it: the address's path, unescaped for
    /// `core://`, without any query (keys, signatures).
    path: String,
    started: Instant,
    state: Mutex<State>,
}

static NEXT: AtomicU64 = AtomicU64::new(1);

/// An id unique enough to tie this attempt's reports and the server's records together: no
/// randomness source is needed, only uniqueness on this device over a few days.
pub(super) fn new_id() -> String {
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

impl Default for Log {
    fn default() -> Self {
        Log::new()
    }
}

/// The path part of `uri`, as the server sees it.
pub fn uri_path(uri: &str) -> String {
    if crate::stream::is_stream(uri) {
        return crate::stream::parse_uri(uri)
            .map(|(_, p)| p.split(['?', '#']).next().unwrap_or("").to_string())
            .unwrap_or_default();
    }
    let rest = uri.split_once("://").map_or(uri, |(_, r)| r);
    let path = rest.find('/').map_or("", |i| &rest[i..]);
    path.split(['?', '#']).next().unwrap_or("").to_string()
}

impl Log {
    pub fn new() -> Log {
        Log::for_uri("")
    }

    pub fn for_uri(uri: &str) -> Log {
        Log::with_id(uri, new_id())
    }

    pub fn with_id(uri: &str, id: String) -> Log {
        Log {
            id,
            path: uri_path(uri),
            started: Instant::now(),
            state: Mutex::default(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn push(st: &mut State, ms: u64, kind: &'static str, detail: String) {
        if st.events.len() >= MAX_EVENTS {
            st.events.pop_front();
            st.dropped += 1;
        }
        st.events.push_back(Entry { ms, kind, detail });
    }

    /// A player event (called from `Core::emit`). Subtitle cues are ignored.
    pub fn event(&self, e: &Event) {
        self.event_with(e, Sample::default());
    }

    /// A player event with a lightweight condition snapshot (playhead, buffer, frame counts).
    pub fn event_with(&self, e: &Event, sample: Sample) {
        if matches!(e, Event::Cues(_) | Event::VideoSize { .. }) {
            return;
        }
        let ms = self.ms();
        let mut st = self.lock();
        match e {
            Event::Opened(o) => {
                let d = o.duration.map_or(-1, |d| d.0 / 1000);
                Self::push(&mut st, ms, "opened", format!("duration_ms={d}"));
                st.tracks = o
                    .tracks
                    .iter()
                    .filter(|t| {
                        matches!(
                            t.kind,
                            crate::media::Kind::Audio | crate::media::Kind::Subtitle
                        )
                    })
                    .map(|t| (t.id, describe(t)))
                    .collect();
                // What the player chose by itself, from the app's language preferences.
                Self::choice(&mut st, ms, "choice_audio", o.audio, false);
                Self::choice(&mut st, ms, "choice_subtitle", o.subtitle, false);
            }
            Event::Phase(p) => self.phase(&mut st, ms, *p, sample),
            Event::FirstFrame => {
                let after_seek = st.first_frame_ms.is_some();
                st.first_frame_ms.get_or_insert(ms);
                st.seeking = false;
                Self::push(
                    &mut st,
                    ms,
                    if after_seek {
                        "seek_frame"
                    } else {
                        "first_frame"
                    },
                    if after_seek && !sample.is_empty() {
                        sample.format()
                    } else {
                        String::new()
                    },
                );
            }
            Event::Network { trouble } => {
                if *trouble {
                    st.network_trouble += 1;
                }
                let base = if *trouble { "trouble" } else { "recovered" };
                let detail = if sample.is_empty() {
                    base.into()
                } else {
                    format!("{base} {}", sample.format())
                };
                Self::push(&mut st, ms, "network", detail);
            }
            Event::Error { kind, message } => {
                st.errors += 1;
                let msg = redact(message);
                let c = match *kind {
                    "platform" => device_cause(st.fault.take(), message),
                    k => cause(k),
                };
                st.last_error = Some((kind, msg.clone(), c));
                Self::push(&mut st, ms, "error", format!("{kind}: {msg}"));
            }
            Event::TracksChanged { audio, subtitle } => {
                let a = audio.map_or(-1, |t| t as i64);
                let s = subtitle.map_or(-1, |t| t as i64);
                Self::push(&mut st, ms, "tracks", format!("audio={a} subtitle={s}"));
                if std::mem::take(&mut st.asked_audio) {
                    Self::choice(&mut st, ms, "choice_audio", *audio, true);
                }
                if std::mem::take(&mut st.asked_subtitle) {
                    Self::choice(&mut st, ms, "choice_subtitle", *subtitle, true);
                }
            }
            Event::Cues(_) | Event::VideoSize { .. } => {}
        }
    }

    fn phase(&self, st: &mut State, ms: u64, p: Phase, sample: Sample) {
        let was = st.phase.replace(p);
        if was == Some(p) {
            return;
        }
        let mut ended_stall = false;
        match p {
            Phase::Ready => {
                if let Some(since) = st.stall_since.take() {
                    st.stall_ms += ms.saturating_sub(since);
                    ended_stall = true;
                }
                st.settled = true;
            }
            Phase::Buffering if st.settled && !st.seeking && st.stall_since.is_none() => {
                st.stalls += 1;
                st.stall_since = Some(ms);
                Self::push(st, ms, "stall", sample.format());
                return;
            }
            Phase::Ended | Phase::Failed => {
                if let Some(since) = st.stall_since.take() {
                    st.stall_ms += ms.saturating_sub(since);
                }
            }
            _ => {}
        }
        let name = match p {
            Phase::Opening => "opening",
            Phase::Buffering => "buffering",
            Phase::Ready => "ready",
            Phase::Ended => "ended",
            Phase::Failed => "failed",
        };
        let detail = if (ended_stall || p == Phase::Buffering) && !sample.is_empty() {
            format!("{name} {}", sample.format())
        } else {
            name.into()
        };
        Self::push(st, ms, "phase", detail);
    }

    /// A video decoder stall (decoder stopped producing pictures while input was available).
    pub fn video_stall(&self, sample: Sample) {
        let ms = self.ms();
        let mut st = self.lock();
        Self::push(&mut st, ms, "video_stall", sample.format());
    }

    /// An app UI diagnostic transition (spinner, warning, silent freeze, or telemetry capability).
    pub fn ui_event(&self, kind: &str, detail: &str) {
        let kind: &'static str = match kind {
            "ui_spinner" => "ui_spinner",
            "ui_warning" => "ui_warning",
            "ui_freeze" => "ui_freeze",
            "ui_telemetry" => {
                self.lock().ui_telemetry = true;
                return;
            }
            _ => return,
        };
        let ms = self.ms();
        let mut st = self.lock();
        st.ui_telemetry = true;
        Self::push(&mut st, ms, kind, redact(detail));
    }

    /// A decoder or output is failing: `video_decoder`, `audio_decoder` or `audio_output`.
    /// Names the cause of the `platform` error that follows.
    pub fn fault(&self, part: &'static str) {
        self.lock().fault = Some(part);
    }

    /// A fault was dealt with (passthrough refused: decoding instead).
    pub fn clear_fault(&self) {
        self.lock().fault = None;
    }

    /// A track choice: `<language>|<codec>[|forced]` or `off`, then `|picked` when the viewer
    /// chose it (else the player did, from preferences).
    fn choice(st: &mut State, ms: u64, kind: &'static str, track: Option<u32>, picked: bool) {
        let what = match track {
            Some(id) => st
                .tracks
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "und|?".into()),
            None => "off".into(),
        };
        let how = if picked { "picked" } else { "auto" };
        Self::push(st, ms, kind, format!("{what}|{how}"));
    }

    /// Sound is ready to play (the first time, or after a seek).
    pub fn audio_ready(&self) {
        let ms = self.ms();
        let mut st = self.lock();
        if st.first_audio_ms.is_none() {
            st.first_audio_ms = Some(ms);
            Self::push(&mut st, ms, "first_audio", String::new());
        }
    }

    /// A command from the app. `at_us` is the target time, for seeks.
    pub fn command(&self, c: Command, at_us: Option<i64>) {
        self.command_with(c, at_us, Sample::default());
    }

    /// A command from the app with a condition snapshot at the time of the command.
    pub fn command_with(&self, c: Command, at_us: Option<i64>, sample: Sample) {
        let ms = self.ms();
        let mut st = self.lock();
        let is_nav = matches!(c, Command::Seek | Command::Skip | Command::CommitScrub);
        if is_nav {
            st.seeks += 1;
            st.seeking = true;
            // Running dry at a seek isn't a stall: the stall, if any, ends here.
            if let Some(since) = st.stall_since.take() {
                st.stall_ms += ms.saturating_sub(since);
            }
        }
        match c {
            Command::Audio => st.asked_audio = true,
            Command::Subtitle => st.asked_subtitle = true,
            _ => {}
        }
        // Scrub steps come many a second: only the first of a drag is kept.
        if c == Command::Scrub && st.events.back().is_some_and(|e| e.kind == "scrub") {
            return;
        }
        let key = if c == Command::Skip { "by_ms" } else { "to_ms" };
        let mut detail = at_us
            .map(|t| format!("{key}={}", t / 1000))
            .unwrap_or_default();
        if is_nav && !sample.is_empty() {
            if !detail.is_empty() {
                detail.push(' ');
            }
            detail.push_str(&sample.format());
        }
        Self::push(&mut st, ms, c.name(), detail);
    }

    /// The app closed the player.
    pub fn closed(&self) {
        let ms = self.ms();
        let mut st = self.lock();
        if !st.closed {
            st.closed = true;
            if let Some(since) = st.stall_since.take() {
                st.stall_ms += ms.saturating_sub(since);
            }
            Self::push(&mut st, ms, "close", String::new());
        }
    }

    pub fn outcome(&self) -> Outcome {
        let st = self.lock();
        outcome(&st)
    }

    /// The record as compact JSON, with the live numbers from `snap`.
    pub fn to_json(&self, snap: &Snapshot) -> String {
        let ms = self.ms();
        let st = self.lock();
        let mut o = String::with_capacity(512 + st.events.len() * 40);
        let s = &snap.stats;
        let _ = write!(
            o,
            "{{\"v\":1,\"attempt\":\"{}\",\"age_ms\":{ms},\"outcome\":\"{}\",\"path\":",
            self.id,
            outcome(&st).name()
        );
        quote(&mut o, &self.path);
        if let Some((kind, msg, c)) = &st.last_error {
            let _ = write!(o, ",\"cause\":\"{c}\",\"error\":");
            quote(&mut o, &format!("{kind}: {msg}"));
        }
        let opt = |v: Option<u64>| v.map_or("null".to_string(), |v| v.to_string());
        let _ = write!(
            o,
            ",\"first_frame_ms\":{},\"first_audio_ms\":{},\"startup_ms\":{},\"last_seek_ms\":{}",
            opt(st.first_frame_ms),
            opt(st.first_audio_ms),
            s.startup_ms,
            s.last_seek_ms
        );
        let ongoing = st.stall_since.map_or(0, |t| ms.saturating_sub(t));
        let _ = write!(
            o,
            ",\"position_ms\":{},\"duration_ms\":{},\"buffer_ahead_ms\":{},\"buffer_bytes\":{},\"playing\":{}",
            snap.position.0 / 1000,
            snap.duration.map_or(-1, |d| d.0 / 1000),
            s.buffer_ahead_ms,
            s.buffer_bytes,
            snap.playing
        );
        let _ = write!(
            o,
            ",\"seeks\":{},\"stalls\":{},\"stall_ms\":{},\"video_stalls\":{},\"errors\":{},\"network_trouble\":{}",
            st.seeks,
            st.stalls,
            st.stall_ms + ongoing,
            s.video_stalls,
            st.errors,
            st.network_trouble
        );
        let _ = write!(
            o,
            ",\"network_bytes\":{},\"network_rate\":{},\"reconnects\":{},\"frames_shown\":{},\"frames_dropped\":{},\"prewarmed\":{},\"ui_telemetry\":{}",
            s.network_bytes, s.network_rate, s.reconnects, s.frames_shown, s.frames_dropped, s.prewarmed, st.ui_telemetry
        );
        o.push_str(",\"video_decoder\":");
        quote(&mut o, &s.video_decoder);
        o.push_str(",\"audio_path\":");
        quote(&mut o, &s.audio_path);
        let _ = write!(o, ",\"dropped_events\":{},\"events\":[", st.dropped);
        for (i, e) in st.events.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            let _ = write!(o, "[{},\"{}\",", e.ms, e.kind);
            quote(&mut o, &e.detail);
            o.push(']');
        }
        o.push_str("]}");
        o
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
    use crate::Us;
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

fn outcome(st: &State) -> Outcome {
    let started = st.first_frame_ms.is_some();
    match st.phase {
        Some(Phase::Failed) if started => Outcome::Failed,
        Some(Phase::Failed) => Outcome::FailedStart,
        Some(Phase::Ended) => Outcome::Ended,
        _ if st.closed && started => Outcome::Closed,
        _ if st.closed => Outcome::AbandonedStart,
        _ if started => Outcome::Playing,
        _ => Outcome::Starting,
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

fn quote(o: &mut String, s: &str) {
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{:04x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_tracks_stalls_seeks_redacts_secrets_and_stays_bounded() {
        let log = Log::for_uri("core://10.0.0.2:8791/id1?token=secret");
        log.event(&Event::Phase(Phase::Buffering));
        log.audio_ready();
        log.event(&Event::FirstFrame);
        log.event(&Event::Phase(Phase::Ready));
        log.event(&Event::Phase(Phase::Buffering));
        log.event(&Event::Phase(Phase::Ready));
        log.command(Command::Seek, Some(60_000_000));
        log.event(&Event::Phase(Phase::Buffering));
        log.event(&Event::FirstFrame);
        log.event(&Event::Phase(Phase::Ready));
        log.event(&Event::Error {
            kind: "io",
            message: "connection reset http://10.0.0.2/x?token=abc".into(),
        });
        log.closed();
        let j = log.to_json(&Snapshot::default());
        assert!(j.contains("\"outcome\":\"closed\""));
        assert!(j.contains("\"stalls\":1"));
        assert!(j.contains("\"path\":\"id1\""));
        assert!(!j.contains("secret") && !j.contains("token"));

        let s = parse_scenario("900 seek 60000\n100 pause\n").unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].command, Command::Pause);
        assert!(parse_scenario("10 dance").is_err());

        for _ in 0..(MAX_EVENTS + 10) {
            log.command(Command::Play, None);
        }
        assert_eq!(log.lock().events.len(), MAX_EVENTS);
    }
}
