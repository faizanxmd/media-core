//! Intro and credits markers found by listening, for files whose chapters don't name them.
//!
//! Episodes of a season share their title music: the start of each episode is fingerprinted
//! with ffmpeg's `chromaprint` muxer (32-bit sub-fingerprints, one every ~0.124 s), and two
//! episodes are lined up at every plausible shift; the longest stretch whose sub-fingerprints
//! differ in at most a few bits is the shared intro. The end of each episode is matched the
//! same way for shared credits music. Where that finds nothing (films, single episodes,
//! credits over changing songs), the end is watched for rolling credits or a fade to black
//! with silence.
//!
//! Results go to `<state>/markers.json` (keyed by path, with the file's size and time), and
//! fingerprints to `<state>/markers/<id>.fp`, so a file is listened to once. The catalog
//! reads the results; chapters named "Intro"/"Credits" always win.

use crate::json::{self, Value};
use crate::library::catalog::{write_atomic_private, Catalog, Item, Kind};
use crate::pictures::strip::{polite_ffmpeg, run_preemptible, RunOutcome};
use crate::playing::audio_decode;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Seconds between chromaprint sub-fingerprints (1365 samples at 11025 Hz).
pub const ITEM_SECS: f64 = 1365.0 / 11025.0;
/// How much sound one sub-fingerprint hears past its start: a 4096-sample frame plus the
/// 15 frames after it its filters look across.
pub const ITEM_REACH: f64 = (4096.0 + 15.0 * 1365.0) / 11025.0;
/// A sub-fingerprint still matches when about two thirds of what it hears is shared, so a
/// shared stretch ends this far past its last match.
pub const MATCH_REACH: f64 = ITEM_REACH * 2.0 / 3.0;
/// Seconds listened to at the start of an episode for its intro.
pub const HEAD_SECS: f64 = 600.0;
/// Seconds listened to at the end of an episode for its credits.
pub const TAIL_SECS: f64 = 360.0;
pub const INTRO_MIN: f64 = 15.0;
pub const INTRO_MAX: f64 = 240.0;
pub const CREDITS_MIN: f64 = 15.0;
/// Two sub-fingerprints are the same sound when at most this many of their bits differ.
const MAX_BITS: u32 = 6;
/// A shared stretch may have holes this long (a sound effect over the theme).
const MAX_GAP_SECS: f64 = 3.5;
/// Of a shared stretch, at least this share of sub-fingerprints must match.
const MIN_DENSITY: f64 = 0.6;
/// Each episode is compared with this many episodes on either side of it.
const NEIGHBOURS: usize = 3;
/// Bumped when detection changes enough to look at every file again.
pub const VERSION: i64 = 1;

pub type Span = (f64, f64);

/// The same stretch of sound, in each of the two fingerprints' seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shared {
    pub a: Span,
    pub b: Span,
}

fn same(x: u32, y: u32) -> bool {
    (x ^ y).count_ones() <= MAX_BITS
}

/// Shifts (index in `a` minus index in `b`) worth lining up: those where identical
/// sub-fingerprints agree, or, failing that, those where most nearly-identical ones do.
fn candidate_shifts(a: &[u32], b: &[u32], min_items: usize) -> Vec<isize> {
    let mut index: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, &v) in a.iter().enumerate() {
        let e = index.entry(v).or_default();
        // Silence and steady tones repeat one value: don't let them vote everywhere.
        if e.len() < 4 {
            e.push(i);
        }
    }
    let mut votes: HashMap<isize, usize> = HashMap::new();
    for (j, v) in b.iter().enumerate() {
        for &i in index.get(v).into_iter().flatten() {
            *votes.entry(i as isize - j as isize).or_default() += 1;
        }
    }
    let mut top: Vec<(isize, usize)> = votes.into_iter().filter(|&(_, n)| n >= 3).collect();
    if top.is_empty() {
        // Re-encoded sound rarely repeats a value exactly: count near matches at every shift.
        let need = (min_items / 2).max(1);
        top = (-(b.len() as isize) + 1..a.len() as isize)
            .map(|s| {
                let lo = s.max(0) as usize;
                let hi = a.len().min((b.len() as isize + s).max(0) as usize);
                let n = (lo..hi)
                    .filter(|&i| same(a[i], b[(i as isize - s) as usize]))
                    .count();
                (s, n)
            })
            .filter(|&(_, n)| n >= need)
            .collect();
    }
    top.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
    top.truncate(6);
    let mut out: Vec<isize> = Vec::new();
    // A neighbouring shift sometimes lines up a little better.
    for (s, _) in top {
        for d in [0, -1, 1] {
            if !out.contains(&(s + d)) {
                out.push(s + d);
            }
        }
    }
    out
}

/// Stretches matching at `shift`, holes no longer than `max_gap`: (first, last, matched)
/// as indices into `a`.
fn runs(a: &[u32], b: &[u32], shift: isize, max_gap: usize) -> Vec<(usize, usize, usize)> {
    let lo = shift.max(0) as usize;
    let hi = a.len().min((b.len() as isize + shift).max(0) as usize);
    let mut out = Vec::new();
    let mut cur: Option<(usize, usize, usize)> = None;
    for i in lo..hi {
        if !same(a[i], b[(i as isize - shift) as usize]) {
            continue;
        }
        cur = match cur {
            Some((f, l, n)) if i - l <= max_gap + 1 => Some((f, i, n + 1)),
            Some(r) => {
                out.push(r);
                Some((i, i, 1))
            }
            None => Some((i, i, 1)),
        };
    }
    out.extend(cur);
    out
}

