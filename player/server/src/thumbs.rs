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
use crate::catalog::{write_atomic_private, Catalog};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::SystemTime;

/// Seconds between consecutive scrub thumbnails (matches `ThumbStore.every = 10`).
pub const INTERVAL_SECS: i32 = 10;
const MAGIC: &[u8; 4] = b"MCT1";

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

    /// Generates missing or stale thumbnail strips for items in `cat`, one at a time.
    /// Returns the number of newly generated strips.
    pub fn generate_missing(&self, cat: &Catalog) -> usize {
        let Some(dir) = &self.dir else {
            return 0;
        };
        if !audio_decode::available() {
            return 0;
        }
        let _guard = self.gen_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut made = 0usize;
        for it in cat.items() {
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
            if stale {
                self.counts
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&it.id);
            } else if self.count(&it.id) > 0 {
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
            match generate_file(file, &out_path) {
                Ok(n) if n > 0 => {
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
                _ => {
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
    let vf = format!("fps=1/{INTERVAL_SECS}:eof_action=pass,scale=320:-2,format=yuvj420p");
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
    write_atomic_private(dest, &bin)?;
    Ok(frames.len())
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
}
