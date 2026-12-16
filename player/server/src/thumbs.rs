//! Netflix-style scrub thumbnail strips, read directly by `android/core/.../Thumbs.kt` and
//! the Mac app.
//!
//! `MCT1`:
//! - 4 bytes: `"MCT1"`
//! - 4 bytes BE i32: interval in seconds (10)
//! - 4 bytes BE i32: frame count N
//! - (N + 1) × 8 bytes BE i64: byte offsets into the file for each JPEG (`offsets[i]..offsets[i+1]`)
//! - N concatenated JPEG images
//!
//! `MCT2` is the same with `"MCT2"` and, after the offsets, N × 8 bytes BE i64: the exact time
//! (µs, the player's timeline) of each picture. Each is a real keyframe, the one nearest its
//! 10 s point, so a scrub released on a picture lands on exactly that picture.
//!
//! Strips are stored as `MCT2` when the film allows it; `/api/v1/thumbs/{id}` serves `MCT1`
//! (made from it on the fly) to apps that don't ask for `?v=2`.

use crate::audio_decode;
use crate::catalog::{write_atomic_private, Catalog};
use coreplayer::io::{FileSource, Source};
use coreplayer::media::Kind;
use coreplayer::Us;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds between consecutive scrub thumbnails (matches `ThumbStore.every = 10`).
pub const INTERVAL_SECS: i32 = 10;
const MAGIC: &[u8; 4] = b"MCT1";
const MAGIC2: &[u8; 4] = b"MCT2";
const PART_MAGIC: &[u8; 4] = b"MCP2";
const PART_HEADER_LEN: usize = 24;
/// Keyframes decoded per seeked ffmpeg batch: small enough to cap RAM and checkpoint
/// frequently on preemption, large enough to amortise process startup.
const BATCH_SIZE: usize = 8;
/// A selected keyframe and ffmpeg's frame must be this close to be the same picture.
const SAME_FRAME: f64 = 0.005;

pub struct Thumbs {
    dir: Option<PathBuf>,
    counts: Mutex<HashMap<String, usize>>,
    failed: Mutex<HashMap<String, (u64, Option<SystemTime>)>>,
    gen_lock: Mutex<()>,
}

impl Thumbs {
    pub fn new(state: Option<&Path>) -> Thumbs {
        let dir = state.map(|s| s.join("thumbs"));
        if let Some(d) = &dir {
            let _ = std::fs::create_dir_all(d);
        }
        Thumbs {
            dir,
            counts: Mutex::new(HashMap::new()),
            failed: Mutex::new(HashMap::new()),
            gen_lock: Mutex::new(()),
        }
    }