/// `run` without the stray matches at its ends: each end moves in until most of the second
/// after (or before) it matches.
fn tighten(
    a: &[u32],
    b: &[u32],
    shift: isize,
    (mut f, mut l): (usize, usize),
) -> (usize, usize, usize) {
    const W: usize = 8;
    let hit = |i: usize| same(a[i], b[(i as isize - shift) as usize]);
    let dense =
        |from: usize, to: usize| (from..=to).filter(|&i| hit(i)).count() * 4 >= (to - from + 1) * 3;
    while l - f >= W && !(hit(f) && dense(f, f + W - 1)) {
        f += 1;
    }
    while l - f >= W && !(hit(l) && dense(l + 1 - W, l)) {
        l -= 1;
    }
    (f, l, (f..=l).filter(|&i| hit(i)).count())
}

/// Whether a stretch of fingerprint is real sound rather than silence or one held note
/// (which match anything like them). Neighbouring sub-fingerprints hear mostly the same
/// frames, so sound is judged by how it changes over about a second.
fn lively(fp: &[u32]) -> bool {
    const STEP: usize = 8;
    if fp.len() <= STEP {
        return false;
    }
    let changes = fp
        .windows(STEP + 1)
        .filter(|w| !same(w[0], w[STEP]))
        .count();
    let mut distinct: Vec<u32> = fp.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    // A looping riff repeats its values; silence and held notes have only a handful.
    changes * 2 >= fp.len() - STEP && distinct.len() >= 24
}

/// The longest stretch of sound `a` and `b` share, `min_secs` to `max_secs` long.
pub fn shared_span(a: &[u32], b: &[u32], min_secs: f64, max_secs: f64) -> Option<Shared> {
    let min_items = (min_secs / ITEM_SECS).ceil() as usize;
    if a.len() < min_items || b.len() < min_items {
        return None;
    }
    let max_gap = (MAX_GAP_SECS / ITEM_SECS).round() as usize;
    let mut best: Option<(usize, isize, usize, usize)> = None;
    for shift in candidate_shifts(a, b, min_items) {
        for (f, l, _) in runs(a, b, shift, max_gap) {
            let (f, l, n) = tighten(a, b, shift, (f, l));
            let len = l - f + 1;
            let secs = (l - f) as f64 * ITEM_SECS + MATCH_REACH;
            if secs < min_secs
                || secs > max_secs
                || (n as f64) < len as f64 * MIN_DENSITY
                || !lively(&a[f..=l])
            {
                continue;
            }
            if best.is_none_or(|(bn, ..)| n > bn) {
                best = Some((n, shift, f, l));
            }
        }
    }
    let (_, shift, f, l) = best?;
    let span = |first: usize, last: usize| {
        (
            first as f64 * ITEM_SECS,
            last as f64 * ITEM_SECS + MATCH_REACH,
        )
    };
    let (fb, lb) = ((f as isize - shift) as usize, (l as isize - shift) as usize);
    Some(Shared {
        a: span(f, l),
        b: span(fb, lb),
    })
}

/// The span most of `spans` agree on (overlapping by half the shorter at least), as the
/// median start and end of those that agree; None when fewer than `need` agree.
pub fn consensus(spans: &[Span], need: usize) -> Option<Span> {
    let agree = |x: &Span, y: &Span| {
        let overlap = x.1.min(y.1) - x.0.max(y.0);
        overlap > 0.0 && overlap >= 0.5 * (x.1 - x.0).min(y.1 - y.0)
    };
    let mut best: Option<Vec<Span>> = None;
    for s in spans {
        let group: Vec<Span> = spans.iter().copied().filter(|o| agree(s, o)).collect();
        let better = match &best {
            None => true,
            Some(b) => group.len() > b.len(),
        };
        if better {
            best = Some(group);
        }
    }
    let group = best.filter(|g| g.len() >= need.max(1))?;
    let median = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        let n = v.len();
        if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        }
    };
    Some((
        median(group.iter().map(|s| s.0).collect()),
        median(group.iter().map(|s| s.1).collect()),
    ))
}

/// What was heard of one episode: the start, the end (from `tail_start` s), its length.
#[derive(Clone, Debug, PartialEq)]
pub struct Print {
    pub head: Vec<u32>,
    pub tail: Vec<u32>,
    pub tail_start: f64,
    pub dur: f64,
}

/// What a season's episodes share: for each, its intro and credits (seconds into it).
pub fn season_markers(prints: &[Option<&Print>]) -> Vec<(Option<Span>, Option<Span>)> {
    let n = prints.len();
    let mut intros: Vec<Vec<Span>> = vec![Vec::new(); n];
    let mut credits: Vec<Vec<Span>> = vec![Vec::new(); n];
    let mut peers = vec![0usize; n];
    for i in 0..n {
        for j in i + 1..n.min(i + 1 + NEIGHBOURS) {
            let (Some(a), Some(b)) = (prints[i], prints[j]) else {
                continue;
            };
            peers[i] += 1;
            peers[j] += 1;
            if let Some(s) = shared_span(&a.head, &b.head, INTRO_MIN, INTRO_MAX) {
                intros[i].push(s.a);
                intros[j].push(s.b);
            }
            if let Some(s) = shared_span(&a.tail, &b.tail, CREDITS_MIN, TAIL_SECS) {
                credits[i].push((s.a.0 + a.tail_start, s.a.1 + a.tail_start));
                credits[j].push((s.b.0 + b.tail_start, s.b.1 + b.tail_start));
            }
        }
    }
    (0..n)
        .map(|i| {
            // With several to compare with, one alone agreeing may be a song both play.
            let need = if peers[i] >= 3 { 2 } else { 1 };
            let intro = consensus(&intros[i], need);
            let credits = consensus(&credits[i], need).and_then(|(a, b)| {
                let dur = prints[i]?.dur;
                // Credits run out the episode; a shared stretch past its middle only.
                (a >= dur * 0.5).then_some((a, if dur - b < 15.0 { dur } else { b }))
            });
            (intro, credits)
        })
        .collect()
}

