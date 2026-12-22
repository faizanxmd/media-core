//! Scrub thumbnail strip format (`MCT1` / `MCT2`), keyframe picking, and polite background
//! `ffmpeg` helpers.
//!
//! `MCT1`:
//! - 4 bytes: `"MCT1"`
//! - 4 bytes BE i32: interval in seconds (10)
//! - 4 bytes BE i32: frame count N
//! - (N + 1) × 8 bytes BE i64: byte offsets into the file for each JPEG (`offsets[i]..offsets[i+1]`)
//! - N concatenated JPEG images
//!
//! `MCT2` is the same with `"MCT2"` and, after the offsets, N × 8 bytes BE i64: the exact time
//! (µs, the player's timeline) of each picture. Strips are made by `making`.

use crate::playing::audio_decode;
use shared::Us;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::Duration;

/// Seconds between consecutive scrub thumbnails (matches `ThumbStore.every = 10`).
pub const INTERVAL_SECS: i32 = 10;
const MAGIC: &[u8; 4] = b"MCT1";
const MAGIC2: &[u8; 4] = b"MCT2";

/// Read-only lookup and cleanup for legacy `<state>/thumbs/<id>.bin` strips left from v1.
pub struct OldStrips {
    dir: Option<PathBuf>,
    counts: Mutex<HashMap<String, usize>>,
}

impl OldStrips {
    pub fn new(state: Option<&Path>) -> OldStrips {
        let dir = state.map(|s| s.join("thumbs"));
        OldStrips {
            dir,
            counts: Mutex::new(HashMap::new()),
        }
    }

    /// Removes a legacy thumbnail strip when an item is deleted from the library.
    pub fn remove(&self, id: &str) {
        self.counts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join(format!("{id}.bin")));
            let _ = std::fs::remove_file(dir.join(format!("{id}.v1")));
            let _ = std::fs::remove_file(dir.join(format!("{id}.part")));
        }
    }

    /// Path to `<state>/thumbs/<id>.bin` when it exists.
    pub fn file_of(&self, id: &str) -> Option<PathBuf> {
        let p = self.dir.as_ref()?.join(format!("{id}.bin"));
        p.is_file().then_some(p)
    }

    /// Number of scrub frames available in a legacy strip (0 if none).
    pub fn count(&self, id: &str) -> usize {
        if let Some(&n) = self
            .counts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
        {
            return n;
        }
        let n = self
            .file_of(id)
            .and_then(|p| read_header_count(&p))
            .unwrap_or(0);
        if n > 0 {
            self.counts
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(id.to_string(), n);
        }
        n
    }
}

/// Reads the frame count from an `MCT1` or `MCT2` file header (12 bytes).
pub fn read_header_count(path: &Path) -> Option<usize> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut hdr = [0u8; 12];
    f.read_exact(&mut hdr).ok()?;
    read_count(&hdr)
}

fn read_count(hdr: &[u8]) -> Option<usize> {
    if hdr.len() < 12 || (&hdr[..4] != MAGIC && &hdr[..4] != MAGIC2) {
        return None;
    }
    let n = i32::from_be_bytes(hdr[8..12].try_into().ok()?);
    (n > 0).then_some(n as usize)
}

/// Whether the strip at `path` is an `MCT1` one.
pub fn is_mct1(path: &Path) -> bool {
    let mut hdr = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut hdr))
        .is_ok()
        && &hdr == MAGIC
}

/// A strip read back: its interval, its pictures, and (`MCT2`) the time of each.
#[derive(Debug, PartialEq, Eq)]
pub struct Strip<'a> {
    pub interval_secs: i32,
    pub frames: Vec<&'a [u8]>,
    pub pts_us: Option<Vec<i64>>,
}

/// Reads an `MCT1` or `MCT2` strip; None when it isn't one or doesn't add up.
pub fn decode(bin: &[u8]) -> Option<Strip<'_>> {
    let n = read_count(bin)?;
    let v2 = &bin[..4] == MAGIC2;
    let interval_secs = i32::from_be_bytes(bin[4..8].try_into().ok()?);
    let be = |at: usize| -> Option<i64> {
        Some(i64::from_be_bytes(bin.get(at..at + 8)?.try_into().ok()?))
    };
    let offs: Vec<usize> = (0..=n)
        .map(|i| be(12 + i * 8).and_then(|o| usize::try_from(o).ok()))
        .collect::<Option<_>>()?;
    let table = 12 + (n + 1) * 8;
    let pts_us = if v2 {
        Some(
            (0..n)
                .map(|i| be(table + i * 8))
                .collect::<Option<Vec<_>>>()?,
        )
    } else {
        None
    };
    let frames = offs
        .windows(2)
        .map(|w| bin.get(w[0]..w[1]))
        .collect::<Option<Vec<_>>>()?;
    Some(Strip {
        interval_secs,
        frames,
        pts_us,
    })
}

