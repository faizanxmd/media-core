//! Scrub thumbnail strips from any byte source, local or cloud, read with our own demuxers.
//!
//! `thumbs.rs` hands ffmpeg a file path and lets it seek and demux the film once per batch.
//! That can't work for a cloud file (ffmpeg would download it through its own HTTP client,
//! past our cache and the playback gate), and it parses the container twice. Here the film is
//! opened as a `coreplayer::io::Source` (a local `FileSource`, or a cloud cache), the main
//! video track's keyframe index is read with `coreplayer`'s demuxer, and only the picked
//! keyframe packets are read: one seek and a packet or two each. ffmpeg then only decodes:
//! a batch of keyframes goes down one pipe as a raw elementary stream (H.264 / HEVC / MPEG-2)
//! or IVF (AV1 / VP9), and JPEGs come back.
//!
//! What comes out is byte-for-byte what `thumbs.rs` writes (`MCT2`, made by
//! `thumbs::encode_mct2`, with the same picking rule, 320 px wide pictures, `-q:v 8`), so the
//! apps' `Thumbs.kt` reads it unchanged; `mct2_to_mct1` serves apps that only know `MCT1`.
//!
//! Framing each keyframe so it decodes alone:
//! - H.264: length-prefixed NAL units become start codes, with the avcC's SPS/PPS before
//!   each keyframe. ffmpeg decodes with `low_delay` (pictures come out in the order they go
//!   in) and `showall` (an I picture that isn't an IDR is still shown).
//! - HEVC: the same with the hvcC's VPS/SPS/PPS, and each CRA (an open-GOP keyframe) is
//!   re-labelled BLA_W_LP, which tells the decoder nothing before it exists: no reference
//!   errors, and it flushes what came before, so the order holds. RASL pictures (which need
//!   what came before) are dropped.
//! - AV1: a temporal unit in IVF, with a temporal delimiter and the av1C's sequence header
//!   when the packet lacks one. VP9: the packet in IVF.
//!
//! A batch whose JPEG count doesn't match its keyframes is decoded again one keyframe at a
//! time, so a picture never lands on another keyframe's time.
//!
//! Strips live at `<v2_dir>/thumbs/<file_id>.bin`. After each batch the finished pictures
//! are appended to `<file_id>.part` (`MCK2`, below), so a generator stopped for playback
//! (`should_yield`) carries on where it was.
//!
//! `MCK2` checkpoint:
//! - 4 bytes `"MCK2"`, 4 bytes BE u32: picked keyframes, 8 bytes BE u64: a hash of their
//!   times, 8 bytes BE u64: the source's length (0 when unknown), 2 bytes BE u16: id length,
//!   then the file id: a checkpoint for any other file, or other picks, is started afresh.
//! - Records: 8 bytes BE i64 keyframe time (µs), 4 bytes BE u32 JPEG length (0: that
//!   keyframe gave no picture), the JPEG. A record cut short at the end is dropped.

use crate::audio_decode;
use crate::catalog::write_atomic_private;
use crate::thumbs::{self, INTERVAL_SECS};
use coreplayer::codec::nal;
use coreplayer::container::Demuxer;
use coreplayer::io::Source;
use coreplayer::media::{Codec, Kind, Packet, Track, TrackId};
use coreplayer::{Error, Us};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

/// Keyframes decoded per ffmpeg run.
pub const DEFAULT_BATCH_SIZE: usize = 16;
/// The demuxer's read size: a seek reads this much, enough for a keyframe or two.
pub const OPEN_CHUNK: usize = 256 * 1024;
const PART_MAGIC: &[u8; 4] = b"MCK2";
const PART_FIXED_LEN: usize = 4 + 4 + 8 + 8 + 2;
/// A keyframe read after a seek must be this close to the one asked for.
const SAME_FRAME: Us = Us(5_000);
/// Packets read after a seek looking for the keyframe before giving up on it.
const FIND_LOOK: usize = 2048;
/// While scanning a film without an index, `should_yield` is asked every this many packets.
const SCAN_YIELD_EVERY: u64 = 64;
/// How often a running ffmpeg is checked on.
const POLL: Duration = Duration::from_millis(50);
/// Backoff delays before retrying a transient keyframe read error (yield-checked).
const KEYFRAME_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(250), Duration::from_millis(750)];
/// The same picture settings as `thumbs.rs`.
const SCALE: &str = "scale=320:-2,format=yuvj420p";
const QUALITY: &str = "8";

#[derive(Clone, Debug)]
pub struct Options {
    /// Keyframes per ffmpeg run (at least 1).
    pub batch_size: usize,
    /// The demuxer's read size.
    pub chunk: usize,
    /// One ffmpeg run taking longer than this is stopped and counts as failed.
    pub ffmpeg_timeout: Duration,
    /// Fail immediately if the container lacks a keyframe index (never scan a whole cloud
    /// file linearly over the network).
    pub require_index: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            batch_size: DEFAULT_BATCH_SIZE,
            chunk: OPEN_CHUNK,
            ffmpeg_timeout: Duration::from_secs(120),
            require_index: false,
        }
    }
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GenOutcome {
    /// The strip is written, with this many pictures.
    Done { frames: usize },
    /// Stopped for playback; `done` of `total` keyframes are saved in the checkpoint.
    Yielded { done: usize, total: usize },
    /// A temporary network/read error stopped this pass after retries (any completed frames
    /// were saved to the checkpoint); callers should retry soon rather than wait an hour.
    TransientFailed(String),
    /// No strip can be made (no video, unknown codec, no ffmpeg, too few pictures, a permanent
    /// read error). The checkpoint is kept unless the failure was the pictures themselves.
    Failed(String),
}

/// A strip made in memory, and how it was made.
#[derive(Clone, Debug)]
pub struct Generated {
    /// The `MCT2` strip.
    pub bin: Vec<u8>,
    pub frames: usize,
    /// Keyframes picked (pictures may be fewer, when some wouldn't decode).
    pub picked: usize,
    /// ffmpeg runs that decoded a whole batch.
    pub batch_runs: usize,
    /// ffmpeg runs that decoded one keyframe (after a batch didn't add up).
    pub single_runs: usize,
}

/// `<v2_dir>/thumbs/<file_id>.bin`.
pub fn strip_path(v2_dir: &Path, file_id: &str) -> PathBuf {
    v2_dir.join("thumbs").join(format!("{file_id}.bin"))
}

/// `<v2_dir>/thumbs/<file_id>.part`.
pub fn part_path(v2_dir: &Path, file_id: &str) -> PathBuf {
    v2_dir.join("thumbs").join(format!("{file_id}.part"))
}