    /// Removes a cached thumbnail strip (called when an item is deleted from the library).
    pub fn remove(&self, id: &str) {
        self.counts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        self.failed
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

    /// Number of scrub frames available for `id` (0 if not generated yet).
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

    /// Generates missing or stale thumbnail strips for items in `cat`, one at a time,
    /// yielding immediately whenever `busy()` reports active playback.
    /// Returns the number of newly generated strips.
    pub fn generate_missing(&self, cat: &Catalog, busy: &dyn Fn() -> bool) -> usize {
        let Some(dir) = &self.dir else {
            return 0;
        };
        if !audio_decode::available() || busy() {
            return 0;
        }
        let _guard = self.gen_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut made = 0usize;
        for it in cat.items() {
            if busy() {
                break;
            }
            let Some(file) = &it.file else {
                continue;
            };
            let src_meta = std::fs::metadata(file).ok();
            let src_sig = src_meta
                .as_ref()
                .map(|m| (m.len(), m.modified().ok()))
                .unwrap_or((0, None));
            let out_path = dir.join(format!("{}.bin", it.id));
            let stale = match (
                src_sig.1,
                std::fs::metadata(&out_path)
                    .ok()
                    .and_then(|m| m.modified().ok()),
            ) {
                (Some(src_m), Some(bin_m)) => src_m > bin_m,
                _ => false,
            };
            // An `MCT1` strip is made again as `MCT2`, once: `<id>.v1` marks a film that
            // can't have one (its keyframes don't line up with what ffmpeg decodes).
            let marker = dir.join(format!("{}.v1", it.id));
            let part = dir.join(format!("{}.part", it.id));
            let upgrade = !stale && is_mct1(&out_path) && !marker.exists();
            if stale {
                self.counts
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&it.id);
                let _ = std::fs::remove_file(&marker);
                let _ = std::fs::remove_file(&part);
            } else if self.count(&it.id) > 0 && !upgrade {
                continue;
            }
            if self
                .failed
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&it.id)
                == Some(&src_sig)
            {
                continue;
            }
            let made_now = if upgrade {
                match generate_mct2_unless(file, Some(&part), busy) {
                    GenOutcome::Ok(bin) => {
                        let n = read_count(&bin).unwrap_or(0);
                        match write_atomic_private(&out_path, &bin) {
                            Ok(()) => GenOutcome::Ok(n),
                            Err(_) => GenOutcome::Failed,
                        }
                    }
                    GenOutcome::Failed => {
                        let _ = write_atomic_private(&marker, b"");
                        continue;
                    }
                    GenOutcome::Preempted => break,
                }
            } else {
                generate_file_unless(file, &out_path, Some(&part), busy)
            };
            match made_now {
                GenOutcome::Ok(n) if n > 0 => {
                    self.counts
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(it.id.clone(), n);
                    self.failed
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&it.id);
                    made += 1;
                }
                GenOutcome::Preempted => break,
                GenOutcome::Ok(_) | GenOutcome::Failed => {
                    self.failed
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(it.id.clone(), src_sig);
                }
            }
        }
        made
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

/// The main picture's keyframe times, from the file's index or, without one, from reading
/// its packets; and the film's length. Yields promptly when `busy()` flips true during a
/// cue-less packet scan.
fn keyframes_of_unless(video: &Path, busy: &dyn Fn() -> bool) -> GenOutcome<(Vec<Us>, Option<Us>)> {
    if busy() {
        return GenOutcome::Preempted;
    }
    let Some(path_str) = video.to_str() else {
        return GenOutcome::Failed;
    };
    let Ok(fs) = FileSource::open(path_str) else {
        return GenOutcome::Failed;
    };
    let src: Source = std::sync::Arc::new(fs);
    let Ok(mut demux) = coreplayer::container::open_with_chunk(src, 256 * 1024) else {
        return GenOutcome::Failed;
    };
    let duration = demux.info().duration;
    let mut kfs = demux.keyframes().to_vec();
    if kfs.is_empty() {
        let Some(v) = demux.info().of_kind(Kind::Video).next().map(|t| t.id) else {
            return GenOutcome::Failed;
        };
        demux.select(&[v]);
        let mut seen = 0u64;
        while let Ok(p) = demux.read() {
            if seen.is_multiple_of(64) && busy() {
                return GenOutcome::Preempted;
            }
            seen += 1;
            if p.track == v && p.key {
                kfs.push(p.pts);
            }
        }
    }
    kfs.sort();
    kfs.dedup();
    GenOutcome::Ok((kfs, duration))
}