/// The strip as `MCT1`, for apps that read only that (an `MCT1` strip comes back as it is).
pub fn as_mct1(bin: &[u8]) -> Option<Vec<u8>> {
    let s = decode(bin)?;
    if s.pts_us.is_none() {
        return Some(bin.to_vec());
    }
    let frames: Vec<Vec<u8>> = s.frames.iter().map(|f| f.to_vec()).collect();
    Some(encode_mct1(s.interval_secs, &frames))
}

/// Encodes `frames` (raw JPEG byte slices) into the `MCT1` binary container.
pub fn encode_mct1(interval_secs: i32, frames: &[Vec<u8>]) -> Vec<u8> {
    encode(MAGIC, interval_secs, frames, &[])
}

/// Encodes `frames` and the time of each (µs) into the `MCT2` binary container.
pub fn encode_mct2(interval_secs: i32, frames: &[Vec<u8>], pts_us: &[i64]) -> Vec<u8> {
    assert_eq!(frames.len(), pts_us.len());
    encode(MAGIC2, interval_secs, frames, pts_us)
}

fn encode(magic: &[u8; 4], interval_secs: i32, frames: &[Vec<u8>], pts_us: &[i64]) -> Vec<u8> {
    let n = frames.len();
    let header_len = 12 + (n + 1) * 8 + pts_us.len() * 8;
    let body_len: usize = frames.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(header_len + body_len);
    out.extend_from_slice(magic);
    out.extend_from_slice(&interval_secs.to_be_bytes());
    out.extend_from_slice(&(n as i32).to_be_bytes());
    let mut off = header_len as i64;
    out.extend_from_slice(&off.to_be_bytes());
    for f in frames {
        off += f.len() as i64;
        out.extend_from_slice(&off.to_be_bytes());
    }
    for p in pts_us {
        out.extend_from_slice(&p.to_be_bytes());
    }
    for f in frames {
        out.extend_from_slice(f);
    }
    out
}

/// The keyframe nearest each `interval` point from 0 through the film (the earlier one on a
/// tie), each once. `keyframes` is sorted.
pub fn pick_keyframes(keyframes: &[Us], duration: Option<Us>, interval: Us) -> Vec<Us> {
    let Some(&last) = keyframes.last() else {
        return Vec::new();
    };
    let end = duration.filter(|d| *d > Us::ZERO).unwrap_or(last);
    let mut out: Vec<Us> = Vec::new();
    let mut t = Us::ZERO;
    while t < end || out.is_empty() {
        let i = keyframes.partition_point(|&k| k < t);
        let after = keyframes.get(i).copied();
        let before = i.checked_sub(1).map(|j| keyframes[j]);
        let pick = match (before, after) {
            (Some(b), Some(a)) if (t - b) <= (a - t) => b,
            (_, Some(a)) => a,
            (Some(b), None) => b,
            (None, None) => break,
        };
        if out.last() != Some(&pick) {
            out.push(pick);
        }
        t += interval;
    }
    out
}

/// Result of running a preemptible background command.
#[derive(Debug)]
pub(crate) enum RunOutcome {
    /// Process ran to completion (inspect `status.success()`).
    Done(Output),
    /// Killed or skipped because `busy()` became `true` (active playback).
    Preempted,
}

/// Builds an `ffmpeg` command at the lowest CPU (`nice -n 19`) and idle disk I/O
/// (`ionice -c 3`) priority, capped to a single decoder thread so background jobs
/// never compete with live playback.
pub(crate) fn polite_ffmpeg() -> Command {
    let nice = Path::new("/usr/bin/nice");
    let ionice = Path::new("/usr/bin/ionice");
    let mut c = match (nice.exists(), ionice.exists()) {
        (true, true) => {
            let mut c = Command::new(nice);
            c.args(["-n", "19"])
                .arg(ionice)
                .args(["-c", "3"])
                .arg(audio_decode::ffmpeg());
            c
        }
        (true, false) => {
            let mut c = Command::new(nice);
            c.args(["-n", "19"]).arg(audio_decode::ffmpeg());
            c
        }
        (false, true) => {
            let mut c = Command::new(ionice);
            c.args(["-c", "3"]).arg(audio_decode::ffmpeg());
            c
        }
        (false, false) => Command::new(audio_decode::ffmpeg()),
    };
    c.args(["-hide_banner", "-nostdin", "-threads", "1"])
        .stdin(Stdio::null());
    c
}