/// Removes a file's strip and checkpoint.
pub fn remove(v2_dir: &Path, file_id: &str) {
    if valid_id(file_id) {
        let _ = std::fs::remove_file(strip_path(v2_dir, file_id));
        let _ = std::fs::remove_file(part_path(v2_dir, file_id));
    }
}

/// A file id is used as a file name: letters, digits, `-`, `_` and `.`, not starting with a
/// dot.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Makes `file_id`'s strip from `src` and writes it to `<v2_dir>/thumbs/<file_id>.bin`,
/// carrying on from a checkpoint left by an earlier run. `should_yield` is asked before
/// opening, between keyframes and batches, and while ffmpeg runs.
pub fn generate(
    src: Source,
    file_id: &str,
    v2_dir: &Path,
    opts: &Options,
    should_yield: &dyn Fn() -> bool,
) -> GenOutcome {
    if !valid_id(file_id) {
        return GenOutcome::Failed(format!("not a usable file id: {file_id:?}"));
    }
    let part = part_path(v2_dir, file_id);
    match generate_strip(src, file_id, Some(&part), opts, should_yield) {
        Ok(g) => match write_atomic_private(&strip_path(v2_dir, file_id), &g.bin) {
            Ok(()) => {
                // Playback may have started one again before the strip landed.
                let _g = checkpoint_lock();
                let _ = std::fs::remove_file(&part);
                GenOutcome::Done { frames: g.frames }
            }
            Err(e) => GenOutcome::Failed(format!("writing the strip: {e}")),
        },
        Err(stop) => stop,
    }
}

/// Makes a strip in memory. With `checkpoint`, finished batches are saved there and picked
/// up again; it is removed once every keyframe has been tried.
pub fn generate_strip(
    src: Source,
    file_id: &str,
    checkpoint: Option<&Path>,
    opts: &Options,
    should_yield: &dyn Fn() -> bool,
) -> Result<Generated, GenOutcome> {
    if should_yield() {
        let (done, total) = checkpoint
            .and_then(|cp| checkpoint_progress(cp, file_id))
            .unwrap_or((0, 0));
        return Err(GenOutcome::Yielded { done, total });
    }
    if !audio_decode::available() {
        return Err(GenOutcome::Failed("ffmpeg isn't available".into()));
    }
    let fail = |what: &str, e: Error| {
        let msg = format!("{what}: {e}");
        if e.is_transient() {
            GenOutcome::TransientFailed(msg)
        } else {
            GenOutcome::Failed(msg)
        }
    };
    let src_len = src.len().unwrap_or(0);
    let mut demux = {
        let mut attempt = 0usize;
        loop {
            match coreplayer::container::open_with_chunk(src.clone(), opts.chunk) {
                Ok(d) => break d,
                Err(e) if e.is_transient() && attempt < 1 => {
                    attempt += 1;
                    if wait_retry(KEYFRAME_RETRY_DELAYS[0], should_yield) {
                        let (done, total) = checkpoint
                            .and_then(|cp| checkpoint_progress(cp, file_id))
                            .unwrap_or((0, 0));
                        return Err(GenOutcome::Yielded { done, total });
                    }
                }
                Err(e) => return Err(fail("opening", e)),
            }
        }
    };
    let Some(track) = demux.info().of_kind(Kind::Video).next().cloned() else {
        return Err(GenOutcome::Failed("no video track".into()));
    };
    let framer = Framer::for_track(&track).map_err(GenOutcome::Failed)?;
    let duration = demux.info().duration;
    let kfs = keyframes(demux.as_mut(), track.id, opts.require_index, should_yield)?;
    let picks = thumbs::pick_keyframes(&kfs, duration, Us::from_secs(INTERVAL_SECS as i64));
    if picks.is_empty() {
        return Err(GenOutcome::Failed("no keyframes".into()));
    }
    let total = picks.len();
    let header = checkpoint_header(file_id, &picks, src_len);
    let mut done = match checkpoint {
        Some(cp) => {
            let _g = checkpoint_lock();
            load_checkpoint(cp, &header).0
        }
        None => HashMap::new(),
    };

    demux.select(&[track.id]);
    let (mut batch_runs, mut single_runs) = (0usize, 0usize);
    let batch_size = opts.batch_size.max(1);
    loop {
        // Picked afresh each batch: playback may have saved some keyframes meanwhile.
        let chunk: Vec<Us> = picks
            .iter()
            .copied()
            .filter(|p| !done.contains_key(&p.0))
            .take(batch_size)
            .collect();
        if chunk.is_empty() {
            break;
        }
        let yielded = |done: &HashMap<i64, Option<Vec<u8>>>| GenOutcome::Yielded {
            done: done.len(),
            total,
        };
        if should_yield() {
            return Err(yielded(&done));
        }
        // Read the batch's keyframes, retrying transient cloud read errors briefly.
        let mut aus: Vec<(Us, Option<Vec<u8>>)> = Vec::with_capacity(chunk.len());
        let mut read_err: Option<GenOutcome> = None;
        for &p in &chunk {
            if should_yield() {
                read_err = Some(yielded(&done));
                break;
            }
            match read_keyframe_with_retry(demux.as_mut(), p, track.id, should_yield) {
                Ok(pkt) => aus.push((p, pkt.and_then(|d| framer.access_unit(&d)))),
                Err(ReadStop::Yielded) => {
                    read_err = Some(yielded(&done));
                    break;
                }
                Err(ReadStop::Failed(e)) => {
                    read_err = Some(fail("reading a keyframe", e));
                    break;
                }
            }
        }
        // Decode and save whatever keyframes we already read in this batch before returning,
        // so a yield or cloud timeout mid-batch never throws away already-downloaded frames.
        if !aus.is_empty() {
            let inputs: Vec<&[u8]> = aus.iter().filter_map(|(_, a)| a.as_deref()).collect();
            let decoded = match decode(&framer, &inputs, opts.ffmpeg_timeout, should_yield) {
                Decoded::Pictures {
                    pictures,
                    batch,
                    singles,
                } => {
                    batch_runs += batch;
                    single_runs += singles;
                    pictures
                }
                Decoded::Yielded => return Err(yielded(&done)),
            };
            let mut decoded = decoded.into_iter();
            let records: Vec<(i64, Option<Vec<u8>>)> = aus
                .into_iter()
                .map(|(p, au)| (p.0, au.and_then(|_| decoded.next().flatten())))
                .collect();
            match checkpoint.map(|cp| append_checkpoint(cp, &header, &records, Append::Owner)) {
                Some(Ok(on_disk)) => {
                    done = on_disk;
                    // A record cut short on disk must not lose this run's work.
                    for (pts, jpeg) in records {
                        done.entry(pts).or_insert(jpeg);
                    }
                }
                Some(Err(_)) | None => done.extend(records),
            }
        }
        if let Some(stop) = read_err {
            return Err(match stop {
                GenOutcome::Yielded { .. } => yielded(&done),
                other => other,
            });
        }
    }
    if let Some(cp) = checkpoint {
        let _g = checkpoint_lock();
        let _ = std::fs::remove_file(cp);
    }

    let (bin, frames) = build_strip(&picks, &mut done)?;
    Ok(Generated {
        frames,
        bin,
        picked: total,
        batch_runs,
        single_runs,
    })
}