#[cfg(test)]
fn keyframes_of(video: &Path) -> Option<(Vec<Us>, Option<Us>)> {
    match keyframes_of_unless(video, &|| false) {
        GenOutcome::Ok(v) => Some(v),
        GenOutcome::Failed | GenOutcome::Preempted => None,
    }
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

enum GenOutcome<T> {
    Ok(T),
    Failed,
    Preempted,
}

/// An `MCT2` strip of `video`: the keyframe nearest each 10 s point, extracted directly by
/// container seeking (never decoding unpicked keyframes). None when the keyframes can't be
/// had or ffmpeg's frames don't line up with them.
pub fn generate_mct2(video: &Path) -> Option<Vec<u8>> {
    match generate_mct2_unless(video, None, &|| false) {
        GenOutcome::Ok(bin) => Some(bin),
        GenOutcome::Failed | GenOutcome::Preempted => None,
    }
}

fn generate_mct2_unless(
    video: &Path,
    checkpoint: Option<&Path>,
    busy: &dyn Fn() -> bool,
) -> GenOutcome<Vec<u8>> {
    generate_mct2_batched(video, checkpoint, BATCH_SIZE, busy)
}

fn source_stamp(video: &Path) -> Option<(u64, i64, u32)> {
    let m = std::fs::metadata(video).ok()?;
    let d = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((m.len(), d.as_secs() as i64, d.subsec_nanos()))
}

/// Reads valid records from a resumable `.part` checkpoint file if it matches `stamp`.
/// Returns `(completed_map, valid_byte_len)` so any truncated trailing record is safely discarded.
fn load_checkpoint(path: &Path, stamp: (u64, i64, u32)) -> (HashMap<i64, Option<Vec<u8>>>, u64) {
    let mut out = HashMap::new();
    let Ok(bin) = std::fs::read(path) else {
        return (out, 0);
    };
    if bin.len() < PART_HEADER_LEN || &bin[..4] != PART_MAGIC {
        return (out, 0);
    }
    let len = u64::from_be_bytes(bin[4..12].try_into().unwrap());
    let secs = i64::from_be_bytes(bin[12..20].try_into().unwrap());
    let nanos = u32::from_be_bytes(bin[20..24].try_into().unwrap());
    if (len, secs, nanos) != stamp {
        return (out, 0);
    }
    let mut pos = PART_HEADER_LEN;
    while pos + 12 <= bin.len() {
        let pts = i64::from_be_bytes(bin[pos..pos + 8].try_into().unwrap());
        let flen = u32::from_be_bytes(bin[pos + 8..pos + 12].try_into().unwrap()) as usize;
        if pos + 12 + flen > bin.len() {
            break;
        }
        let frame = if flen == 0 {
            None
        } else {
            Some(bin[pos + 12..pos + 12 + flen].to_vec())
        };
        out.insert(pts, frame);
        pos += 12 + flen;
    }
    (out, pos as u64)
}

fn open_checkpoint_writer(
    path: &Path,
    stamp: (u64, i64, u32),
    valid_bytes: u64,
) -> Option<std::fs::File> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if valid_bytes >= PART_HEADER_LEN as u64 {
        let mut f = opts.open(path).ok()?;
        f.set_len(valid_bytes).ok()?;
        f.seek(SeekFrom::End(0)).ok()?;
        Some(f)
    } else {
        opts.truncate(true);
        let mut f = opts.open(path).ok()?;
        let mut hdr = [0u8; PART_HEADER_LEN];
        hdr[..4].copy_from_slice(PART_MAGIC);
        hdr[4..12].copy_from_slice(&stamp.0.to_be_bytes());
        hdr[12..20].copy_from_slice(&stamp.1.to_be_bytes());
        hdr[20..24].copy_from_slice(&stamp.2.to_be_bytes());
        f.write_all(&hdr).ok()?;
        f.flush().ok()?;
        Some(f)
    }
}

fn append_checkpoint_batch(f: &mut std::fs::File, batch: &[(i64, Option<&[u8]>)]) {
    let mut buf = Vec::new();
    for (pts, frame) in batch {
        buf.extend_from_slice(&pts.to_be_bytes());
        match frame {
            Some(bytes) => {
                buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                buf.extend_from_slice(bytes);
            }
            None => buf.extend_from_slice(&0u32.to_be_bytes()),
        }
    }
    let _ = f.write_all(&buf).and_then(|()| f.flush());
}

