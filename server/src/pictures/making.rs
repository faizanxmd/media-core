//! Makes a film's scrub strip from its bytes, on disk or at TorBox: opens the film, chooses
//! a key picture about every ten seconds, reads only those, and has them decoded.
//!
//! The pictures are saved after each batch (`unfinished`), so it can stop whenever it is in
//! the way (`stop`) and carry on later. A picture every two minutes comes first, then the
//! ones in between, so the scrub bar soon has something everywhere.

use crate::pictures::decoding::Decoder;
use crate::pictures::strip::{self, strip_path, INTERVAL_SECS};
use crate::pictures::unfinished::{self, part_path, By, Pictures, Unfinished};
use crate::playing::audio_decode;
use shared::bytes::Source;
use shared::container::Demuxer;
use shared::media::{Kind, MediaInfo, Packet, TrackId};
use shared::{Error, Us};
use std::path::Path;
use std::time::{Duration, Instant};
use streaming::rough_first;

/// Pictures decoded per ffmpeg run.
pub const BATCH: usize = 16;
/// How much a seek reads: enough for a key picture or two.
pub const OPEN_CHUNK: usize = 256 * 1024;
/// A key picture read after a seek must be this close to the one asked for.
const SAME_FRAME: Us = Us(5_000);
/// Packets read after a seek looking for the key picture before giving up on it.
const FIND_LOOK: usize = 2048;
/// While scanning a film without an index, `stop` is asked every this many packets.
const SCAN_STOP_EVERY: u64 = 64;
/// Pictures already read wait this long at most for the rest of their batch.
const LINGER: Duration = Duration::from_secs(5);

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The strip is in its place. `runs`: how often ffmpeg ran for it.
    Done { pictures: usize, runs: usize },
    /// Told to stop; what is made is kept.
    Stopped,
    /// The film stopped coming. What is made is kept, and it is worth trying again soon.
    Cut(String),
    /// No strip can be made (no video, unknown codec, no ffmpeg, too few pictures).
    Failed(String),
}

/// Makes `file_id`'s strip, `batch` pictures at a time, carrying on from what is there.
/// `stop` is asked before opening, between pictures and batches, and while ffmpeg runs.
pub fn make(
    film: Source,
    file_id: &str,
    v2_dir: &Path,
    batch: usize,
    stop: &dyn Fn() -> bool,
) -> Outcome {
    if stop() {
        return Outcome::Stopped;
    }
    if !audio_decode::available() {
        return Outcome::Failed("ffmpeg isn't available".into());
    }
    work(film, file_id, v2_dir, batch, stop).unwrap_or_else(|ended| ended)
}

fn work(
    film: Source,
    file_id: &str,
    v2_dir: &Path,
    batch: usize,
    stop: &dyn Fn() -> bool,
) -> Result<Outcome, Outcome> {
    let failed = |what: &str, e: Error| {
        let why = format!("{what}: {e}");
        if e.is_transient() {
            Outcome::Cut(why)
        } else {
            Outcome::Failed(why)
        }
    };
    let film_len = film.len().unwrap_or(0);
    let mut film =
        shared::container::open_with_chunk(film, OPEN_CHUNK).map_err(|e| failed("opening", e))?;
    let keyframes = keyframes(film.as_mut(), stop)?;
    let plan = Plan::new(v2_dir, file_id, film.info(), &keyframes, film_len);
    let plan = plan.map_err(Outcome::Failed)?;
    film.select(&[plan.video]);
    let order = rough_first(plan.picks.len());
    let mut done = plan.unfinished.pictures();
    let mut runs = 0;
    loop {
        // Chosen afresh each time: playback may have saved some meanwhile.
        let left = order.iter().map(|&i| plan.picks[i]);
        let left = left.filter(|p| !done.contains_key(&p.0));
        let next: Vec<Us> = left.take(batch).collect();
        if next.is_empty() {
            break;
        }
        let mut packets = Vec::with_capacity(next.len());
        let reading = Instant::now();
        for &at in &next {
            if !packets.is_empty() && reading.elapsed() > LINGER {
                break;
            }
            if stop() {
                return Err(Outcome::Stopped);
            }
            let packet = read_keyframe(film.as_mut(), at, plan.video);
            packets.push(packet.map_err(|e| failed("reading a keyframe", e))?);
        }
        let decoded = plan.decoder.jpegs(&packets, stop);
        let decoded = decoded.ok_or(Outcome::Stopped)?;
        runs += decoded.runs;
        let new: Pictures = next.iter().map(|p| p.0).zip(decoded.jpegs).collect();
        // A disk that won't take them must not lose this run's work.
        done.extend(plan.unfinished.add(&new, By::Worker).unwrap_or(new));
    }
    let Some((bin, pictures)) = plan.strip(done) else {
        plan.unfinished.throw_away();
        return Err(Outcome::Failed("too few keyframes decoded".into()));
    };
    let saved = plan.unfinished.finish(&bin);
    saved.map_err(|e| Outcome::Failed(format!("writing the strip: {e}")))?;
    Ok(Outcome::Done { pictures, runs })
}