/// The strip from every pick's record, keeping `thumbs.rs`'s rule: most pictures, or none.
fn build_strip(
    picks: &[Us],
    done: &mut HashMap<i64, Option<Vec<u8>>>,
) -> Result<(Vec<u8>, usize), GenOutcome> {
    let total = picks.len();
    let mut frames = Vec::with_capacity(total);
    let mut pts = Vec::with_capacity(total);
    for p in picks {
        if let Some(Some(jpeg)) = done.remove(&p.0) {
            frames.push(jpeg);
            pts.push(p.0);
        }
    }
    if frames.is_empty() || frames.len() * 2 < total {
        return Err(GenOutcome::Failed(format!(
            "only {} of {total} keyframes decoded",
            frames.len()
        )));
    }
    let n = frames.len();
    Ok((thumbs::encode_mct2(INTERVAL_SECS, &frames, &pts), n))
}

/// What a strip for one file needs, worked out from a keyframe index already in hand (a
/// playing stream's manifest), so pictures can be saved without opening the file again.
/// The checkpoint header is the one `generate` writes for the same file, picks and length.
pub(crate) struct Plan {
    pub file_id: String,
    pub video: TrackId,
    /// Sorted.
    pub picks: Vec<Us>,
    pub header: Vec<u8>,
    framer: Framer,
}

impl Plan {
    /// None when no strip can come from this index: no video, no keyframes, an unknown
    /// codec or a bad id.
    pub fn from_index(
        file_id: &str,
        info: &coreplayer::media::MediaInfo,
        keyframes: &[Us],
        src_len: u64,
    ) -> Option<Plan> {
        if !valid_id(file_id) {
            return None;
        }
        let track = info.of_kind(Kind::Video).next()?;
        let framer = Framer::for_track(track).ok()?;
        let mut kfs = keyframes.to_vec();
        kfs.sort();
        kfs.dedup();
        let picks =
            thumbs::pick_keyframes(&kfs, info.duration, Us::from_secs(INTERVAL_SECS as i64));
        if picks.is_empty() {
            return None;
        }
        Some(Plan {
            header: checkpoint_header(file_id, &picks, src_len),
            file_id: file_id.to_string(),
            video: track.id,
            picks,
            framer,
        })
    }

    /// The pick a keyframe at `pts` stands for (the same tolerance as reading it back).
    pub fn pick_near(&self, pts: Us) -> Option<Us> {
        let i = self.picks.partition_point(|&k| k < pts - SAME_FRAME);
        self.picks
            .get(i)
            .copied()
            .filter(|&k| (k - pts).abs() <= SAME_FRAME)
    }