/// Extracts ONLY the requested `batch` of keyframes by seeking directly to each keyframe in
/// a single low-priority `ffmpeg` invocation, yielding immediately if `busy()` becomes true.
fn extract_mct2_batch(
    video: &Path,
    batch: &[Us],
    duration: Option<Us>,
    busy: &dyn Fn() -> bool,
) -> GenOutcome<Vec<(i64, Vec<u8>)>> {
    if busy() {
        return GenOutcome::Preempted;
    }
    if batch.is_empty() {
        return GenOutcome::Ok(Vec::new());
    }
    let mut cmd = polite_ffmpeg();
    cmd.args(["-loglevel", "info", "-copyts"]);
    for &p in batch {
        let seek_t = if p.0 <= 1_000 {
            0.0
        } else {
            let t = p.secs_f64() + 0.002;
            match duration {
                Some(d) if d > p => t.min(d.secs_f64()),
                _ => t,
            }
        };
        cmd.args([
            "-noaccurate_seek",
            "-skip_frame:v",
            "nokey",
            "-ss",
            &format!("{seek_t:.3}"),
            "-t",
            "12",
            "-i",
        ])
        .arg(video);
    }
    let mut fc_parts = Vec::with_capacity(batch.len() + 1);
    for (i, p) in batch.iter().enumerate() {
        fc_parts.push(format!(
            "[{i}:V:0]select='lt(abs(t-{:.6}),{SAME_FRAME})',trim=end_frame=1,showinfo,scale=320:-2,format=yuvj420p[v{i}]",
            p.secs_f64()
        ));
    }
    let out_map = if batch.len() > 1 {
        let concat_in: String = (0..batch.len()).map(|i| format!("[v{i}]")).collect();
        fc_parts.push(format!("{concat_in}concat=n={}:v=1:a=0[out]", batch.len()));
        "[out]"
    } else {
        "[v0]"
    };
    cmd.args([
        "-filter_complex",
        &fc_parts.join(";"),
        "-map",
        out_map,
        "-an",
        "-sn",
        "-dn",
        "-fps_mode",
        "passthrough",
        "-q:v",
        "8",
        "-f",
        "image2pipe",
        "-vcodec",
        "mjpeg",
        "pipe:1",
    ]);
    let out = match run_preemptible(&mut cmd, true, true, busy) {
        Ok(RunOutcome::Done(out)) => out,
        Ok(RunOutcome::Preempted) => return GenOutcome::Preempted,
        Err(_) => return GenOutcome::Failed,
    };
    if !out.status.success() {
        return GenOutcome::Failed;
    }
    let frames = split_jpegs(&out.stdout);
    let mut times = shown_times(&String::from_utf8_lossy(&out.stderr));
    if frames.len() != times.len() {
        return GenOutcome::Failed;
    }
    // `concat` emits frames in ascending input order (which is ascending pick order), whereas
    // `showinfo` on individual input branches can log in pull order. Sorting `times` aligns
    // them 1-to-1 with `frames`.
    times.sort_by(f64::total_cmp);
    let mut matched = Vec::with_capacity(frames.len());
    for (f, t) in frames.into_iter().zip(times) {
        let at = Us::from_secs_f64(t);
        let i = batch.partition_point(|&p| p < at);
        let near = [i.checked_sub(1), Some(i)]
            .into_iter()
            .flatten()
            .filter_map(|j| batch.get(j))
            .min_by_key(|p| (**p - at).abs());
        if let Some(&p) = near.filter(|p| (**p - at).abs().secs_f64() <= SAME_FRAME) {
            if matched.last().is_none_or(|(last, _)| *last < p.0) {
                matched.push((p.0, f));
            }
        }
    }
    GenOutcome::Ok(matched)
}