/// Spawns `cmd`, drains its requested output pipes on reader threads so pipes never
/// deadlock, and polls every 250 ms while checking `busy()`. The instant `busy()`
/// becomes `true`, the child is killed and reaped and `RunOutcome::Preempted` is returned.
pub(crate) fn run_preemptible(
    cmd: &mut Command,
    capture_stdout: bool,
    capture_stderr: bool,
    busy: &dyn Fn() -> bool,
) -> std::io::Result<RunOutcome> {
    if busy() {
        return Ok(RunOutcome::Preempted);
    }
    cmd.stdout(if capture_stdout {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stderr(if capture_stderr {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn()?;
    let out_reader = child.stdout.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });
    let err_reader = child.stderr.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });
    let mut preempted = false;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if busy() {
            preempted = true;
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    let stdout = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    if preempted {
        return Ok(RunOutcome::Preempted);
    }
    Ok(RunOutcome::Done(Output {
        status,
        stdout,
        stderr,
    }))
}

/// Splits a concatenated `image2pipe` MJPEG byte stream into individual JPEG images,
/// respecting JPEG marker segment lengths so `0xFF 0xD9` inside APPn/COM headers never
/// truncates a frame.
pub fn split_jpegs(raw: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < raw.len() {
        if raw[i] != 0xFF || raw[i + 1] != 0xD8 {
            i += 1;
            continue;
        }
        let start = i;
        i += 2;
        let mut in_scan = false;
        while i + 1 < raw.len() {
            if !in_scan {
                if raw[i] != 0xFF {
                    i += 1;
                    continue;
                }
                while i + 1 < raw.len() && raw[i + 1] == 0xFF {
                    i += 1;
                }
                if i + 1 >= raw.len() {
                    break;
                }
                let marker = raw[i + 1];
                i += 2;
                if marker == 0xD9 {
                    out.push(raw[start..i].to_vec());
                    break;
                }
                if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
                    continue;
                }
                if i + 1 >= raw.len() {
                    break;
                }
                let len = u16::from_be_bytes([raw[i], raw[i + 1]]) as usize;
                if len < 2 || i + len > raw.len() {
                    break;
                }
                i += len;
                if marker == 0xDA {
                    in_scan = true;
                }
            } else {
                if raw[i] == 0xFF {
                    let next = raw[i + 1];
                    if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                        i += 2;
                        continue;
                    }
                    if next == 0xD9 {
                        let end = i + 2;
                        out.push(raw[start..end].to_vec());
                        i = end;
                        break;
                    }
                    if next == 0xFF {
                        i += 1;
                        continue;
                    }
                    in_scan = false;
                    continue;
                }
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mct2_round_trip_and_mct1_downgrade() {
        let j1 = vec![0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9];
        let j2 = vec![0xFF, 0xD8, 0xAA, 0xBB, 0xCC, 0xFF, 0xD9];
        assert_eq!(
            split_jpegs(&[&j1[..], &j2[..]].concat()),
            vec![j1.clone(), j2.clone()]
        );

        let pts = vec![0, 10_427_000];
        let bin = encode_mct2(10, &[j1.clone(), j2.clone()], &pts);
        let s = decode(&bin).unwrap();
        assert_eq!(
            (s.interval_secs, s.pts_us, s.frames),
            (10, Some(pts), vec![&j1[..], &j2[..]])
        );

        let v1 = as_mct1(&bin).unwrap();
        assert_eq!(v1, encode_mct1(10, &[j1, j2]));
        assert_eq!(decode(&v1).unwrap().pts_us, None);
        assert!(decode(&bin[..bin.len() - 3]).is_none());
    }

    #[test]
    fn keyframe_picking_and_preemption() {
        let s = |v: &[i64]| v.iter().map(|&ms| Us::from_ms(ms)).collect::<Vec<_>>();
        let kfs = s(&[0, 4_000, 8_005, 12_500, 21_000, 22_000, 40_000]);
        assert_eq!(
            pick_keyframes(&kfs, Some(Us::from_secs(45)), Us::from_secs(10)),
            s(&[0, 8_005, 21_000, 22_000, 40_000])
        );

        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let busy = Arc::new(AtomicBool::new(false));
        let flip = busy.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            flip.store(true, Ordering::SeqCst);
        });
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let out = run_preemptible(&mut cmd, true, true, &|| busy.load(Ordering::SeqCst)).unwrap();
        h.join().unwrap();
        assert!(matches!(out, RunOutcome::Preempted));
    }
}