    /// Keyframe packets (as the container holds them) to JPEGs, one per input in order: None
    /// where a packet didn't parse or decode. None overall when `stop` ended it.
    pub fn decode(
        &self,
        packets: &[&[u8]],
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Option<Vec<Option<Vec<u8>>>> {
        let aus: Vec<Option<Vec<u8>>> =
            packets.iter().map(|p| self.framer.access_unit(p)).collect();
        let inputs: Vec<&[u8]> = aus.iter().filter_map(|a| a.as_deref()).collect();
        let Decoded::Pictures { pictures, .. } = decode(&self.framer, &inputs, timeout, stop)
        else {
            return None;
        };
        let mut pictures = pictures.into_iter();
        Some(
            aus.iter()
                .map(|a| a.as_ref().and_then(|_| pictures.next().flatten()))
                .collect(),
        )
    }

    /// What its checkpoint holds now, when the checkpoint is this plan's.
    pub fn saved(&self, v2_dir: &Path) -> HashMap<i64, Option<Vec<u8>>> {
        let _g = checkpoint_lock();
        load_checkpoint(&part_path(v2_dir, &self.file_id), &self.header).0
    }

    /// Adds pictures to this plan's checkpoint, starting one when there is none. A
    /// checkpoint another run started with other picks or another length is left alone.
    pub fn save(
        &self,
        v2_dir: &Path,
        records: &[(i64, Option<Vec<u8>>)],
    ) -> std::io::Result<HashMap<i64, Option<Vec<u8>>>> {
        append_checkpoint(
            &part_path(v2_dir, &self.file_id),
            &self.header,
            records,
            Append::Join,
        )
    }

    /// When every pick has a record, writes the strip and drops the checkpoint: Some(the
    /// pictures). None while some are missing or when too few decoded (the idle run then
    /// decides, as it always has).
    pub fn finish(&self, v2_dir: &Path) -> Option<usize> {
        let _g = checkpoint_lock();
        let part = part_path(v2_dir, &self.file_id);
        let (mut done, _) = load_checkpoint(&part, &self.header);
        if self.picks.iter().any(|p| !done.contains_key(&p.0)) {
            return None;
        }
        let (bin, frames) = build_strip(&self.picks, &mut done).ok()?;
        write_atomic_private(&strip_path(v2_dir, &self.file_id), &bin).ok()?;
        let _ = std::fs::remove_file(&part);
        Some(frames)
    }
}

/// The main video track's keyframe times, sorted: from the index, or by reading the film's
/// packets when it has none (unless `require_index` forbids a full-file scan).
fn keyframes(
    demux: &mut dyn Demuxer,
    video: TrackId,
    require_index: bool,
    should_yield: &dyn Fn() -> bool,
) -> Result<Vec<Us>, GenOutcome> {
    let mut kfs = demux.keyframes().to_vec();
    if kfs.is_empty() {
        if require_index {
            return Err(GenOutcome::Failed("no keyframe index".into()));
        }
        demux.select(&[video]);
        let mut seen = 0u64;
        loop {
            if seen.is_multiple_of(SCAN_YIELD_EVERY) && should_yield() {
                return Err(GenOutcome::Yielded { done: 0, total: 0 });
            }
            seen += 1;
            match demux.read() {
                Ok(p) if p.track == video && p.key => kfs.push(p.pts),
                Ok(_) => {}
                Err(Error::Eof) => break,
                Err(e) if e.is_transient() => {
                    return Err(GenOutcome::TransientFailed(format!(
                        "scanning for keyframes: {e}"
                    )));
                }
                Err(e) => return Err(GenOutcome::Failed(format!("scanning for keyframes: {e}"))),
            }
        }
    }
    kfs.sort();
    kfs.dedup();
    Ok(kfs)
}

enum ReadStop {
    Yielded,
    Failed(Error),
}

/// Sleeps up to `delay`, returning true at once if `should_yield()` becomes true.
fn wait_retry(delay: Duration, should_yield: &dyn Fn() -> bool) -> bool {
    let until = Instant::now() + delay;
    loop {
        if should_yield() {
            return true;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(POLL));
    }
}

/// Reads one keyframe, retrying transient errors briefly while staying yield-responsive.
fn read_keyframe_with_retry(
    demux: &mut dyn Demuxer,
    at: Us,
    video: TrackId,
    should_yield: &dyn Fn() -> bool,
) -> Result<Option<Vec<u8>>, ReadStop> {
    let mut attempt = 0usize;
    loop {
        match read_keyframe(demux, at, video) {
            Ok(pkt) => return Ok(pkt),
            Err(e) if e.is_transient() && attempt < KEYFRAME_RETRY_DELAYS.len() => {
                let delay = KEYFRAME_RETRY_DELAYS[attempt];
                attempt += 1;
                if wait_retry(delay, should_yield) {
                    return Err(ReadStop::Yielded);
                }
            }
            Err(e) => return Err(ReadStop::Failed(e)),
        }
    }
}

/// The keyframe at `at` (within `SAME_FRAME`), with any packets after it that carry the
/// same picture (a frame split over blocks); None when it isn't found near there.
fn read_keyframe(
    demux: &mut dyn Demuxer,
    at: Us,
    video: TrackId,
) -> coreplayer::Result<Option<Vec<u8>>> {
    demux.seek(at)?;
    let mut found: Option<Packet> = None;
    for _ in 0..FIND_LOOK {
        let p = match demux.read() {
            Ok(p) => p,
            Err(Error::Eof) => break,
            Err(e) => return Err(e),
        };
        if p.track != video {
            continue;
        }
        match &mut found {
            None if p.key && (p.pts - at).abs() <= SAME_FRAME => found = Some(p),
            // Past it: the index pointed at a keyframe the packets don't have.
            None if p.key && p.pts > at + SAME_FRAME => break,
            None => {}
            Some(f) if !p.key && p.pts == f.pts => f.data.extend_from_slice(&p.data),
            Some(_) => break,
        }
    }
    Ok(found.map(|p| p.data))
}

enum Decoded {
    /// One per input, in order: its JPEG, or None when it wouldn't decode.
    Pictures {
        pictures: Vec<Option<Vec<u8>>>,
        batch: usize,
        singles: usize,
    },
    Yielded,
}

/// Decodes `aus` in one ffmpeg run; when the pictures don't add up, one at a time.
fn decode(
    framer: &Framer,
    aus: &[&[u8]],
    timeout: Duration,
    should_yield: &dyn Fn() -> bool,
) -> Decoded {
    if aus.is_empty() {
        return Decoded::Pictures {
            pictures: Vec::new(),
            batch: 0,
            singles: 0,
        };
    }
    if aus.len() > 1 {
        match run_ffmpeg(framer, framer.stream(aus), timeout, should_yield) {
            Run::Yielded => return Decoded::Yielded,
            Run::Done { ok: true, jpegs } if jpegs.len() == aus.len() => {
                return Decoded::Pictures {
                    pictures: jpegs.into_iter().map(Some).collect(),
                    batch: 1,
                    singles: 0,
                }
            }
            Run::Done { .. } | Run::Failed => {}
        }
    }
    let mut pictures = Vec::with_capacity(aus.len());
    for au in aus {
        match run_ffmpeg(framer, framer.stream(&[au]), timeout, should_yield) {
            Run::Yielded => return Decoded::Yielded,
            Run::Done { jpegs, .. } => pictures.push(jpegs.into_iter().next()),
            Run::Failed => pictures.push(None),
        }
    }
    Decoded::Pictures {
        pictures,
        batch: 0,
        singles: aus.len(),
    }
}

enum Run {
    /// ffmpeg ended (`ok`: successfully); the JPEGs it wrote.
    Done {
        ok: bool,
        jpegs: Vec<Vec<u8>>,
    },
    /// It couldn't start, or ran past its time.
    Failed,
    Yielded,
}

/// Runs a polite (lowest priority, one thread) ffmpeg that reads `input` from its stdin as
/// `framer` says and writes 320 px JPEGs, stopping it the moment `should_yield` is true.
fn run_ffmpeg(
    framer: &Framer,
    input: Vec<u8>,
    timeout: Duration,
    should_yield: &dyn Fn() -> bool,
) -> Run {
    if should_yield() {
        return Run::Yielded;
    }
    let mut cmd = thumbs::polite_ffmpeg();
    cmd.args(["-loglevel", "error"])
        .args(framer.input_args())
        .args([
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-vf",
            SCALE,
            "-fps_mode",
            "passthrough",
            "-q:v",
            QUALITY,
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return Run::Failed;
    };
    // Fed and drained on their own threads, so neither pipe can fill and stall the other.
    let feeder = child.stdin.take().map(|mut w| {
        std::thread::spawn(move || {
            // A killed ffmpeg closes the pipe: the write fails, which is fine.
            let _ = w.write_all(&input);
        })
    });
    let reader = child.stdout.take().map(|mut r| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = r.read_to_end(&mut out);
            out
        })
    });
    let started = Instant::now();
    let mut stopped = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {}
            Err(_) => {
                stopped = Some(Run::Failed);
                break None;
            }
        }
        let stop = if should_yield() {
            Some(Run::Yielded)
        } else if started.elapsed() > timeout {
            Some(Run::Failed)
        } else {
            None
        };
        if stop.is_some() {
            stopped = stop;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(POLL);
    };
    if let Some(f) = feeder {
        let _ = f.join();
    }
    let out = reader.and_then(|r| r.join().ok()).unwrap_or_default();
    if let Some(s) = stopped {
        return s;
    }
    Run::Done {
        ok: status.is_some_and(|s| s.success()),
        jpegs: thumbs::split_jpegs(&out),
    }
}