fn generate_mct2_batched(
    video: &Path,
    checkpoint: Option<&Path>,
    batch_size: usize,
    busy: &dyn Fn() -> bool,
) -> GenOutcome<Vec<u8>> {
    if busy() {
        return GenOutcome::Preempted;
    }
    let (kfs, duration) = match keyframes_of_unless(video, busy) {
        GenOutcome::Ok(v) => v,
        GenOutcome::Preempted => return GenOutcome::Preempted,
        GenOutcome::Failed => return GenOutcome::Failed,
    };
    let picks = pick_keyframes(&kfs, duration, Us::from_secs(INTERVAL_SECS as i64));
    if picks.is_empty() {
        return GenOutcome::Failed;
    }
    let stamp = source_stamp(video);
    let (mut done_map, valid_bytes) = match (checkpoint, stamp) {
        (Some(cp), Some(st)) => load_checkpoint(cp, st),
        _ => (HashMap::new(), 0),
    };
    let mut writer = match (checkpoint, stamp) {
        (Some(cp), Some(st)) => open_checkpoint_writer(cp, st, valid_bytes),
        _ => None,
    };

    let remaining: Vec<Us> = picks
        .iter()
        .copied()
        .filter(|p| !done_map.contains_key(&p.0))
        .collect();
    for chunk in remaining.chunks(batch_size.max(1)) {
        if busy() {
            return GenOutcome::Preempted;
        }
        let matched = match extract_mct2_batch(video, chunk, duration, busy) {
            GenOutcome::Ok(m) => m,
            GenOutcome::Preempted => return GenOutcome::Preempted,
            GenOutcome::Failed => {
                drop(writer);
                if let Some(cp) = checkpoint {
                    let _ = std::fs::remove_file(cp);
                }
                return GenOutcome::Failed;
            }
        };
        let mut by_pts: HashMap<i64, Vec<u8>> = matched.into_iter().collect();
        let mut to_append: Vec<(i64, Option<Vec<u8>>)> = Vec::with_capacity(chunk.len());
        for &p in chunk {
            let frame = by_pts.remove(&p.0);
            to_append.push((p.0, frame));
        }
        if let Some(f) = writer.as_mut() {
            let refs: Vec<(i64, Option<&[u8]>)> = to_append
                .iter()
                .map(|(pts, fr)| (*pts, fr.as_deref()))
                .collect();
            append_checkpoint_batch(f, &refs);
        }
        for (pts, frame) in to_append {
            done_map.insert(pts, frame);
        }
    }

    drop(writer);
    if let Some(cp) = checkpoint {
        let _ = std::fs::remove_file(cp);
    }

    let mut frames = Vec::with_capacity(picks.len());
    let mut pts = Vec::with_capacity(picks.len());
    for &p in &picks {
        if let Some(Some(frame)) = done_map.remove(&p.0) {
            frames.push(frame);
            pts.push(p.0);
        }
    }
    if frames.is_empty() || frames.len() * 2 < picks.len() {
        return GenOutcome::Failed;
    }
    GenOutcome::Ok(encode_mct2(INTERVAL_SECS, &frames, &pts))
}

/// The `pts_time` of each frame ffmpeg's `showinfo` reports, in order.
fn shown_times(log: &str) -> Vec<f64> {
    log.lines()
        .filter(|l| l.contains("Parsed_showinfo") && l.contains(" n:"))
        .filter_map(|l| {
            let rest = &l[l.find("pts_time:")? + 9..];
            rest.split_whitespace().next()?.parse().ok()
        })
        .collect()
}

/// Pairs each decoded picture with the selected keyframe it is (by time): the strip's
/// pictures and their exact times. None when they don't line up well enough to trust.
#[cfg(test)]
fn match_frames(
    picks: &[Us],
    frames: Vec<Vec<u8>>,
    times: &[f64],
) -> Option<(Vec<Vec<u8>>, Vec<i64>)> {
    if frames.len() != times.len() || frames.is_empty() {
        return None;
    }
    let (mut out, mut pts): (Vec<Vec<u8>>, Vec<i64>) = (Vec::new(), Vec::new());
    for (f, &t) in frames.into_iter().zip(times) {
        let at = Us::from_secs_f64(t);
        let i = picks.partition_point(|&p| p < at);
        let near = [i.checked_sub(1), Some(i)]
            .into_iter()
            .flatten()
            .filter_map(|j| picks.get(j))
            .min_by_key(|p| (**p - at).abs());
        let Some(&p) = near.filter(|p| (**p - at).abs().secs_f64() <= SAME_FRAME) else {
            continue;
        };
        if pts.last().is_some_and(|&l| l >= p.0) {
            continue;
        }
        out.push(f);
        pts.push(p.0);
    }
    // Most pictures found: the rest are keyframes ffmpeg doesn't treat as such.
    (out.len() * 2 >= picks.len()).then_some((out, pts))
}

/// Writes `video`'s strip to `dest`: `MCT2` when it can, else `MCT1`. Returns its pictures.
pub fn generate_file(video: &Path, dest: &Path) -> std::io::Result<usize> {
    if let Some(bin) = generate_mct2(video) {
        write_atomic_private(dest, &bin)?;
        return Ok(read_count(&bin).unwrap_or(0));
    }
    generate_mct1(video, dest)
}

