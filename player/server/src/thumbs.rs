//! Netflix-style scrub thumbnail strips (`MCT1` binary format, read directly by
//! `android/core/.../Thumbs.kt`).
//!
//! Format:
//! - 4 bytes: `"MCT1"`
//! - 4 bytes BE i32: interval in seconds (10)
//! - 4 bytes BE i32: frame count N
//! - (N + 1) × 8 bytes BE i64: byte offsets into the file for each JPEG (`offsets[i]..offsets[i+1]`)
//! - N concatenated JPEG images

use crate::audio_decode;
use crate::catalog::Catalog;
use crate::watch::write_atomic;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// Seconds between consecutive scrub thumbnails (matches `ThumbStore.every = 10`).
pub const INTERVAL_SECS: i32 = 10;
const MAGIC: &[u8; 4] = b"MCT1";

pub struct Thumbs {
    dir: Option<PathBuf>,
    counts: Mutex<HashMap<String, usize>>,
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

    /// Generates missing thumbnail strips for items in `cat`, one at a time.
    /// Returns the number of newly generated strips.
    pub fn generate_missing(&self, cat: &Catalog) -> usize {
        let Some(dir) = &self.dir else {
            return 0;
        };
        if !audio_decode::available() {
            return 0;
        }
        let mut made = 0usize;
        for it in cat.items() {
            let Some(file) = &it.file else {
                continue;
            };
            if self.count(&it.id) > 0 {
                continue;
            }
            let out_path = dir.join(format!("{}.bin", it.id));
            if let Ok(n) = generate_file(file, &out_path) {
                if n > 0 {
                    self.counts
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(it.id.clone(), n);
                    made += 1;
                }
            }
        }
        made
    }
}

/// Reads the frame count from an `MCT1` file header (12 bytes).
pub fn read_header_count(path: &Path) -> Option<usize> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut hdr = [0u8; 12];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[..4] != MAGIC {
        return None;
    }
    let n = i32::from_be_bytes(hdr[8..12].try_into().ok()?);
    (n > 0).then_some(n as usize)
}

/// Encodes `frames` (raw JPEG byte slices) into the `MCT1` binary container.
pub fn encode_mct1(interval_secs: i32, frames: &[Vec<u8>]) -> Vec<u8> {
    let n = frames.len();
    let header_len = 12 + (n + 1) * 8;
    let body_len: usize = frames.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(header_len + body_len);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&interval_secs.to_be_bytes());
    out.extend_from_slice(&(n as i32).to_be_bytes());
    let mut off = header_len as i64;
    out.extend_from_slice(&off.to_be_bytes());
    for f in frames {
        off += f.len() as i64;
        out.extend_from_slice(&off.to_be_bytes());
    }
    for f in frames {
        out.extend_from_slice(f);
    }
    out
}

/// Extracts keyframe-sampled 320px JPEGs every `INTERVAL_SECS` via `ffmpeg` and writes `MCT1`.
pub fn generate_file(video: &Path, dest: &Path) -> std::io::Result<usize> {
    let vf = format!("fps=1/{INTERVAL_SECS},scale=320:-2");
    let out = Command::new(audio_decode::ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-skip_frame",
            "nokey",
            "-i",
        ])
        .arg(video)
        .args([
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
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Ok(0);
    }
    let frames = split_jpegs(&out.stdout);
    if frames.is_empty() {
        return Ok(0);
    }
    let bin = encode_mct1(INTERVAL_SECS, &frames);
    write_atomic(dest, &bin)?;
    Ok(frames.len())
}

/// Splits a concatenated `image2pipe` MJPEG byte stream into individual JPEG images.
pub fn split_jpegs(raw: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < raw.len() {
        // Find SOI (0xFF 0xD8)
        if raw[i] == 0xFF && raw[i + 1] == 0xD8 {
            let start = i;
            i += 2;
            while i + 1 < raw.len() {
                if raw[i] == 0xFF && raw[i + 1] == 0xD9 {
                    let end = i + 2;
                    out.push(raw[start..end].to_vec());
                    i = end;
                    break;
                }
                i += 1;
            }
        } else {
            i += 1;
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
}