/// How a track's keyframes are handed to ffmpeg.
#[derive(Debug)]
enum Framer {
    /// Parameter sets (start codes) and the NAL length size.
    H264 {
        params: Vec<u8>,
        length_size: usize,
    },
    Hevc {
        params: Vec<u8>,
        length_size: usize,
    },
    Ivf {
        fourcc: [u8; 4],
        width: u16,
        height: u16,
        /// AV1: the av1C's config OBUs (a sequence header).
        av1_config: Option<Vec<u8>>,
    },
    /// The sequence header from the container, put before a picture that lacks one.
    Mpeg2 {
        seq: Vec<u8>,
    },
}

impl Framer {
    fn for_track(t: &Track) -> Result<Framer, String> {
        let (w, h) = t
            .video
            .as_ref()
            .map(|v| (clamp16(v.width), clamp16(v.height)))
            .unwrap_or((0, 0));
        Ok(match t.codec {
            Codec::H264 => {
                let (nals, length_size) = h264_param_sets(&t.private)?;
                Framer::H264 {
                    params: nal::annexb(&nals),
                    length_size,
                }
            }
            Codec::Hevc => {
                let (nals, length_size) = hevc_param_sets(&t.private)?;
                Framer::Hevc {
                    params: nal::annexb(&nals),
                    length_size,
                }
            }
            Codec::Av1 => Framer::Ivf {
                fourcc: *b"AV01",
                width: w,
                height: h,
                av1_config: av1_config_obus(&t.private),
            },
            Codec::Vp9 => Framer::Ivf {
                fourcc: *b"VP90",
                width: w,
                height: h,
                av1_config: None,
            },
            Codec::Mpeg2 => Framer::Mpeg2 {
                seq: t.private.to_vec(),
            },
            ref c => return Err(format!("no thumbnails for {c:?} video")),
        })
    }

    /// ffmpeg's options for reading the stream from its stdin.
    fn input_args(&self) -> &'static [&'static str] {
        match self {
            Framer::H264 { .. } => &["-flags", "low_delay", "-flags2", "+showall", "-f", "h264"],
            Framer::Hevc { .. } => &["-f", "hevc"],
            Framer::Ivf { .. } => &["-f", "ivf"],
            Framer::Mpeg2 { .. } => &["-f", "mpegvideo"],
        }
    }

    /// A keyframe packet as the stream carries it; None when it doesn't parse.
    fn access_unit(&self, pkt: &[u8]) -> Option<Vec<u8>> {
        match self {
            Framer::H264 {
                params,
                length_size,
            } => h264_access_unit(params, pkt, *length_size),
            Framer::Hevc {
                params,
                length_size,
            } => hevc_access_unit(params, pkt, *length_size),
            Framer::Ivf {
                av1_config: Some(cfg),
                ..
            } => av1_temporal_unit(cfg, pkt),
            Framer::Ivf {
                fourcc: [b'A', b'V', b'0', b'1'],
                ..
            } => av1_temporal_unit(&[], pkt),
            Framer::Ivf { .. } => (!pkt.is_empty()).then(|| pkt.to_vec()),
            Framer::Mpeg2 { seq } => {
                if pkt.starts_with(&[0, 0, 1, 0xB3]) || seq.is_empty() {
                    Some(pkt.to_vec())
                } else {
                    Some([seq.as_slice(), pkt].concat())
                }
            }
        }
    }

    /// Access units joined into what ffmpeg reads.
    fn stream(&self, aus: &[&[u8]]) -> Vec<u8> {
        match self {
            Framer::Ivf {
                fourcc,
                width,
                height,
                ..
            } => ivf(*fourcc, *width, *height, aus),
            _ => aus.concat(),
        }
    }
}

fn clamp16(v: u32) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

/// The NAL units of a packet: by `length_size`-byte lengths when they cover it exactly, else
/// by start codes.
fn split_nals(pkt: &[u8], length_size: usize) -> Option<Vec<&[u8]>> {
    let ranges = match nal::split_length_prefixed(pkt, length_size) {
        Some(r) => r,
        None if nal::starts_with_start_code(pkt) => nal::split_annexb(pkt),
        None => return None,
    };
    let nals: Vec<&[u8]> = ranges
        .into_iter()
        .map(|(s, e)| &pkt[s..e])
        .filter(|n| !n.is_empty())
        .collect();
    (!nals.is_empty()).then_some(nals)
}

fn join_annexb(params: &[u8], nals: &[&[u8]]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(params.len() + nals.iter().map(|n| n.len() + 4).sum::<usize>());
    out.extend_from_slice(params);
    for n in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(n);
    }
    out
}

/// SPS/PPS and the NAL length size from an H.264 track's setup bytes: an avcC record, or
/// start-code NAL units (length size 4 assumed for the packets, which may be either).
fn h264_param_sets(private: &[u8]) -> Result<(Vec<Vec<u8>>, usize), String> {
    if private.is_empty() {
        return Ok((Vec::new(), 4));
    }
    if nal::starts_with_start_code(private) {
        return Ok((annexb_nals(private), 4));
    }
    let avc = nal::parse_avcc(private).map_err(|e| e.to_string())?;
    let mut nals = avc.sps;
    nals.extend(avc.pps);
    Ok((nals, avc.length_size))
}

/// VPS/SPS/PPS (and prefix SEI) and the NAL length size from an HEVC track's setup bytes.
fn hevc_param_sets(private: &[u8]) -> Result<(Vec<Vec<u8>>, usize), String> {
    if private.is_empty() {
        return Ok((Vec::new(), 4));
    }
    if nal::starts_with_start_code(private) {
        return Ok((annexb_nals(private), 4));
    }
    let hvc = nal::parse_hvcc(private).map_err(|e| e.to_string())?;
    Ok((hvc.nals, hvc.length_size))
}

fn annexb_nals(b: &[u8]) -> Vec<Vec<u8>> {
    nal::split_annexb(b)
        .into_iter()
        .filter(|(s, e)| e > s)
        .map(|(s, e)| b[s..e].to_vec())
        .collect()
}

/// An H.264 keyframe in start codes, its parameter sets first.
fn h264_access_unit(params: &[u8], pkt: &[u8], length_size: usize) -> Option<Vec<u8>> {
    Some(join_annexb(params, &split_nals(pkt, length_size)?))
}

const HEVC_RASL_N: u8 = 8;
const HEVC_RASL_R: u8 = 9;
const HEVC_BLA_W_LP: u8 = 16;
const HEVC_CRA: u8 = 21;