fn generate_file_unless(
    video: &Path,
    dest: &Path,
    checkpoint: Option<&Path>,
    busy: &dyn Fn() -> bool,
) -> GenOutcome<usize> {
    match generate_mct2_unless(video, checkpoint, busy) {
        GenOutcome::Ok(bin) => match write_atomic_private(dest, &bin) {
            Ok(()) => return GenOutcome::Ok(read_count(&bin).unwrap_or(0)),
            Err(_) => return GenOutcome::Failed,
        },
        GenOutcome::Preempted => return GenOutcome::Preempted,
        GenOutcome::Failed => {}
    }
    generate_mct1_unless(video, dest, busy)
}

/// Extracts keyframe-sampled 320px JPEGs every `INTERVAL_SECS` via `ffmpeg` and writes `MCT1`.
pub fn generate_mct1(video: &Path, dest: &Path) -> std::io::Result<usize> {
    match generate_mct1_unless(video, dest, &|| false) {
        GenOutcome::Ok(n) => Ok(n),
        GenOutcome::Failed | GenOutcome::Preempted => Ok(0),
    }
}

fn generate_mct1_unless(video: &Path, dest: &Path, busy: &dyn Fn() -> bool) -> GenOutcome<usize> {
    let vf = format!("fps=1/{INTERVAL_SECS}:eof_action=pass,scale=320:-2,format=yuvj420p");
    let mut cmd = polite_ffmpeg();
    cmd.args(["-loglevel", "error", "-skip_frame", "nokey", "-i"])
        .arg(video)
        .args([
            "-map",
            "0:V:0",
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &vf,
            "-q:v",
            "8",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "pipe:1",
        ]);
    let out = match run_preemptible(&mut cmd, true, false, busy) {
        Ok(RunOutcome::Done(out)) => out,
        Ok(RunOutcome::Preempted) => return GenOutcome::Preempted,
        Err(_) => return GenOutcome::Failed,
    };
    if !out.status.success() {
        return GenOutcome::Failed;
    }
    let frames = split_jpegs(&out.stdout);
    if frames.is_empty() {
        return GenOutcome::Failed;
    }
    let bin = encode_mct1(INTERVAL_SECS, &frames);
    if write_atomic_private(dest, &bin).is_err() {
        return GenOutcome::Failed;
    }
    GenOutcome::Ok(frames.len())
}