/// Where credits start, from black pictures and silence (seconds into the file) in the end
/// of it from `from`; `dur` is its length. Rolling credits are pictures mostly black from a
/// point on; failing that, the last fade to black with silence that leaves room for some.
pub fn credits_from_cues(black: &[Span], silence: &[Span], from: f64, dur: f64) -> Option<Span> {
    let black_in = |a: f64, b: f64| -> f64 {
        black
            .iter()
            .map(|s| (s.1.min(b) - s.0.max(a)).max(0.0))
            .sum()
    };
    let rolling = black.iter().find(|s| {
        s.0 >= from && s.1 - s.0 >= 10.0 && dur - s.0 >= CREDITS_MIN && {
            black_in(s.0, dur) >= 0.6 * (dur - s.0)
        }
    });
    if let Some(s) = rolling {
        return Some((s.0, dur));
    }
    black
        .iter()
        .filter(|b| b.0 >= from && b.1 - b.0 >= 0.4 && dur - b.1 >= 30.0)
        .filter(|b| {
            silence
                .iter()
                .any(|s| s.1 - s.0 >= 0.8 && s.0 < b.1 + 0.25 && s.1 > b.0 - 0.25)
        })
        .map(|b| b.1)
        .fold(None, |m: Option<f64>, t| Some(m.map_or(t, |m| m.max(t))))
        .map(|t| (t, dur))
}

/// How much of the end is watched for credits: films have longer ones.
pub fn cue_window(kind: Kind, dur: f64) -> f64 {
    match kind {
        Kind::Movie => (dur * 0.12).clamp(180.0, 900.0),
        _ => (dur * 0.2).clamp(120.0, TAIL_SECS),
    }
}

// ---------- What was found, kept ----------

/// One file's markers, as `markers.json` keeps them.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub size: i64,
    pub mtime: i64,
    /// How many other episodes it was compared with.
    pub peers: usize,
    pub intro: Option<Span>,
    pub credits: Option<Span>,
}

impl Entry {
    /// Whether this still describes a file of `size` and `mtime`, compared with `peers`.
    pub fn fresh(&self, size: i64, mtime: i64, peers: usize) -> bool {
        self.size == size
            && self.mtime == mtime
            && (self.peers >= peers || (self.intro.is_some() && self.credits.is_some()))
    }
}

fn span_value(s: Option<Span>) -> Value {
    match s {
        Some((a, b)) => Value::Arr(vec![round3(a).into(), round3(b).into()]),
        None => Value::Null,
    }
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn span_of(v: Option<&Value>) -> Option<Span> {
    let a = v?.arr();
    let (s, e) = (a.first()?.num()?, a.get(1)?.num()?);
    (e > s && s >= 0.0).then_some((s, e))
}

/// Reads `<state>/markers.json`: path → entry (entries of another version are left out).
pub fn load(state: &Path) -> HashMap<String, Entry> {
    let Some(Value::Obj(m)) = std::fs::read_to_string(state.join("markers.json"))
        .ok()
        .and_then(|s| json::parse(&s).ok())
    else {
        return HashMap::new();
    };
    m.into_iter()
        .filter(|(_, e)| e.n("v") as i64 == VERSION)
        .map(|(k, e)| {
            let entry = Entry {
                size: e.n("size") as i64,
                mtime: e.n("mtime") as i64,
                peers: e.n("peers") as usize,
                intro: span_of(e.get("intro")),
                credits: span_of(e.get("credits")),
            };
            (k, entry)
        })
        .collect()
}

/// Writes `entries` to `<state>/markers.json`, leaving out files that are gone.
pub fn save(state: &Path, entries: &HashMap<String, Entry>) -> std::io::Result<()> {
    let mut pairs: Vec<(String, Value)> = entries
        .iter()
        .filter(|(k, _)| Path::new(k).exists())
        .map(|(k, e)| {
            let mut o = Value::obj();
            o.push("size", e.size);
            o.push("mtime", e.mtime);
            o.push("peers", e.peers);
            o.push("intro", span_value(e.intro));
            o.push("credits", span_value(e.credits));
            o.push("v", VERSION);
            (k.clone(), o)
        })
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    write_atomic_private(
        &state.join("markers.json"),
        Value::Obj(pairs).to_json().as_bytes(),
    )
}

const FP_MAGIC: &[u8; 4] = b"MCF1";

/// A fingerprint file: `MCF1`, size and mtime (i64), length and tail start (f64), head and
/// tail counts (u32), then the sub-fingerprints; all little-endian.
pub fn encode_print(size: i64, mtime: i64, p: &Print) -> Vec<u8> {
    let mut out = Vec::with_capacity(40 + 4 * (p.head.len() + p.tail.len()));
    out.extend_from_slice(FP_MAGIC);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&mtime.to_le_bytes());
    out.extend_from_slice(&p.dur.to_le_bytes());
    out.extend_from_slice(&p.tail_start.to_le_bytes());
    out.extend_from_slice(&(p.head.len() as u32).to_le_bytes());
    out.extend_from_slice(&(p.tail.len() as u32).to_le_bytes());
    for v in p.head.iter().chain(&p.tail) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Reads a fingerprint file back when it is of a file of `size` and `mtime`.
pub fn decode_print(bin: &[u8], size: i64, mtime: i64) -> Option<Print> {
    if bin.get(..4)? != FP_MAGIC {
        return None;
    }
    let b8 = |at: usize| -> Option<[u8; 8]> { bin.get(at..at + 8)?.try_into().ok() };
    let b4 = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(bin.get(at..at + 4)?.try_into().ok()?))
    };
    if i64::from_le_bytes(b8(4)?) != size || i64::from_le_bytes(b8(12)?) != mtime {
        return None;
    }
    let dur = f64::from_le_bytes(b8(20)?);
    let tail_start = f64::from_le_bytes(b8(28)?);
    let (nh, nt) = (b4(36)? as usize, b4(40)? as usize);
    if bin.len() != 44 + 4 * (nh + nt) {
        return None;
    }
    let all: Vec<u32> = (0..nh + nt)
        .map(|k| b4(44 + 4 * k))
        .collect::<Option<_>>()?;
    Some(Print {
        head: all[..nh].to_vec(),
        tail: all[nh..].to_vec(),
        tail_start,
        dur,
    })
}