fn hevc_type(nal: &[u8]) -> u8 {
    (nal[0] >> 1) & 0x3F
}

/// An HEVC keyframe in start codes, its parameter sets first, made to decode alone: a CRA
/// becomes BLA_W_LP (same slice syntax; the decoder then expects nothing before it) and RASL
/// pictures go.
fn hevc_access_unit(params: &[u8], pkt: &[u8], length_size: usize) -> Option<Vec<u8>> {
    let nals = split_nals(pkt, length_size)?;
    let mut owned: Vec<Vec<u8>> = Vec::with_capacity(nals.len());
    for n in nals {
        if n.len() < 2 {
            continue;
        }
        match hevc_type(n) {
            HEVC_RASL_N | HEVC_RASL_R => continue,
            HEVC_CRA => {
                let mut v = n.to_vec();
                v[0] = (v[0] & 0x81) | (HEVC_BLA_W_LP << 1);
                owned.push(v);
            }
            _ => owned.push(n.to_vec()),
        }
    }
    let refs: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
    (!refs.is_empty()).then(|| join_annexb(params, &refs))
}

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;
const TEMPORAL_DELIMITER: [u8; 2] = [(OBU_TEMPORAL_DELIMITER << 3) | 0x02, 0];

/// The config OBUs of an av1C record (4 bytes, then OBUs), when it has any.
fn av1_config_obus(private: &[u8]) -> Option<Vec<u8>> {
    (private.len() > 4 && private[0] == 0x81).then(|| private[4..].to_vec())
}

/// The OBUs of `data` as (type, start, end); None when they don't parse.
fn av1_obus(data: &[u8]) -> Option<Vec<(u8, usize, usize)>> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < data.len() {
        let h = data[p];
        let kind = (h >> 3) & 0x0F;
        let ext = h & 0x04 != 0;
        let has_size = h & 0x02 != 0;
        let mut q = p + 1 + usize::from(ext);
        let end = if has_size {
            let mut size = 0u64;
            let mut i = 0;
            loop {
                let b = *data.get(q)?;
                size |= u64::from(b & 0x7F) << (7 * i);
                q += 1;
                i += 1;
                if b & 0x80 == 0 {
                    break;
                }
                if i == 8 {
                    return None;
                }
            }
            q.checked_add(usize::try_from(size).ok()?)?
        } else {
            data.len()
        };
        if end > data.len() || q > end {
            return None;
        }
        out.push((kind, p, end));
        p = end;
    }
    Some(out)
}

/// An AV1 keyframe as a full temporal unit: a temporal delimiter, the sequence header (from
/// `config` when the packet has none), then the packet's OBUs.
fn av1_temporal_unit(config: &[u8], pkt: &[u8]) -> Option<Vec<u8>> {
    let obus = av1_obus(pkt)?;
    let mut out = Vec::with_capacity(pkt.len() + config.len() + 2);
    out.extend_from_slice(&TEMPORAL_DELIMITER);
    if !obus.iter().any(|o| o.0 == OBU_SEQUENCE_HEADER) {
        out.extend_from_slice(config);
    }
    for (kind, s, e) in obus {
        if kind != OBU_TEMPORAL_DELIMITER {
            out.extend_from_slice(&pkt[s..e]);
        }
    }
    Some(out)
}

/// Frames in an IVF file (32-byte header, then 12 bytes before each frame), at 25 a second.
fn ivf(fourcc: [u8; 4], width: u16, height: u16, frames: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + frames.iter().map(|f| f.len() + 12).sum::<usize>());
    out.extend_from_slice(b"DKIF");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&fourcc);
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&25u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for (i, f) in frames.iter().enumerate() {
        out.extend_from_slice(&(f.len() as u32).to_le_bytes());
        out.extend_from_slice(&(i as u64).to_le_bytes());
        out.extend_from_slice(f);
    }
    out
}

// ---- Strips -------------------------------------------------------------------------------

/// What a strip's header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StripHeader {
    /// 1 (`MCT1`) or 2 (`MCT2`, with each picture's time).
    pub version: u8,
    pub interval_secs: i32,
    pub frames: usize,
}

/// The header of an `MCT1`/`MCT2` strip's first 12 bytes; None when it isn't one.
pub fn read_strip_header(bin: &[u8]) -> Option<StripHeader> {
    let version = match bin.get(..4)? {
        b"MCT1" => 1,
        b"MCT2" => 2,
        _ => return None,
    };
    let interval_secs = i32::from_be_bytes(bin.get(4..8)?.try_into().ok()?);
    let n = i32::from_be_bytes(bin.get(8..12)?.try_into().ok()?);
    (n > 0).then_some(StripHeader {
        version,
        interval_secs,
        frames: n as usize,
    })
}

/// The header of the strip at `path` (reads 12 bytes), for `/api/v1/thumbs/{id}`.
pub fn read_mct2_header(path: &Path) -> Option<StripHeader> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut hdr = [0u8; 12];
    f.read_exact(&mut hdr).ok()?;
    read_strip_header(&hdr)
}

/// An `MCT2` strip as `MCT1` for apps that only read that (an `MCT1` one comes back as it
/// is); None when it isn't a whole strip.
pub fn mct2_to_mct1(mct2: &[u8]) -> Option<Vec<u8>> {
    thumbs::as_mct1(mct2)
}

// ---- Checkpoints --------------------------------------------------------------------------