/// Splits a concatenated `image2pipe` MJPEG byte stream into individual JPEG images,
/// respecting JPEG marker segment lengths so `0xFF 0xD9` inside APPn/COM headers never truncates a frame.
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
                    // Another marker after scan data (e.g. DNL or multi-scan)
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
    fn mct1_round_trip_and_jpeg_split() {
        let j1 = vec![0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9];
        let j2 = vec![0xFF, 0xD8, 0xAA, 0xBB, 0xCC, 0xFF, 0xD9];
        let mut stream = Vec::new();
        stream.extend_from_slice(&j1);
        stream.extend_from_slice(&j2);
        let frames = split_jpegs(&stream);
        assert_eq!(frames, vec![j1.clone(), j2.clone()]);

        let bin = encode_mct1(10, &frames);
        assert_eq!(&bin[..4], b"MCT1");
        assert_eq!(i32::from_be_bytes(bin[4..8].try_into().unwrap()), 10);
        assert_eq!(i32::from_be_bytes(bin[8..12].try_into().unwrap()), 2);
        let off0 = i64::from_be_bytes(bin[12..20].try_into().unwrap()) as usize;
        let off1 = i64::from_be_bytes(bin[20..28].try_into().unwrap()) as usize;
        let off2 = i64::from_be_bytes(bin[28..36].try_into().unwrap()) as usize;
        assert_eq!(&bin[off0..off1], j1.as_slice());
        assert_eq!(&bin[off1..off2], j2.as_slice());
    }

    #[test]
    fn mct2_carries_each_pictures_time_and_reads_back_as_mct1_too() {
        let frames = vec![
            vec![0xFF, 0xD8, 1, 0xFF, 0xD9],
            vec![0xFF, 0xD8, 2, 3, 0xFF, 0xD9],
        ];
        let pts = vec![0, 10_427_000];
        let bin = encode_mct2(10, &frames, &pts);
        assert_eq!(&bin[..4], b"MCT2");
        assert_eq!(read_count(&bin), Some(2));
        let s = decode(&bin).unwrap();
        assert_eq!(s.interval_secs, 10);
        assert_eq!(s.pts_us, Some(pts));
        assert_eq!(s.frames, vec![&frames[0][..], &frames[1][..]]);
        // Old apps get the same pictures without the times.
        let v1 = as_mct1(&bin).unwrap();
        assert_eq!(v1, encode_mct1(10, &frames));
        let s1 = decode(&v1).unwrap();
        assert_eq!((s1.pts_us, s1.frames.len()), (None, 2));
        assert_eq!(as_mct1(&v1).unwrap(), v1);
        // Cut short: not a strip.
        assert!(decode(&bin[..bin.len() - 3]).is_none());
        assert!(decode(b"MCT3\0\0\0\x0a\0\0\0\x01").is_none());
    }

    #[test]
    fn the_keyframe_nearest_each_point_is_picked_once() {
        let s = |v: &[i64]| v.iter().map(|&ms| Us::from_ms(ms)).collect::<Vec<_>>();
        let kfs = s(&[0, 4_000, 8_005, 12_500, 21_000, 22_000, 40_000]);
        let picks = pick_keyframes(&kfs, Some(Us::from_secs(45)), Us::from_secs(10));
        // 0 -> 0; 10 -> 8.005 (1.995 away, 12.5 is 2.5); 20 -> 21; 30 -> 22 (8 vs 10);
        // 40 -> 40.
        assert_eq!(picks, s(&[0, 8_005, 21_000, 22_000, 40_000]));
        // Keyframes far apart: the same one is nearest several points, and comes once.
        let sparse = s(&[0, 30_000]);
        let picks = pick_keyframes(&sparse, Some(Us::from_secs(60)), Us::from_secs(10));
        assert_eq!(picks, s(&[0, 30_000]));
        // A tie goes to the earlier keyframe.
        let tie = s(&[5_000, 15_000]);
        assert_eq!(
            pick_keyframes(&tie, Some(Us::from_secs(11)), Us::from_secs(10)),
            s(&[5_000])
        );
        assert!(pick_keyframes(&[], Some(Us::from_secs(60)), Us::from_secs(10)).is_empty());
    }

    #[test]
    fn decoded_pictures_are_paired_with_their_keyframes_by_time() {
        let picks = vec![Us::ZERO, Us::from_ms(8_005), Us::from_ms(21_000)];
        let f = |b: u8| vec![b];
        // 8.005 came back as 8.0049 (rounding); one picture matches nothing.
        let (frames, pts) = match_frames(
            &picks,
            vec![f(1), f(2), f(3), f(4)],
            &[0.0, 8.0049, 15.0, 21.0],
        )
        .unwrap();
        assert_eq!(frames, vec![f(1), f(2), f(4)]);
        assert_eq!(pts, vec![0, 8_005_000, 21_000_000]);
        // The log and the pictures disagree: not trusted.
        assert!(match_frames(&picks, vec![f(1)], &[0.0, 8.005]).is_none());
        // Too few found.
        assert!(match_frames(&picks, vec![f(1)], &[0.0]).is_none());
        let log = "[Parsed_showinfo_1 @ 0x1] n:   0 pts:      0 pts_time:0       duration:1\n\
                   [Parsed_showinfo_1 @ 0x1] config in time_base: 1/1000\n\
                   [Parsed_showinfo_1 @ 0x1] n:   1 pts:   8005 pts_time:8.005   duration:1\n";
        assert_eq!(shown_times(log), vec![0.0, 8.005]);
    }

    /// The real thing (needs ffmpeg): each picture is a keyframe of the film, the one nearest
    /// its 10 s point.
    #[test]
    fn a_film_gets_a_strip_of_its_real_keyframes() {
        if !audio_decode::available() {
            eprintln!("no ffmpeg: skipped");
            return;
        }
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/clip.mkv");
        let (kfs, duration) = keyframes_of(&clip).unwrap();
        let bin = generate_mct2(&clip).expect("an MCT2 strip");
        let s = decode(&bin).unwrap();
        let pts = s.pts_us.unwrap();
        assert_eq!(pts.len(), s.frames.len());
        let want = pick_keyframes(&kfs, duration, Us::from_secs(10));
        assert_eq!(pts, want.iter().map(|k| k.0).collect::<Vec<_>>());
        for f in &s.frames {
            assert!(f.starts_with(&[0xFF, 0xD8]) && f.ends_with(&[0xFF, 0xD9]));
        }
    }

    #[test]
    fn run_preemptible_kills_running_child_immediately_when_busy_flips() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Instant;

        let busy = Arc::new(AtomicBool::new(false));
        let busy_flip = busy.clone();
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            busy_flip.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let outcome = run_preemptible(&mut cmd, true, true, &|| busy.load(Ordering::SeqCst))
            .expect("spawn sleep");
        flipper.join().unwrap();
        assert!(matches!(outcome, RunOutcome::Preempted));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "expected prompt preemption, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn generate_missing_skips_when_busy_without_marking_failed() {
        if !audio_decode::available() {
            eprintln!("no ffmpeg: skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("thumbs-busy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("lib");
        let state = dir.join("state");
        let film = root.join("Movies/Clip (2024)/Clip (2024).mkv");
        std::fs::create_dir_all(film.parent().unwrap()).unwrap();
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/clip.mkv");
        std::fs::copy(&clip, &film).unwrap();

        let cat = Catalog::scan(&root, Some(&state));
        let thumbs = Thumbs::new(Some(&state));
        // Busy: does nothing and does NOT permanently poison the item in `failed`.
        assert_eq!(thumbs.generate_missing(&cat, &|| true), 0);
        assert!(thumbs.failed.lock().unwrap().is_empty());
        // Idle: generates the strip cleanly.
        assert_eq!(thumbs.generate_missing(&cat, &|| false), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mct2_checkpoint_survives_preemption_and_resumes_cleanly() {
        if !audio_decode::available() {
            eprintln!("no ffmpeg: skipped");
            return;
        }
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!("thumbs-ckpt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/clip.mkv");
        let part = dir.join("clip.part");

        // Preempt after the first batch of 1 frame completes: verify partial progress is persisted.
        let calls = AtomicUsize::new(0);
        let busy_after_first = || {
            // `busy()` is checked at entry, in keyframes_of, at batch start, in run_preemptible
            // (and once more before batch 2). Flip busy once the .part file holds at least 1 frame.
            calls.fetch_add(1, Ordering::Relaxed);
            source_stamp(&clip)
                .map(|st| !load_checkpoint(&part, st).0.is_empty())
                .unwrap_or(false)
        };
        let first = generate_mct2_batched(&clip, Some(&part), 1, &busy_after_first);
        assert!(matches!(first, GenOutcome::Preempted));
        assert!(
            part.is_file(),
            "checkpoint file should persist across preemption"
        );
        let stamp = source_stamp(&clip).unwrap();
        let (saved, _) = load_checkpoint(&part, stamp);
        assert_eq!(saved.len(), 1, "first frame must be saved in checkpoint");

        // Resume when idle: finishes the remaining frames and cleans up the .part file.
        let resumed = generate_mct2_batched(&clip, Some(&part), 1, &|| false);
        let bin = match resumed {
            GenOutcome::Ok(b) => b,
            _ => panic!("expected Ok on resume"),
        };
        assert!(
            !part.exists(),
            "checkpoint file must be removed on completion"
        );
        let s = decode(&bin).unwrap();
        let (kfs, dur) = keyframes_of(&clip).unwrap();
        let want = pick_keyframes(&kfs, dur, Us::from_secs(10));
        assert_eq!(
            s.pts_us.unwrap(),
            want.iter().map(|k| k.0).collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keyframes_of_aborts_promptly_when_busy() {
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/clip.mkv");
        assert!(matches!(
            keyframes_of_unless(&clip, &|| true),
            GenOutcome::Preempted
        ));
    }
}
