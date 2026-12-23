//! Listening to an episode with ffmpeg: its fingerprint, kept as a file, and the black pictures
//! and silence near its end.

use super::matching::{Print, HEAD_SECS, TAIL_SECS};
use crate::disk::save_whole;
use crate::library::folder::file_time;
use crate::library::{LocalVideo, Span};
use crate::pictures::ffmpeg;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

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

pub(super) enum Step<T> {
    Ok(T),
    Failed,
    Preempted,
}

/// Whether this ffmpeg was built with chromaprint (looked at once).
pub fn chromaprint_available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        Command::new(crate::ffmpeg::program())
            .args(["-hide_banner", "-h", "muxer=chromaprint"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("chromaprint muxer"))
    })
}

/// The raw chromaprint of `secs` of `file`'s first sound from `from` s.
fn fingerprint(file: &Path, from: f64, secs: f64, busy: &dyn Fn() -> bool) -> Step<Vec<u32>> {
    let mut cmd = ffmpeg::quiet();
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
    let out = match ffmpeg::run(&mut cmd, None, None, busy) {
        Ok(Some(out)) => out,
        Ok(None) => return Step::Preempted,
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
pub(super) fn cues(
    file: &Path,
    from: f64,
    busy: &dyn Fn() -> bool,
) -> Step<(Vec<Span>, Vec<Span>)> {
    let mut cmd = ffmpeg::quiet();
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
    let out = match ffmpeg::run(&mut cmd, None, None, busy) {
        Ok(Some(out)) => out,
        Ok(None) => return Step::Preempted,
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

pub(super) fn duration(e: &LocalVideo) -> Option<f64> {
    let known = e.details.as_ref().map(|d| d.info.n("dur"));
    known.filter(|&d| d > 0.0).or_else(|| duration_of(&e.path))
}

/// An episode's fingerprint, from `<dir>/<id>.fp` or heard now (and kept there).
pub(super) fn print_of(e: &LocalVideo, dir: &Path, busy: &dyn Fn() -> bool) -> Step<Print> {
    let file = &e.path;
    let Ok(now) = std::fs::metadata(file) else {
        return Step::Failed;
    };
    let (size, mtime) = (now.len() as i64, file_time(&now));
    let path = dir.join(format!("{}.fp", e.app_id()));
    let kept = std::fs::read(&path).ok();
    if let Some(p) = kept.and_then(|b| decode_print(&b, size, mtime)) {
        return Step::Ok(p);
    }
    if busy() {
        return Step::Preempted;
    }
    let Some(dur) = duration(e) else {
        return Step::Failed;
    };
    // Intros are in the first half and credits in the second, however short the file.
    let head = match fingerprint(file, 0.0, HEAD_SECS.min(dur * 0.5), busy) {
        Step::Ok(v) => v,
        Step::Failed => return Step::Failed,
        Step::Preempted => return Step::Preempted,
    };
    let tail_start = (dur - TAIL_SECS).max(dur * 0.5);
    let tail = match fingerprint(file, tail_start, dur - tail_start, busy) {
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
    let _ = save_whole(&path, &encode_print(size, mtime, &p));
    Step::Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            head: (0..100).collect(),
            tail: (500..550).collect(),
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
    fn single_dark_keyframe_is_not_inflated_into_black_span() {
        if !crate::ffmpeg::available() {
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
        let ok = Command::new(crate::ffmpeg::program())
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
        let Step::Ok((black, _)) = cues(&file, 0.0, &|| false) else {
            panic!("no cues");
        };
        assert!(
            black.is_empty(),
            "single 0.1s dark keyframe should not inflate into blackdetect span: {black:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