fn picks_hash(picks: &[Us]) -> u64 {
    // FNV-1a: stable across builds, unlike `DefaultHasher`.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in picks {
        for b in p.0.to_be_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

fn checkpoint_header(file_id: &str, picks: &[Us], src_len: u64) -> Vec<u8> {
    let id = &file_id.as_bytes()[..file_id.len().min(u16::MAX as usize)];
    let mut h = Vec::with_capacity(PART_FIXED_LEN + id.len());
    h.extend_from_slice(PART_MAGIC);
    h.extend_from_slice(&(picks.len() as u32).to_be_bytes());
    h.extend_from_slice(&picks_hash(picks).to_be_bytes());
    h.extend_from_slice(&src_len.to_be_bytes());
    h.extend_from_slice(&(id.len() as u16).to_be_bytes());
    h.extend_from_slice(id);
    h
}

/// The records after `header_len` bytes: each keyframe's picture (None: none), and how many
/// bytes hold whole records.
fn parse_records(bin: &[u8], header_len: usize) -> (HashMap<i64, Option<Vec<u8>>>, usize) {
    let mut out = HashMap::new();
    let mut pos = header_len;
    while pos + 12 <= bin.len() {
        let pts = i64::from_be_bytes(bin[pos..pos + 8].try_into().unwrap());
        let len = u32::from_be_bytes(bin[pos + 8..pos + 12].try_into().unwrap()) as usize;
        let Some(end) = (pos + 12).checked_add(len).filter(|&e| e <= bin.len()) else {
            break;
        };
        out.insert(pts, (len > 0).then(|| bin[pos + 12..end].to_vec()));
        pos = end;
    }
    (out, pos)
}

/// What a checkpoint holds when its header is exactly `header`; else nothing.
fn load_checkpoint(path: &Path, header: &[u8]) -> (HashMap<i64, Option<Vec<u8>>>, u64) {
    match std::fs::read(path) {
        Ok(bin) if bin.starts_with(header) => {
            let (map, valid) = parse_records(&bin, header.len());
            (map, valid as u64)
        }
        _ => (HashMap::new(), 0),
    }
}

/// Summary of a resumable `MCK2` checkpoint on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointInfo {
    /// Total keyframe records written (including empty decodes).
    pub done: usize,
    /// Planned keyframes in this strip.
    pub total: usize,
    /// Nonempty JPEG frames currently usable for partial scrub previews.
    pub frames: usize,
    /// Latest decoded frame time (ms), when at least one nonempty frame exists.
    pub last_pts_ms: Option<i64>,
    /// File modification timestamp (unix seconds), when readable.
    pub modified_unix: Option<i64>,
}

/// Inspects an `MCK2` checkpoint file for `file_id` (or any valid `MCK2` if `file_id` is None).
pub fn checkpoint_info(path: &Path, expected_id: Option<&str>) -> Option<(String, CheckpointInfo)> {
    let bin = std::fs::read(path).ok()?;
    if bin.len() < PART_FIXED_LEN || &bin[..4] != PART_MAGIC {
        return None;
    }
    let total = u32::from_be_bytes(bin[4..8].try_into().ok()?) as usize;
    let id_len = u16::from_be_bytes(bin[24..26].try_into().ok()?) as usize;
    let id_bytes = bin.get(PART_FIXED_LEN..PART_FIXED_LEN + id_len)?;
    let file_id = std::str::from_utf8(id_bytes).ok()?.to_string();
    if let Some(want) = expected_id {
        if file_id != want {
            return None;
        }
    }
    let (records, _) = parse_records(&bin, PART_FIXED_LEN + id_len);
    let mut frames = 0usize;
    let mut last_pts: Option<i64> = None;
    for (pts, jpeg) in &records {
        if jpeg.is_some() {
            frames += 1;
            last_pts = Some(last_pts.map_or(*pts, |m| m.max(*pts)));
        }
    }
    let modified_unix = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);
    Some((
        file_id,
        CheckpointInfo {
            done: records.len(),
            total,
            frames,
            last_pts_ms: last_pts.map(|p| p / 1000),
            modified_unix,
        },
    ))
}

/// Builds a valid partial `MCT2` strip from a resumable `MCK2` checkpoint, using only
/// completed nonempty JPEG records already on disk. Zero network/CPU impact on playback.
pub fn partial_strip(path: &Path, file_id: &str) -> Option<(Vec<u8>, usize)> {
    let bin = std::fs::read(path).ok()?;
    if bin.len() < PART_FIXED_LEN || &bin[..4] != PART_MAGIC {
        return None;
    }
    let id_len = u16::from_be_bytes(bin[24..26].try_into().ok()?) as usize;
    let id = bin.get(PART_FIXED_LEN..PART_FIXED_LEN + id_len)?;
    if id != file_id.as_bytes() {
        return None;
    }
    let (records, _) = parse_records(&bin, PART_FIXED_LEN + id_len);
    let mut pairs: Vec<(i64, Vec<u8>)> = records
        .into_iter()
        .filter_map(|(pts, jpeg)| jpeg.map(|j| (pts, j)))
        .collect();
    if pairs.is_empty() {
        return None;
    }
    pairs.sort_by_key(|(pts, _)| *pts);
    let count = pairs.len();
    let (pts, frames): (Vec<i64>, Vec<Vec<u8>>) = pairs.into_iter().unzip();
    Some((thumbs::encode_mct2(INTERVAL_SECS, &frames, &pts), count))
}

/// How far a checkpoint for `file_id` got: (keyframes done, keyframes picked).
pub fn checkpoint_progress(path: &Path, file_id: &str) -> Option<(usize, usize)> {
    checkpoint_info(path, Some(file_id)).map(|(_, info)| (info.done, info.total))
}

/// Every change to any checkpoint (the idle run's and playback's) happens under this lock,
/// so two writers never interleave records or cut each other's off.
fn checkpoint_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// Who is appending, which decides what happens to a checkpoint with another header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Append {
    /// The idle run, which read the file itself: it starts the checkpoint afresh.
    Owner,
    /// Playback: it adds to a matching checkpoint or starts a missing one, and otherwise
    /// leaves the file alone.
    Join,
}