// ---------- Listening (ffmpeg) ----------

enum Step<T> {
    Ok(T),
    Failed,
    Preempted,
}

/// Whether this ffmpeg was built with chromaprint (looked at once).
pub fn chromaprint_available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        Command::new(audio_decode::ffmpeg())
            .args(["-hide_banner", "-h", "muxer=chromaprint"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("chromaprint muxer"))
    })
}

/// The raw chromaprint of `secs` of `file`'s first sound from `from` s.
pub fn fingerprint(file: &Path, from: f64, secs: f64) -> Option<Vec<u32>> {
    match fingerprint_unless(file, from, secs, &|| false) {
        Step::Ok(v) => Some(v),
        Step::Failed | Step::Preempted => None,
    }
}

fn fingerprint_unless(
    file: &Path,
    from: f64,
    secs: f64,
    busy: &dyn Fn() -> bool,
) -> Step<Vec<u32>> {
    let mut cmd = polite_ffmpeg();
    cmd.args(["-loglevel", "error"])
        .args([
            "-ss",
            &format!("{from:.3}"),
            "-t",
            &format!("{secs:.3}"),
            "-i",
        ])
        .arg(file)
        .args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-ac", "1"])
        .args(["-f", "chromaprint", "-fp_format", "raw", "-"]);
    let out = match run_preemptible(&mut cmd, true, false, busy) {
        Ok(RunOutcome::Done(out)) => out,
        Ok(RunOutcome::Preempted) => return Step::Preempted,
        Err(_) => return Step::Failed,
    };
    if !out.status.success() || out.stdout.len() < 4 {
        return Step::Failed;
    }
    Step::Ok(
        out.stdout
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect(),
    )
}

/// The length of `file` in seconds.
pub fn duration_of(file: &Path) -> Option<f64> {
    let src: shared::bytes::Source =
        std::sync::Arc::new(shared::bytes::FileSource::open(file.to_str()?).ok()?);
    let demux = shared::container::open_with_chunk(src, 256 * 1024).ok()?;
    let d = demux.info().duration?.secs_f64();
    (d > 0.0).then_some(d)
}

/// Black pictures and silence in `file` from `from` s on (seconds into the file).
/// Runs accurate low-resolution tail analysis (never `-skip_frame:v nokey` + `fps=`
/// duplication, which inflates a single dark keyframe into a multi-second black span).
pub fn cues(file: &Path, from: f64) -> Option<(Vec<Span>, Vec<Span>)> {
    match cues_unless(file, from, &|| false) {
        Step::Ok(v) => Some(v),
        Step::Failed | Step::Preempted => None,
    }
}

fn cues_unless(file: &Path, from: f64, busy: &dyn Fn() -> bool) -> Step<(Vec<Span>, Vec<Span>)> {
    let mut cmd = polite_ffmpeg();
    cmd.args(["-loglevel", "info", "-ss", &format!("{from:.3}"), "-i"])
        .arg(file)
        .args(["-map", "0:V:0?", "-map", "0:a:0?", "-sn", "-dn"])
        .args([
            "-vf",
            "scale=160:-2:flags=fast_bilinear,blackdetect=d=0.4:pic_th=0.90:pix_th=0.10",
            "-af",
            "silencedetect=n=-45dB:d=0.8",
            "-f",
            "null",
            "-",
        ]);
    let out = match run_preemptible(&mut cmd, false, true, busy) {
        Ok(RunOutcome::Done(out)) => out,
        Ok(RunOutcome::Preempted) => return Step::Preempted,
        Err(_) => return Step::Failed,
    };
    if !out.status.success() {
        return Step::Failed;
    }
    let (black, silence) = parse_cues(&String::from_utf8_lossy(&out.stderr));
    let shift = |v: Vec<Span>| v.into_iter().map(|(a, b)| (a + from, b + from)).collect();
    Step::Ok((shift(black), shift(silence)))
}

/// `blackdetect` and `silencedetect` spans from ffmpeg's log.
pub fn parse_cues(log: &str) -> (Vec<Span>, Vec<Span>) {
    let num = |l: &str, key: &str| -> Option<f64> {
        let rest = &l[l.find(key)? + key.len()..];
        rest.trim_start()
            .split(|c: char| c.is_whitespace() || c == '|')
            .next()?
            .parse()
            .ok()
    };
    let mut black = Vec::new();
    let mut silence = Vec::new();
    let mut open: Option<f64> = None;
    for l in log.lines() {
        if let (Some(a), Some(b)) = (num(l, "black_start:"), num(l, "black_end:")) {
            black.push((a, b));
        } else if let Some(a) = num(l, "silence_start:") {
            open = Some(a);
        } else if let Some(b) = num(l, "silence_end:") {
            silence.push((open.take().unwrap_or(0.0), b));
        }
    }
    (black, silence)
}

// ---------- The background worker ----------

pub struct Markers {
    state: Option<PathBuf>,
    gen_lock: Mutex<()>,
    wake: (Mutex<bool>, Condvar),
}

/// What one pass did: files given markers (or found to have none), and whether files are
/// left for the next pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pass {
    pub done: usize,
    pub more: bool,
}

fn key_of(it: &Item) -> Option<String> {
    Some(it.file.as_ref()?.to_str()?.to_string())
}

/// Drops any cached entry that does not belong to an episode in `cat` (such as stale v1
/// movie markers). Returns `true` if at least one entry was removed.
pub fn prune_non_episodes(entries: &mut HashMap<String, Entry>, cat: &Catalog) -> bool {
    let valid: std::collections::HashSet<String> = cat
        .items()
        .iter()
        .filter(|it| it.kind == Kind::Episode)
        .filter_map(key_of)
        .collect();
    let before = entries.len();
    entries.retain(|k, _| valid.contains(k));
    entries.len() < before
}

