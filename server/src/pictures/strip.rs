//! A finished strip: all of a film's scrub pictures in one file, as the apps read it.
//!
//! `MCT2`, all numbers big-endian:
//! - 4 bytes `"MCT2"`, 4 bytes i32: seconds between pictures, 4 bytes i32: how many (N)
//! - (N + 1) × 8 bytes i64: where each JPEG begins in the file, and where the last one ends
//! - N × 8 bytes i64: the exact time (µs, the player's timeline) of each picture
//! - the JPEGs

use crate::disk::save_whole;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Seconds between pictures.
pub const INTERVAL_SECS: i32 = 10;
const MAGIC: &[u8; 4] = b"MCT2";

/// `<v2_dir>/thumbs/<file_id>.bin`.
pub fn strip_path(v2_dir: &Path, file_id: &str) -> PathBuf {
    v2_dir.join("thumbs").join(format!("{file_id}.bin"))
}

/// The strip of `pictures`: each one's time (µs) and JPEG, in order of time.
pub fn write(pictures: &[(i64, Vec<u8>)]) -> Vec<u8> {
    let n = pictures.len();
    let mut at = 12 + (n + 1) * 8 + n * 8;
    let whole = at + pictures.iter().map(|p| p.1.len()).sum::<usize>();
    let mut out = Vec::with_capacity(whole);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&INTERVAL_SECS.to_be_bytes());
    out.extend_from_slice(&(n as i32).to_be_bytes());
    out.extend_from_slice(&(at as i64).to_be_bytes());
    for (_, jpeg) in pictures {
        at += jpeg.len();
        out.extend_from_slice(&(at as i64).to_be_bytes());
    }
    for (time, _) in pictures {
        out.extend_from_slice(&time.to_be_bytes());
    }
    for (_, jpeg) in pictures {
        out.extend_from_slice(jpeg);
    }
    out
}

/// How many pictures the strip at `path` holds; None when it isn't one.
pub fn count_at(path: &Path) -> Option<usize> {
    let mut head = [0u8; 12];
    let mut f = std::fs::File::open(path).ok()?;
    f.read_exact(&mut head).ok()?;
    count(&head)
}

fn count(bin: &[u8]) -> Option<usize> {
    let n = i32::from_be_bytes(bin.get(8..12)?.try_into().ok()?);
    (bin.starts_with(MAGIC) && n > 0).then_some(n as usize)
}

/// The pictures of a strip with their times, as an app reads them; None when it doesn't add up.
pub fn read(bin: &[u8]) -> Option<Vec<(i64, &[u8])>> {
    let n = count(bin)?;
    let number = |i: usize| {
        let at = 12 + i * 8;
        Some(i64::from_be_bytes(bin.get(at..at + 8)?.try_into().ok()?))
    };
    let picture = |i: usize| {
        let (from, to) = (number(i)? as usize, number(i + 1)? as usize);
        Some((number(n + 1 + i)?, bin.get(from..to)?))
    };
    (0..n).map(picture).collect()
}

/// Puts a finished strip in its place.
pub fn save(v2_dir: &Path, file_id: &str, bin: &[u8]) -> std::io::Result<()> {
    save_whole(&strip_path(v2_dir, file_id), bin)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layout written out by hand, not by the code above: installed apps depend on it.
    #[test]
    fn a_strip_is_laid_out_byte_for_byte_as_the_apps_read_it() {
        let jpegs: [&[u8]; 2] = [&[0xFF, 0xD8, 1, 2, 0xFF, 0xD9], &[0xFF, 0xD8, 0xFF, 0xD9]];
        let mut want = b"MCT2".to_vec();
        want.extend_from_slice(&[0, 0, 0, 10, 0, 0, 0, 2]);
        for number in [52i64, 58, 62, 0, 10_427_000] {
            want.extend_from_slice(&number.to_be_bytes());
        }
        jpegs.iter().for_each(|j| want.extend_from_slice(j));

        let made = write(&[(0, jpegs[0].to_vec()), (10_427_000, jpegs[1].to_vec())]);
        assert_eq!(made, want);
        let back = read(&made).unwrap();
        assert_eq!(back, vec![(0, jpegs[0]), (10_427_000, jpegs[1])]);
        assert!(read(&made[..made.len() - 1]).is_none(), "cut short");
        assert!(read(b"MCT3\0\0\0\x0a\0\0\0\x01").is_none());
        assert!(count(b"MCT2\0\0\0\x0a\0\0\0\0").is_none(), "empty");
    }
}