/// Appends whole records after the checkpoint's last whole record (a record cut short by a
/// crash is cut off first) and returns everything it then holds. A new checkpoint is written
/// whole under a temporary name, so a reader never sees half a header.
fn append_checkpoint(
    path: &Path,
    header: &[u8],
    records: &[(i64, Option<Vec<u8>>)],
    who: Append,
) -> std::io::Result<HashMap<i64, Option<Vec<u8>>>> {
    let mut buf = Vec::new();
    for (pts, jpeg) in records {
        buf.extend_from_slice(&pts.to_be_bytes());
        let body = jpeg.as_deref().unwrap_or(&[]);
        buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
        buf.extend_from_slice(body);
    }
    let _g = checkpoint_lock();
    let existing = match std::fs::read(path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    match existing {
        Some(bin) if bin.starts_with(header) => {
            let (mut map, valid) = parse_records(&bin, header.len());
            let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
            f.set_len(valid as u64)?;
            f.seek(SeekFrom::Start(valid as u64))?;
            f.write_all(&buf)?;
            f.flush()?;
            for (pts, jpeg) in records {
                map.insert(*pts, jpeg.clone());
            }
            Ok(map)
        }
        Some(_) if who == Append::Join => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "another run's checkpoint",
        )),
        // The strip is made: nothing to add to.
        None if who == Append::Join && path.with_extension("bin").is_file() => Err(
            std::io::Error::new(std::io::ErrorKind::AlreadyExists, "the strip is made"),
        ),
        _ => {
            write_atomic_private(path, &[header, &buf].concat())?;
            Ok(records.iter().cloned().collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreplayer::io::FileSource;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn test_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "thumbs-v2-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn file_src(path: &Path) -> Source {
        Arc::new(FileSource::open(path.to_str().unwrap()).unwrap())
    }

    #[test]
    fn clip_generates_mct2_strip_and_rejects_bad_ids() {
        assert!(valid_id("tb-12345_abc.mkv"));
        assert!(!valid_id("../evil") && !valid_id("a/b") && !valid_id(""));
        if !audio_decode::available() {
            return;
        }
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/clip.mkv");
        let g = generate_strip(file_src(&clip), "clip", None, &Options::default(), &|| {
            false
        })
        .expect("a strip");
        let s = thumbs::decode(&g.bin).expect("a whole strip");
        assert_eq!(s.interval_secs, 10);
        assert_eq!(g.frames, g.picked);
        assert_eq!((g.batch_runs, g.single_runs), (1, 0));
    }

    #[test]
    fn two_writers_appending_at_once_keep_every_whole_record() {
        let dir = test_dir("two_writers");
        let part = part_path(&dir, "f1");
        let picks: Vec<Us> = (0..100).map(|i| Us::from_secs(i * 10)).collect();
        let header = checkpoint_header("f1", &picks, 1234);
        std::thread::scope(|s| {
            for (who, start) in [(Append::Owner, 0usize), (Append::Join, 1)] {
                let (part, header, picks) = (&part, &header, &picks);
                s.spawn(move || {
                    for i in (start..picks.len()).step_by(2) {
                        let jpeg = vec![i as u8; 1 + (i * 37) % 1000];
                        append_checkpoint(part, header, &[(picks[i].0, Some(jpeg))], who).unwrap();
                    }
                });
            }
        });
        let (map, valid) = load_checkpoint(&part, &header);
        assert_eq!(map.len(), picks.len());
        assert_eq!(valid, std::fs::metadata(&part).unwrap().len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_64_of_690_checkpoint_reports_progress_and_builds_partial_mct2_strip() {
        let dir = test_dir("cp64_690");
        let file_id = "synthetic_film_64_690";
        let picks: Vec<Us> = (0..690).map(|i| Us::from_secs(i * 10)).collect();
        let hdr = checkpoint_header(file_id, &picks, 45_000_000_000);
        let cp = part_path(&dir, file_id);
        let recs: Vec<(i64, Option<Vec<u8>>)> = (0..64)
            .map(|i| (picks[i].0, Some(vec![0xFF, 0xD8, i as u8, 0xFF, 0xD9])))
            .collect();
        append_checkpoint(&cp, &hdr, &recs, Append::Owner).unwrap();
        let mut f = std::fs::OpenOptions::new().append(true).open(&cp).unwrap();
        f.write_all(&[0u8; 10]).unwrap();
        drop(f);

        let (seen_id, info) = checkpoint_info(&cp, Some(file_id)).unwrap();
        assert_eq!(seen_id, file_id);
        assert_eq!((info.done, info.total, info.frames), (64, 690, 64));
        let (mct2, count) = partial_strip(&cp, file_id).unwrap();
        assert_eq!(count, 64);
        assert_eq!(thumbs::decode(&mct2).unwrap().frames.len(), 64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FlakySource {
        inner: Source,
        skip_reads: usize,
        seen: AtomicUsize,
        remaining_fails: AtomicUsize,
        hits: AtomicUsize,
    }

    impl coreplayer::io::ByteSource for FlakySource {
        fn len(&self) -> Option<u64> {
            self.inner.len()
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> coreplayer::Result<usize> {
            let n = self.seen.fetch_add(1, Ordering::SeqCst);
            if n >= self.skip_reads {
                let left = self.remaining_fails.load(Ordering::SeqCst);
                if left > 0 {
                    if left != usize::MAX {
                        self.remaining_fails.fetch_sub(1, Ordering::SeqCst);
                    }
                    self.hits.fetch_add(1, Ordering::SeqCst);
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "simulated cloud read timeout (os error 11)",
                    )));
                }
            }
            self.inner.read_at(offset, buf)
        }
    }

    fn open_read_count(clip: &Path, chunk: usize) -> usize {
        let probe = Arc::new(FlakySource {
            inner: file_src(clip),
            skip_reads: usize::MAX,
            seen: AtomicUsize::new(0),
            remaining_fails: AtomicUsize::new(0),
            hits: AtomicUsize::new(0),
        });
        let d = coreplayer::container::open_with_chunk(probe.clone(), chunk).unwrap();
        assert!(!d.keyframes().is_empty());
        probe.seen.load(Ordering::SeqCst)
    }

    #[test]
    fn transient_keyframe_read_error_retries_and_finishes_strip() {
        if !audio_decode::available() {
            return;
        }
        let dir = test_dir("transient_retry");
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/clip.mkv");
        let chunk = 4096;
        let open_reads = open_read_count(&clip, chunk);
        let flaky = Arc::new(FlakySource {
            inner: file_src(&clip),
            skip_reads: open_reads + 1,
            seen: AtomicUsize::new(0),
            remaining_fails: AtomicUsize::new(2),
            hits: AtomicUsize::new(0),
        });
        let opts = Options {
            chunk,
            require_index: true,
            ..Options::default()
        };
        let out = generate(flaky.clone(), "flaky_ok", &dir, &opts, &|| false);
        assert!(matches!(out, GenOutcome::Done { frames } if frames > 0));
        assert_eq!(flaky.hits.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistent_transient_error_saves_partial_batch_and_returns_transient_failed() {
        if !audio_decode::available() {
            return;
        }
        let dir = test_dir("transient_partial");
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/clip.mkv");
        let chunk = 4096;
        let open_reads = open_read_count(&clip, chunk);
        let flaky = Arc::new(FlakySource {
            inner: file_src(&clip),
            skip_reads: open_reads + 1,
            seen: AtomicUsize::new(0),
            remaining_fails: AtomicUsize::new(usize::MAX),
            hits: AtomicUsize::new(0),
        });
        let opts = Options {
            batch_size: 64,
            chunk,
            require_index: true,
            ..Options::default()
        };
        let out = generate(flaky, "flaky_part", &dir, &opts, &|| false);
        assert!(matches!(out, GenOutcome::TransientFailed(_)));
        let cp = part_path(&dir, "flaky_part");
        let (_, info) = checkpoint_info(&cp, Some("flaky_part")).expect("partial checkpoint saved");
        assert!(info.frames > 0 && info.done < info.total);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