impl Markers {
    pub fn new(state: Option<&Path>) -> Markers {
        Markers {
            state: state.map(Path::to_path_buf),
            gen_lock: Mutex::new(()),
            wake: (Mutex::new(false), Condvar::new()),
        }
    }

    fn dir(&self) -> Option<PathBuf> {
        Some(self.state.as_ref()?.join("markers"))
    }

    /// Forgets an item's fingerprint (it was deleted from the library).
    pub fn remove(&self, id: &str) {
        if let Some(d) = self.dir() {
            let _ = std::fs::remove_file(d.join(format!("{id}.fp")));
        }
    }

    /// Asks the worker to look at the library now (new files arrived).
    pub fn nudge(&self) {
        *self.wake.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.wake.1.notify_all();
    }

    /// Waits up to `t`, returning true if nudged.
    pub fn wait(&self, t: Duration) -> bool {
        let g = self.wake.0.lock().unwrap_or_else(|p| p.into_inner());
        let (mut g, _) = self
            .wake
            .1
            .wait_timeout_while(g, t, |nudged| !*nudged)
            .unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *g)
    }

    /// Looks for intros and credits in TV episodes not looked at yet, for up to `budget`,
    /// yielding immediately whenever `busy()` reports active playback. Movies are skipped
    /// (only TV episodes use Skip Intro / Next Episode) and items whose chapters already
    /// supply what is needed are never re-scanned.
    pub fn detect_missing(&self, cat: &Catalog, busy: &dyn Fn() -> bool, budget: Duration) -> Pass {
        let mut pass = Pass::default();
        let (Some(state), Some(dir)) = (self.state.clone(), self.dir()) else {
            return pass;
        };
        if !audio_decode::available() {
            return pass;
        }
        let _g = self.gen_lock.lock().unwrap_or_else(|p| p.into_inner());
        let started = Instant::now();
        let fp_ok = chromaprint_available();
        let mut entries = load(&state);
        let mut dirty = prune_non_episodes(&mut entries, cat);

        let groups: Vec<Vec<&Item>> = cat
            .items()
            .iter()
            .filter(|s| s.kind == Kind::Season)
            .map(|s| {
                s.eps
                    .iter()
                    .map(|&i| cat.item(i))
                    .filter(|e| e.file.is_some())
                    .collect()
            })
            .collect();
        for eps in groups {
            let peers = peers_in(eps.len());
            let todo: Vec<bool> = eps
                .iter()
                .map(|e| {
                    if e.intro.is_some() && e.credits.is_some() {
                        return false;
                    }
                    let k = key_of(e).unwrap_or_default();
                    !entries
                        .get(&k)
                        .is_some_and(|en| en.fresh(e.size, e.added, peers))
                })
                .collect();
            if !todo.contains(&true) {
                continue;
            }
            if busy() || started.elapsed() >= budget {
                pass.more = true;
                break;
            }
            // Only fingerprint episodes that need detection or sit within NEIGHBOURS of one.
            let need_fp: Vec<bool> = (0..eps.len())
                .map(|i| {
                    fp_ok
                        && peers > 0
                        && (0..eps.len()).any(|j| todo[j] && i.abs_diff(j) <= NEIGHBOURS)
                })
                .collect();
            let mut prints: Vec<Option<Print>> = vec![None; eps.len()];
            let mut preempted = false;
            for (i, e) in eps.iter().enumerate() {
                if !need_fp[i] {
                    continue;
                }
                match print_of_unless(e, &dir, busy) {
                    Step::Ok(p) => prints[i] = Some(p),
                    Step::Failed => {}
                    Step::Preempted => {
                        preempted = true;
                        break;
                    }
                }
            }
            if preempted {
                pass.more = true;
                break;
            }
            let refs: Vec<Option<&Print>> = prints.iter().map(Option::as_ref).collect();
            let shared = if peers > 0 {
                season_markers(&refs)
            } else {
                vec![(None, None); eps.len()]
            };
            for (k, e) in eps.iter().enumerate() {
                if !todo[k] {
                    continue;
                }
                if busy() {
                    preempted = true;
                    break;
                }
                let Some(key) = key_of(e) else { continue };
                let (intro, mut credits) = shared[k];
                let old = entries
                    .get(&key)
                    .filter(|o| o.size == e.size && o.mtime == e.added);
                if credits.is_none() {
                    credits = old.and_then(|o| o.credits);
                }
                if credits.is_none() && e.credits.is_none() {
                    let dur = prints[k].as_ref().map(|p| p.dur).or_else(|| duration(e));
                    if let Some(dur) = dur {
                        let from = (dur - cue_window(e.kind, dur)).max(0.0);
                        if let Some(f) = e.file.as_deref() {
                            match cues_unless(f, from, busy) {
                                Step::Ok((b, s)) => {
                                    credits = credits_from_cues(&b, &s, from, dur);
                                }
                                Step::Failed => {}
                                Step::Preempted => {
                                    preempted = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                let intro = intro.or_else(|| old.and_then(|o| o.intro));
                entries.insert(
                    key,
                    Entry {
                        size: e.size,
                        mtime: e.added,
                        peers,
                        intro,
                        credits,
                    },
                );
                pass.done += 1;
            }
            let _ = save(&state, &entries);
            dirty = false;
            if preempted {
                pass.more = true;
                break;
            }
        }
        if dirty && !busy() {
            let _ = save(&state, &entries);
        }
        pass
    }
}

/// How many episodes one is compared with in a season of `n`.
pub fn peers_in(n: usize) -> usize {
    n.saturating_sub(1).min(2 * NEIGHBOURS)
}

fn duration(it: &Item) -> Option<f64> {
    it.info
        .as_ref()
        .map(|i| i.n("dur"))
        .filter(|&d| d > 0.0)
        .or_else(|| duration_of(it.file.as_deref()?))
}

/// An episode's fingerprint, from `<dir>/<id>.fp` or heard now (and kept there).
fn print_of_unless(it: &Item, dir: &Path, busy: &dyn Fn() -> bool) -> Step<Print> {
    let path = dir.join(format!("{}.fp", it.id));
    if let Some(p) = std::fs::read(&path)
        .ok()
        .and_then(|b| decode_print(&b, it.size, it.added))
    {
        return Step::Ok(p);
    }
    if busy() {
        return Step::Preempted;
    }
    let Some(file) = it.file.as_deref() else {
        return Step::Failed;
    };
    let Some(dur) = duration(it) else {
        return Step::Failed;
    };
    // Intros are in the first half and credits in the second, however short the file.
    let head = match fingerprint_unless(file, 0.0, HEAD_SECS.min(dur * 0.5), busy) {
        Step::Ok(v) => v,
        Step::Failed => return Step::Failed,
        Step::Preempted => return Step::Preempted,
    };
    let tail_start = (dur - TAIL_SECS).max(dur * 0.5);
    let tail = match fingerprint_unless(file, tail_start, dur - tail_start, busy) {
        Step::Ok(v) => v,
        Step::Failed => Vec::new(),
        Step::Preempted => return Step::Preempted,
    };
    let p = Print {
        head,
        tail,
        tail_start,
        dur,
    };
    let _ = write_atomic_private(&path, &encode_print(it.size, it.added, &p));
    Step::Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic stream of unrelated sub-fingerprints.
    fn noise(seed: u64, n: usize) -> Vec<u32> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 16) as u32
            })
            .collect()
    }

    fn secs(n: usize) -> f64 {
        n as f64 * ITEM_SECS
    }

    /// `pre` items of noise, then `theme`, then noise up to `len`.
    fn episode(seed: u64, pre: usize, theme: &[u32], len: usize) -> Vec<u32> {
        let mut v = noise(seed, pre);
        v.extend_from_slice(theme);
        v.extend(noise(seed + 1000, len.saturating_sub(v.len())));
        v
    }

    /// Flips `bits` low bits of every `every`th item (a re-encode's small differences).
    fn smudge(v: &mut [u32], every: usize, bits: u32) {
        for x in v.iter_mut().step_by(every) {
            *x ^= (1u32 << bits) - 1;
        }
    }

    fn close(x: f64, y: f64, tol: f64) -> bool {
        (x - y).abs() <= tol
    }

    #[test]
    fn finds_an_intro_shifted_between_two_episodes() {
        let theme = noise(7, 400); // ~50 s
        let a = episode(1, 100, &theme, 3000);
        let b = episode(2, 650, &theme, 3000);
        let s = shared_span(&a, &b, INTRO_MIN, INTRO_MAX).expect("shared");
        assert!(close(s.a.0, secs(100), 0.01), "{s:?}");
        assert!(close(s.b.0, secs(650), 0.01), "{s:?}");
        let len = secs(399) + MATCH_REACH;
        assert!(close(s.a.1 - s.a.0, len, 0.01) && close(s.b.1 - s.b.0, len, 0.01));
    }

    #[test]
    fn near_matches_and_small_holes_still_count() {
        let theme = noise(9, 300);
        let mut a = episode(3, 50, &theme, 2000);
        let mut b = episode(4, 0, &theme, 2000);
        // Every third item differs in 4 bits, and a 2 s sound effect covers part of b.
        smudge(&mut a[50..350], 3, 4);
        smudge(&mut b[..300], 2, 3);
        for (k, x) in b[120..136].iter_mut().enumerate() {
            *x = noise(99, 16)[k];
        }
        let s = shared_span(&a, &b, INTRO_MIN, INTRO_MAX).expect("shared");
        assert!(
            close(s.a.0, secs(50), 0.2) && close(s.b.0, 0.0, 0.2),
            "{s:?}"
        );
        assert!(close(s.a.1, secs(349) + MATCH_REACH, 0.2), "{s:?}");
    }

    #[test]
    fn matches_without_any_identical_values_found_by_scanning_shifts() {
        let theme = noise(11, 300);
        let a = episode(5, 80, &theme, 1500);
        let mut b = episode(6, 200, &theme, 1500);
        // Not one value repeats exactly, so only near matches line them up.
        for x in b.iter_mut() {
            *x ^= 1;
        }
        let s = shared_span(&a, &b, INTRO_MIN, INTRO_MAX).expect("shared");
        assert!(close(s.a.0, secs(80), 0.01) && close(s.b.0, secs(200), 0.01));
    }

    #[test]
    fn different_lengths_and_short_fingerprints_are_fine() {
        let theme = noise(13, 250);
        let a = episode(7, 10, &theme, 4800);
        let b = episode(8, 300, &theme, 600);
        assert!(shared_span(&a, &b, INTRO_MIN, INTRO_MAX).is_some());
        assert!(shared_span(&a, &b[..50], INTRO_MIN, INTRO_MAX).is_none());
        assert!(shared_span(&[], &b, INTRO_MIN, INTRO_MAX).is_none());
    }

    #[test]
    fn unrelated_episodes_share_nothing() {
        for seed in 0..3 {
            let a = noise(seed, 2400);
            let b = noise(seed + 50, 2400);
            assert_eq!(shared_span(&a, &b, INTRO_MIN, INTRO_MAX), None);
        }
    }

    #[test]
    fn too_short_or_too_long_a_match_is_no_intro() {
        // 10 s shared: a sting, not an intro.
        let sting = noise(21, 80);
        let a = episode(1, 100, &sting, 2000);
        let b = episode(2, 400, &sting, 2000);
        assert_eq!(shared_span(&a, &b, INTRO_MIN, INTRO_MAX), None);
        // The same episode twice: everything matches, far longer than an intro.
        let same = noise(22, 4000);
        assert_eq!(shared_span(&same, &same, INTRO_MIN, INTRO_MAX), None);
    }

    #[test]
    fn silence_or_a_held_note_never_matches() {
        let mut a = noise(1, 1000);
        let mut b = noise(2, 1000);
        a.extend(std::iter::repeat_n(0xAAAA_0000, 400));
        b.splice(100..100, std::iter::repeat_n(0xAAAA_0000, 400));
        assert_eq!(shared_span(&a, &b, INTRO_MIN, INTRO_MAX), None);
        // Two notes taking turns are no livelier.
        let alt: Vec<u32> = (0..400)
            .map(|i| if i % 2 == 0 { 0x1234_5678 } else { 0x8765_4321 })
            .collect();
        let a2 = episode(3, 10, &alt, 1500);
        let b2 = episode(4, 300, &alt, 1500);
        assert_eq!(shared_span(&a2, &b2, INTRO_MIN, INTRO_MAX), None);
    }

    #[test]
    fn consensus_takes_what_most_agree_on() {
        let spans = [(30.0, 80.0), (31.0, 81.0), (29.5, 80.5), (400.0, 430.0)];
        let (a, b) = consensus(&spans, 2).unwrap();
        assert!(close(a, 30.0, 0.6) && close(b, 80.5, 0.6), "{a} {b}");
        assert_eq!(consensus(&[(400.0, 430.0)], 2), None);
        assert_eq!(consensus(&[(400.0, 430.0)], 1), Some((400.0, 430.0)));
        assert_eq!(consensus(&[], 1), None);
    }

    fn print(head: Vec<u32>, tail: Vec<u32>, dur: f64) -> Print {
        let tail_start = dur - secs(tail.len());
        Print {
            head,
            tail,
            tail_start,
            dur,
        }
    }

    #[test]
    fn a_season_agrees_on_each_episodes_intro_and_credits() {
        let theme = noise(31, 480); // ~60 s
        let outro = noise(32, 400); // ~50 s
        let offsets = [0usize, 240, 600, 90, 1200];
        let eps: Vec<Print> = offsets
            .iter()
            .enumerate()
            .map(|(k, &off)| {
                let head = episode(100 + k as u64, off, &theme, 4800);
                // Each episode's credits start 2000 items into its 2900-item tail.
                let tail = episode(200 + k as u64, 2000, &outro, 2900);
                print(head, tail, 2400.0 + k as f64 * 30.0)
            })
            .collect();
        // One episode has no intro at all.
        let mut odd = eps.clone();
        odd[3].head = noise(999, 4800);
        let refs: Vec<Option<&Print>> = odd.iter().map(Some).collect();
        let found = season_markers(&refs);
        for (k, (intro, credits)) in found.iter().enumerate() {
            if k == 3 {
                assert_eq!(*intro, None);
            } else {
                let (a, b) = intro.expect("intro");
                assert!(close(a, secs(offsets[k]), 0.01), "ep {k}: {a}");
                assert!(close(b - a, secs(479) + MATCH_REACH, 0.01));
            }
            let (a, b) = credits.expect("credits");
            let p = &odd[k];
            assert!(close(a, p.tail_start + secs(2000), 0.01), "ep {k}: {a}");
            assert!(close(b, p.tail_start + secs(2399) + MATCH_REACH, 0.01));
        }
    }

    #[test]
    fn a_missing_print_or_a_lone_episode_gives_nothing() {
        let theme = noise(41, 300);
        let a = print(episode(1, 0, &theme, 2000), vec![], 1800.0);
        assert_eq!(season_markers(&[Some(&a)]), vec![(None, None)]);
        assert_eq!(season_markers(&[Some(&a), None]), vec![(None, None); 2]);
    }

    #[test]
    fn credits_from_rolling_black_or_a_fade_with_silence() {
        // Rolling credits: mostly black from 2500 s to the end at 2640 s.
        let black = [(1200.0, 1201.0), (2500.0, 2560.0), (2561.0, 2630.0)];
        assert_eq!(
            credits_from_cues(&black, &[], 2300.0, 2640.0),
            Some((2500.0, 2640.0))
        );
        // Fades: the last with silence that leaves 30 s wins; one without silence doesn't count.
        let black = [
            (2400.0, 2401.0),
            (2500.0, 2501.5),
            (2560.0, 2561.0),
            (2630.0, 2639.0),
        ];
        let silence = [(2399.8, 2401.5), (2500.2, 2502.0), (2629.0, 2640.0)];
        assert_eq!(
            credits_from_cues(&black, &silence, 2300.0, 2640.0),
            Some((2501.5, 2640.0))
        );
        // Before the window, or nothing at all: no credits.
        assert_eq!(
            credits_from_cues(&[(100.0, 101.0)], &[(100.0, 102.0)], 2300.0, 2640.0),
            None
        );
        assert_eq!(credits_from_cues(&[], &[], 2300.0, 2640.0), None);
    }

    #[test]
    fn reads_ffmpegs_black_and_silence_lines() {
        let log = "\
[blackdetect @ 0x1] black_start:12.5 black_end:14 black_duration:1.5
[silencedetect @ 0x2] silence_start: 12.25
[silencedetect @ 0x2] silence_end: 14.5 | silence_duration: 2.25
frame= 10 fps=0.0 q=-0.0 size=N/A time=00:00:01.00
[silencedetect @ 0x2] silence_start: 30
";
        let (b, s) = parse_cues(log);
        assert_eq!(b, vec![(12.5, 14.0)]);
        assert_eq!(s, vec![(12.25, 14.5)]);
    }

    #[test]
    fn prints_round_trip_and_go_stale_with_the_file() {
        let p = Print {
            head: noise(1, 100),
            tail: noise(2, 50),
            tail_start: 1234.5,
            dur: 1594.5,
        };
        let bin = encode_print(1000, 77, &p);
        assert_eq!(decode_print(&bin, 1000, 77), Some(p));
        assert_eq!(decode_print(&bin, 1001, 77), None);
        assert_eq!(decode_print(&bin, 1000, 78), None);
        assert_eq!(decode_print(&bin[..bin.len() - 1], 1000, 77), None);
        assert_eq!(decode_print(b"nope", 1000, 77), None);
    }

    #[test]
    fn entries_persist_and_go_stale() {
        let dir = std::env::temp_dir().join(format!("markers-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ep.mkv");
        std::fs::write(&file, b"x").unwrap();
        let gone = dir.join("gone.mkv").to_str().unwrap().to_string();
        let key = file.to_str().unwrap().to_string();
        let e = Entry {
            size: 10,
            mtime: 20,
            peers: 2,
            intro: Some((12.5, 70.25)),
            credits: None,
        };
        let mut m = HashMap::new();
        m.insert(key.clone(), e.clone());
        m.insert(gone.clone(), e.clone());
        save(&dir, &m).unwrap();
        let back = load(&dir);
        assert_eq!(back.get(&key), Some(&e));
        assert!(
            !back.contains_key(&gone),
            "files that are gone are left out"
        );
        // Fresh for the same file; stale when it changed or more episodes arrived.
        assert!(e.fresh(10, 20, 2));
        assert!(!e.fresh(11, 20, 2));
        assert!(!e.fresh(10, 21, 2));
        assert!(!e.fresh(10, 20, 3));
        let both = Entry {
            credits: Some((1.0, 2.0)),
            ..e.clone()
        };
        assert!(both.fresh(10, 20, 6), "nothing left to find");
        // Another version's entries are looked at again.
        let raw = std::fs::read_to_string(dir.join("markers.json")).unwrap();
        std::fs::write(dir.join("markers.json"), raw.replace("\"v\":1", "\"v\":0")).unwrap();
        assert!(load(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prunes_stale_movie_entries_and_keeps_episodes() {
        let dir = std::env::temp_dir().join(format!("markers-prune-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib");
        let state = dir.join("state");
        let movie = root.join("Movies/Old Film (2020)/Old Film (2020).mkv");
        let ep = root.join("TV Shows/Show/Season 01/Show - S01E01.mkv");
        std::fs::create_dir_all(movie.parent().unwrap()).unwrap();
        std::fs::create_dir_all(ep.parent().unwrap()).unwrap();
        std::fs::write(&movie, [0u8; 32]).unwrap();
        std::fs::write(&ep, [0u8; 32]).unwrap();

        let cat = Catalog::scan(&root, None);
        let movie_item = cat
            .get(&crate::library::catalog::path_id(
                "Movies/Old Film (2020)/Old Film (2020).mkv",
            ))
            .unwrap();
        let ep_item = cat
            .get(&crate::library::catalog::path_id(
                "TV Shows/Show/Season 01/Show - S01E01.mkv",
            ))
            .unwrap();
        let movie_key = movie.to_str().unwrap().to_string();
        let ep_key = ep.to_str().unwrap().to_string();

        let mut entries = HashMap::new();
        entries.insert(
            movie_key.clone(),
            Entry {
                size: movie_item.size,
                mtime: movie_item.added,
                peers: 0,
                intro: None,
                credits: Some((100.0, 200.0)),
            },
        );
        entries.insert(
            ep_key.clone(),
            Entry {
                size: ep_item.size,
                mtime: ep_item.added,
                peers: 0,
                intro: Some((10.0, 40.0)),
                credits: Some((1000.0, 1060.0)),
            },
        );
        save(&state, &entries).unwrap();

        // Catalog ignores stale v1 movie markers while still applying episode markers.
        let cat_with_state = Catalog::scan(&root, Some(&state));
        assert_eq!(
            cat_with_state.get(&movie_item.id).unwrap().credits,
            None,
            "movie markers must be ignored"
        );
        assert_eq!(
            cat_with_state.get(&ep_item.id).unwrap().credits,
            Some((1000.0, 1060.0))
        );

        // Pruning drops the movie key and keeps the episode key.
        assert!(prune_non_episodes(&mut entries, &cat_with_state));
        assert!(!entries.contains_key(&movie_key));
        assert!(entries.contains_key(&ep_key));
        assert!(!prune_non_episodes(&mut entries, &cat_with_state));

        // Running detect_missing persists the pruned markers.json even when all episodes are fresh.
        let m = Markers::new(Some(&state));
        let _ = m.detect_missing(&cat_with_state, &|| false, Duration::from_secs(60));
        let back = load(&state);
        assert!(!back.contains_key(&movie_key));
        assert!(back.contains_key(&ep_key));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_dark_keyframe_is_not_inflated_into_black_span() {
        if !audio_decode::available() {
            eprintln!("no ffmpeg: skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("markers-black-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("flash.mkv");
        // 10 fps, 6 s clip with GOP=60 (1 keyframe at t=0): frame 0 is black (0.1 s),
        // frames 1..59 are gray (5.9 s). With `-skip_frame:v nokey` + `fps=4`, that single
        // dark keyframe would inflate into a fake 6 s black span; accurate decoding sees 0.1 s
        // (< d=0.4) and reports NO black spans.
        let ok = Command::new(audio_decode::ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x36:r=10:d=0.1",
                "-f",
                "lavfi",
                "-i",
                "color=c=gray:s=64x36:r=10:d=5.9",
                "-filter_complex",
                "[0:v][1:v]concat=n=2:v=1:a=0[v]",
                "-map",
                "[v]",
                "-c:v",
                "mpeg4",
                "-g",
                "60",
                "-bf",
                "0",
            ])
            .arg(&file)
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let (black, _silence) = cues(&file, 0.0).expect("cues");
        assert!(
            black.is_empty(),
            "single 0.1s dark keyframe should not inflate into blackdetect span: {black:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