/// Which pictures a film's strip has, and what is needed to make them.
pub struct Plan {
    pub video: TrackId,
    /// The times of the chosen key pictures, sorted.
    pub picks: Vec<Us>,
    pub decoder: Decoder,
    pub unfinished: Unfinished,
}

impl Plan {
    /// Says why when no strip can be made: no video, no key pictures, an unknown codec or a
    /// bad id.
    pub fn new(
        v2_dir: &Path,
        file_id: &str,
        info: &MediaInfo,
        keyframes: &[Us],
        film_len: u64,
    ) -> Result<Plan, String> {
        if !plain_name(file_id) {
            return Err(format!("not a usable file id: {file_id:?}"));
        }
        let video = info.of_kind(Kind::Video).next().ok_or("no video track")?;
        let mut keyframes = keyframes.to_vec();
        keyframes.sort();
        keyframes.dedup();
        let every = Us::from_secs(INTERVAL_SECS as i64);
        let picks = pick(&keyframes, info.duration, every);
        if picks.is_empty() {
            return Err("no keyframes".into());
        }
        Ok(Plan {
            video: video.id,
            decoder: Decoder::for_track(video)?,
            unfinished: Unfinished::new(v2_dir, file_id, &picks, film_len),
            picks,
        })
    }

    /// The pick a key picture at `time` stands for.
    pub fn pick_near(&self, time: Us) -> Option<Us> {
        let i = self.picks.partition_point(|&k| k < time - SAME_FRAME);
        let pick = self.picks.get(i).copied();
        pick.filter(|&k| (k - time).abs() <= SAME_FRAME)
    }

    pub fn complete(&self, done: &Pictures) -> bool {
        self.picks.iter().all(|p| done.contains_key(&p.0))
    }

    /// The finished strip and how many pictures it has; None when most places gave none.
    pub fn strip(&self, done: Pictures) -> Option<(Vec<u8>, usize)> {
        let pictures = unfinished::shown(done);
        let enough = !pictures.is_empty() && pictures.len() * 2 >= self.picks.len();
        enough.then(|| (strip::write(&pictures), pictures.len()))
    }
}

/// Removes a film's strip, finished or not.
pub fn remove(v2_dir: &Path, file_id: &str) {
    if plain_name(file_id) {
        let _ = std::fs::remove_file(strip_path(v2_dir, file_id));
        let _ = std::fs::remove_file(part_path(v2_dir, file_id));
    }
}

/// A file id is used as a file name: letters, digits, `-`, `_` and `.`, not starting with a
/// dot.
fn plain_name(id: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    !id.is_empty() && id.len() <= 200 && !id.starts_with('.') && id.bytes().all(plain)
}

/// The key picture nearest each `interval` point from 0 through the film (the earlier one on
/// a tie), each once. `keyframes` is sorted.
fn pick(keyframes: &[Us], duration: Option<Us>, interval: Us) -> Vec<Us> {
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

/// The film's key pictures: from its index, or by reading all its packets when it has none.
fn keyframes(film: &mut dyn Demuxer, stop: &dyn Fn() -> bool) -> Result<Vec<Us>, Outcome> {
    let video = film.info().of_kind(Kind::Video).next().map(|t| t.id);
    let mut found = film.keyframes().to_vec();
    let Some(video) = video.filter(|_| found.is_empty()) else {
        return Ok(found);
    };
    film.select(&[video]);
    let mut seen = 0u64;
    loop {
        if seen.is_multiple_of(SCAN_STOP_EVERY) && stop() {
            return Err(Outcome::Stopped);
        }
        seen += 1;
        match film.read() {
            Ok(p) if p.track == video && p.key => found.push(p.pts),
            Ok(_) => {}
            Err(Error::Eof) => return Ok(found),
            Err(e) => return Err(Outcome::Failed(format!("scanning for keyframes: {e}"))),
        }
    }
}

/// The key picture at `at` (within `SAME_FRAME`), with any packets after it that carry the
/// same picture (a frame split over blocks); None when it isn't found near there.
fn read_keyframe(
    film: &mut dyn Demuxer,
    at: Us,
    video: TrackId,
) -> shared::Result<Option<Vec<u8>>> {
    film.seek(at)?;
    let mut found: Option<Packet> = None;
    for _ in 0..FIND_LOOK {
        let p = match film.read() {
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

/// What ffmpeg says of the black bars around the key picture nearest `at`. None for a film
/// without an index.
pub fn black_bars_at(film: &mut dyn Demuxer, at: Us) -> Option<String> {
    let track = film.info().of_kind(Kind::Video).next()?.clone();
    let decoder = Decoder::for_track(&track).ok()?;
    let near = film.keyframes().iter().copied();
    let nearest = near.min_by_key(|k| (*k - at).abs())?;
    film.select(&[track.id]);
    decoder.black_bars(&read_keyframe(film, nearest, track.id).ok()??)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::pictures::decoding::tests::is_cra;
    use shared::bytes::{ByteSource, FileSource, SourceStats};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn file_ids_must_be_plain_names() {
        assert!(plain_name("tb-12345_abc.mkv"));
        for bad in ["", ".hidden", "../x", "a/b", "a\\b", "a b", "ü"] {
            assert!(!plain_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_key_picture_nearest_every_ten_seconds_is_chosen_once() {
        let s = |v: &[i64]| v.iter().map(|&ms| Us::from_ms(ms)).collect::<Vec<_>>();
        let kfs = s(&[0, 4_000, 8_005, 12_500, 21_000, 22_000, 40_000]);
        assert_eq!(
            pick(&kfs, Some(Us::from_secs(45)), Us::from_secs(10)),
            s(&[0, 8_005, 21_000, 22_000, 40_000])
        );
    }

    pub(crate) fn test_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "pictures-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Makes a test film with ffmpeg's test pattern; None when this ffmpeg can't.
    fn synth(
        dir: &Path,
        name: &str,
        secs: u32,
        size: &str,
        fps: u32,
        codec: &[&str],
    ) -> Option<PathBuf> {
        let out = dir.join(name);
        let ok = Command::new(audio_decode::ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg(format!("testsrc2=size={size}:rate={fps}"))
            .args(["-t", &secs.to_string()])
            .args(codec)
            .arg(&out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ok.then_some(out)
    }

    /// A source that counts the bytes read from it.
    struct Counting {
        inner: FileSource,
        read: AtomicU64,
    }

    impl ByteSource for Counting {
        fn len(&self) -> Option<u64> {
            self.inner.len()
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> shared::Result<usize> {
            let n = self.inner.read_at(offset, buf)?;
            self.read.fetch_add(n as u64, Ordering::Relaxed);
            Ok(n)
        }
        fn stats(&self) -> SourceStats {
            self.inner.stats()
        }
    }

    fn counting(path: &Path) -> Arc<Counting> {
        Arc::new(Counting {
            inner: FileSource::open(path.to_str().unwrap()).unwrap(),
            read: AtomicU64::new(0),
        })
    }

    fn file_src(path: &Path) -> Source {
        Arc::new(FileSource::open(path.to_str().unwrap()).unwrap())
    }

    /// The key pictures a strip of `path` should have.
    fn expected_picks(path: &Path) -> Vec<i64> {
        let demux = shared::container::open(file_src(path)).unwrap();
        let mut kfs = demux.keyframes().to_vec();
        kfs.sort();
        kfs.dedup();
        assert!(!kfs.is_empty(), "the test film has an index");
        pick(&kfs, demux.info().duration, Us::from_secs(10))
            .iter()
            .map(|k| k.0)
            .collect()
    }

    /// A JPEG's (width, height), from its first SOF marker.
    fn jpeg_size(j: &[u8]) -> Option<(u16, u16)> {
        let mut i = 2;
        while i + 9 < j.len() {
            if j[i] != 0xFF {
                return None;
            }
            let m = j[i + 1];
            let len = u16::from_be_bytes([j[i + 2], j[i + 3]]) as usize;
            if (0xC0..=0xC3).contains(&m) {
                let h = u16::from_be_bytes([j[i + 5], j[i + 6]]);
                let w = u16::from_be_bytes([j[i + 7], j[i + 8]]);
                return Some((w, h));
            }
            i += 2 + len;
        }
        None
    }

    /// Makes `film`'s strip and reads it back: its times, and how often ffmpeg ran.
    fn made(film: &Path, id: &str, dir: &Path, batch: usize) -> (Vec<i64>, usize) {
        let end = make(file_src(film), id, dir, batch, &|| false);
        let Outcome::Done { pictures, runs } = end else {
            panic!("{end:?}");
        };
        let bin = std::fs::read(strip_path(dir, id)).unwrap();
        let strip = strip::read(&bin).expect("a whole strip");
        assert_eq!(strip.len(), pictures);
        for (_, jpeg) in &strip {
            assert!(jpeg.starts_with(&[0xFF, 0xD8]) && jpeg.ends_with(&[0xFF, 0xD9]));
            assert_eq!(jpeg_size(jpeg).map(|s| s.0), Some(320), "320 px wide");
        }
        assert!(!part_path(dir, id).exists());
        (strip.iter().map(|p| p.0).collect(), runs)
    }

    fn ffmpeg_or_skip() -> bool {
        if audio_decode::available() {
            true
        } else {
            eprintln!("no ffmpeg: skipped");
            false
        }
    }

    #[test]
    fn an_h264_mp4_reads_only_its_picked_keyframes() {
        if !ffmpeg_or_skip() {
            return;
        }
        let dir = test_dir("h264");
        // About 15 MB: big next to the few hundred KB around each picked keyframe.
        let Some(film) = synth(
            &dir,
            "film.mp4",
            62,
            "640x360",
            10,
            &[
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "4",
                "-g",
                "10",
                "-bf",
                "2",
            ],
        ) else {
            eprintln!("no libx264: skipped");
            return;
        };
        let want = expected_picks(&film);
        assert_eq!(want.len(), 7);
        let src = counting(&film);
        let len = src.len().unwrap();
        let out = make(src.clone(), "f1", &dir, BATCH, &|| false);
        assert!(matches!(out, Outcome::Done { pictures: 7, .. }), "{out:?}");
        let read = src.read.load(Ordering::Relaxed);
        assert!(
            read * 3 < len,
            "read {read} of {len} bytes: more than the keyframes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hevc_open_gop_cra_keyframes_decode_one_batch() {
        if !ffmpeg_or_skip() {
            return;
        }
        let dir = test_dir("hevc");
        let Some(film) = synth(
            &dir,
            "film.mkv",
            33,
            "192x108",
            10,
            &[
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-x265-params",
                "keyint=20:min-keyint=20:open-gop=1:scenecut=0:bframes=3:log-level=error",
            ],
        ) else {
            eprintln!("no libx265: skipped");
            return;
        };
        // Its key pictures really are CRAs.
        let mut demux = shared::container::open(file_src(&film)).unwrap();
        let t = demux.info().of_kind(Kind::Video).next().cloned().unwrap();
        demux.select(&[t.id]);
        let packet = read_keyframe(demux.as_mut(), Us::from_secs(10), t.id);
        assert!(is_cra(&t, &packet.unwrap().unwrap()));
        // One batch did it: nothing had to be decoded again.
        assert_eq!(made(&film, "f1", &dir, BATCH), (expected_picks(&film), 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vp9_and_av1_keyframes_decode_from_ivf() {
        if !ffmpeg_or_skip() {
            return;
        }
        let dir = test_dir("ivf");
        let films = [
            (
                "vp9.webm",
                vec![
                    "-c:v",
                    "libvpx-vp9",
                    "-deadline",
                    "realtime",
                    "-cpu-used",
                    "8",
                    "-g",
                    "20",
                ],
            ),
            (
                "av1.mkv",
                vec!["-c:v", "libsvtav1", "-preset", "12", "-g", "20"],
            ),
            (
                "av1-aom.mp4",
                vec![
                    "-c:v",
                    "libaom-av1",
                    "-cpu-used",
                    "8",
                    "-usage",
                    "realtime",
                    "-g",
                    "20",
                ],
            ),
        ];
        for (name, codec) in films {
            let Some(film) = synth(&dir, name, 25, "192x108", 10, &codec) else {
                eprintln!("{name}: no encoder, skipped");
                continue;
            };
            let made = made(&film, name, &dir, BATCH);
            assert_eq!(made, (expected_picks(&film), 1), "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_yield_saves_finished_batches_and_the_next_run_carries_on() {
        if !ffmpeg_or_skip() {
            return;
        }
        let dir = test_dir("resume");
        let Some(film) = synth(
            &dir,
            "film.mkv",
            62,
            "192x108",
            10,
            &["-c:v", "libx264", "-preset", "ultrafast", "-g", "10"],
        ) else {
            eprintln!("no libx264: skipped");
            return;
        };
        let want = expected_picks(&film);
        assert_eq!(want.len(), 7);
        let done = || unfinished::progress(&part_path(&dir, "f1")).map_or(0, |p| p.done);
        // Playback starts once the first batch is saved.
        let out = make(file_src(&film), "f1", &dir, 2, &|| done() > 0);
        assert_eq!((out, done()), (Outcome::Stopped, 2));
        assert!(!strip_path(&dir, "f1").exists());
        // Later only the rest: batches of 2, 2 and a last single one.
        assert_eq!(made(&film, "f1", &dir, 2), (want, 3));
        // The same as a run that was never stopped.
        made(&film, "f2", &dir, 2);
        let strip = |id| std::fs::read(strip_path(&dir, id)).unwrap();
        assert!(strip("f1") == strip("f2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_batch_that_does_not_add_up_is_decoded_one_by_one() {
        if !ffmpeg_or_skip() {
            return;
        }
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/tests/data/clip.mkv");
        let mut demux = shared::container::open(file_src(&clip)).unwrap();
        let t = demux.info().of_kind(Kind::Video).next().cloned().unwrap();
        let decoder = Decoder::for_track(&t).unwrap();
        demux.select(&[t.id]);
        let good = read_keyframe(demux.as_mut(), Us::ZERO, t.id).unwrap();
        // Garbage in the middle: the batch gives two pictures for three.
        let junk = Some(vec![0, 0, 0, 1, 0x65, 0xFF, 0xFF, 0xFF]);
        let all = [good.clone(), None, junk, good];
        let out = decoder.jpegs(&all, &|| false).unwrap();
        assert_eq!(out.runs, 1 + 3);
        let gave: Vec<bool> = out.jpegs.iter().map(Option::is_some).collect();
        assert_eq!(gave, [true, false, false, true]);
    }

    #[test]
    fn a_film_without_video_or_a_bad_id_fails_cleanly() {
        let dir = test_dir("novideo");
        let sound = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/tests/data/pcm-s8.mov");
        let run = |id: &str| make(file_src(&sound), id, &dir, BATCH, &|| false);
        assert!(matches!(run("../evil"), Outcome::Failed(_)));
        if audio_decode::available() {
            match run("snd") {
                Outcome::Failed(why) => assert!(why.contains("no video"), "{why}"),
                other => panic!("{other:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
