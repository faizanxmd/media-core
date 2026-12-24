//! A strip still being made: the pictures so far, kept on disk, so whoever makes them can
//! stop at any time and carry on later, and the apps can already show what there is.
//!
//! Two add to it: the worker (`making`), and playback (`capture`). `MCK2`, all numbers
//! big-endian:
//! - 4 bytes `"MCK2"`, 4 bytes u32: how many pictures the strip will have, 8 bytes u64: a
//!   hash of their times, 8 bytes u64: the film's length in bytes (0: unknown), 2 bytes u16:
//!   the file id's length, the file id. For another file or other pictures it starts afresh.
//! - for each picture, 8 bytes i64: its time (µs), 4 bytes u32: its length (0: that place
//!   gave no picture), the JPEG. One cut short at the end is dropped.

use crate::disk::save_whole;
use crate::pictures::strip::{self, strip_path};
use shared::Us;
use std::collections::BTreeMap;
use std::io::{Error, ErrorKind, Result, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

const MAGIC: &[u8; 4] = b"MCK2";
/// The header up to the file id.
const FIXED: usize = 4 + 4 + 8 + 8 + 2;

/// Each time tried so far (µs), and its JPEG when it gave one.
pub type Pictures = BTreeMap<i64, Option<Vec<u8>>>;

/// Who adds pictures, which decides what happens to a file begun for something else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    /// The worker, which read the film itself: it starts afresh.
    Worker,
    /// Playback: it leaves that file alone, and starts none beside a finished strip.
    Playback,
}

/// The unfinished strip of one film, for one choice of pictures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unfinished {
    file: PathBuf,
    strip: PathBuf,
    header: Vec<u8>,
}

impl Unfinished {
    /// `file_id` must be a plain name (`plain_name`).
    pub fn new(v2_dir: &Path, file_id: &str, picks: &[Us], film_len: u64) -> Unfinished {
        let mut header = MAGIC.to_vec();
        header.extend_from_slice(&(picks.len() as u32).to_be_bytes());
        header.extend_from_slice(&hash(picks).to_be_bytes());
        header.extend_from_slice(&film_len.to_be_bytes());
        header.extend_from_slice(&(file_id.len() as u16).to_be_bytes());
        header.extend_from_slice(file_id.as_bytes());
        Unfinished {
            file: part_path(v2_dir, file_id),
            strip: strip_path(v2_dir, file_id),
            header,
        }
    }

    /// The pictures so far; none from a file begun for something else.
    pub fn pictures(&self) -> Pictures {
        let _one_at_a_time = lock();
        match std::fs::read(&self.file) {
            Ok(bin) if bin.starts_with(&self.header) => records(&bin, self.header.len()).0,
            _ => Pictures::new(),
        }
    }

    /// Adds pictures after the last whole one, and returns all there are.
    pub fn add(&self, new: &Pictures, by: By) -> Result<Pictures> {
        let mut bytes = Vec::new();
        for (time, jpeg) in new {
            let jpeg = jpeg.as_deref().unwrap_or_default();
            bytes.extend_from_slice(&time.to_be_bytes());
            bytes.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
            bytes.extend_from_slice(jpeg);
        }
        let _one_at_a_time = lock();
        let there = match std::fs::read(&self.file) {
            Ok(bin) => Some(bin),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let mut all = Pictures::new();
        match there {
            Some(bin) if bin.starts_with(&self.header) => {
                let (pictures, whole) = records(&bin, self.header.len());
                all = pictures;
                let mut f = std::fs::OpenOptions::new().write(true).open(&self.file)?;
                f.set_len(whole as u64)?;
                f.seek(SeekFrom::Start(whole as u64))?;
                f.write_all(&bytes)?;
            }
            Some(_) if by == By::Playback => {
                return Err(Error::new(ErrorKind::AlreadyExists, "begun for another"))
            }
            None if by == By::Playback && self.strip.is_file() => {
                return Err(Error::new(ErrorKind::AlreadyExists, "the strip is made"))
            }
            // Whole or not at all, so nobody reads half a header.
            _ => save_whole(&self.file, &[&self.header[..], &bytes].concat())?,
        }
        all.extend(new.iter().map(|(t, j)| (*t, j.clone())));
        Ok(all)
    }

    /// Puts the finished strip in its place, and this away.
    pub fn finish(&self, strip: &[u8]) -> Result<()> {
        let _one_at_a_time = lock();
        save_whole(&self.strip, strip)?;
        let _ = std::fs::remove_file(&self.file);
        Ok(())
    }

    pub fn throw_away(&self) {
        let _one_at_a_time = lock();
        let _ = std::fs::remove_file(&self.file);
    }
}

/// `<v2_dir>/thumbs/<file_id>.part`.
pub fn part_path(v2_dir: &Path, file_id: &str) -> PathBuf {
    strip_path(v2_dir, file_id).with_extension("part")
}

/// How far an unfinished strip is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub file_id: String,
    /// Places tried, of `total`.
    pub done: usize,
    pub total: usize,
    /// Pictures an app can show now.
    pub pictures: usize,
    /// When the last one was saved (Unix seconds).
    pub saved_at: Option<i64>,
}

/// Every unfinished strip's file.
pub fn files(v2_dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(v2_dir.join("thumbs"));
    let paths = entries.into_iter().flatten().flatten().map(|e| e.path());
    let parts = paths.filter(|p| p.extension().is_some_and(|e| e == "part"));
    parts.collect()
}

/// How far each unfinished strip is.
pub fn all(v2_dir: &Path) -> Vec<Progress> {
    files(v2_dir).iter().filter_map(|p| progress(p)).collect()
}

/// How far the unfinished strip at `path` is; None when there is none.
pub fn progress(path: &Path) -> Option<Progress> {
    let (file_id, total, pictures) = open(path)?;
    let saved = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let saved = saved.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    Some(Progress {
        file_id,
        done: pictures.len(),
        total,
        pictures: pictures.values().flatten().count(),
        saved_at: saved.map(|d| d.as_secs() as i64),
    })
}

/// The pictures so far as a strip an app can read, and how many they are.
pub fn as_strip(v2_dir: &Path, file_id: &str) -> Option<(Vec<u8>, usize)> {
    let (id, _, pictures) = open(&part_path(v2_dir, file_id))?;
    let pictures = shown(pictures);
    (id == file_id && !pictures.is_empty()).then(|| (strip::write(&pictures), pictures.len()))
}

/// The pictures there are, without the places that gave none.
pub fn shown(pictures: Pictures) -> Vec<(i64, Vec<u8>)> {
    let jpegs = pictures.into_iter();
    jpegs.filter_map(|(t, j)| Some((t, j?))).collect()
}

/// An unfinished strip read without knowing what it was begun for: the file id, how many
/// pictures it will have, and those so far.
fn open(path: &Path) -> Option<(String, usize, Pictures)> {
    let bin = std::fs::read(path).ok().filter(|b| b.starts_with(MAGIC))?;
    let total = u32::from_be_bytes(bin.get(4..8)?.try_into().ok()?) as usize;
    let id_len = u16::from_be_bytes(bin.get(FIXED - 2..FIXED)?.try_into().ok()?) as usize;
    let id = bin.get(FIXED..FIXED + id_len)?.to_vec();
    let pictures = records(&bin, FIXED + id_len).0;
    Some((String::from_utf8(id).ok()?, total, pictures))
}

/// The pictures after `from`, and where the last whole one ends.
fn records(bin: &[u8], from: usize) -> (Pictures, usize) {
    let mut out = Pictures::new();
    let mut at = from;
    while let Some(head) = bin.get(at..at + 12) {
        let time = i64::from_be_bytes(head[..8].try_into().unwrap());
        let len = u32::from_be_bytes(head[8..].try_into().unwrap()) as usize;
        let Some(jpeg) = bin.get(at + 12..at + 12 + len) else {
            break;
        };
        out.insert(time, (len > 0).then(|| jpeg.to_vec()));
        at += 12 + len;
    }
    (out, at)
}

/// FNV-1a over the times: the same in every build, unlike the standard library's.
fn hash(picks: &[Us]) -> u64 {
    let bytes = picks.iter().flat_map(|p| p.0.to_be_bytes());
    bytes.fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Held for every look and change, so the worker and playback never mix their writes.
fn lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pictures::making::tests::test_dir;

    fn every_ten_seconds(n: i64) -> Vec<Us> {
        (0..n).map(|i| Us::from_secs(i * 10)).collect()
    }

    fn one(time: i64, jpeg: Option<Vec<u8>>) -> Pictures {
        Pictures::from([(time, jpeg)])
    }

    #[test]
    fn whole_pictures_are_kept_and_only_for_the_same_film_and_times() {
        let dir = test_dir("unfinished");
        let picks = every_ten_seconds(3);
        let ours = Unfinished::new(&dir, "f1", &picks, 1234);
        ours.add(&one(0, Some(vec![1, 2, 3])), By::Worker).unwrap();
        ours.add(&one(10_000_000, None), By::Worker).unwrap();
        let part = part_path(&dir, "f1");
        let p = progress(&part).unwrap();
        assert_eq!((p.done, p.total, p.pictures), (2, 3, 1));
        assert!(as_strip(&dir, "f2").is_none());

        // One cut short (the server died while writing) is dropped, and the next goes there.
        let mut raw = std::fs::read(&part).unwrap();
        raw.extend_from_slice(&20_000_000i64.to_be_bytes());
        raw.extend_from_slice(&10u32.to_be_bytes());
        raw.extend_from_slice(&[9, 9]);
        std::fs::write(&part, &raw).unwrap();
        assert_eq!(ours.pictures().len(), 2);
        let all = ours.add(&one(20_000_000, Some(vec![7])), By::Playback);
        assert_eq!(all.unwrap(), ours.pictures());
        assert_eq!(ours.pictures()[&20_000_000], Some(vec![7]));

        // Another length, other times: nothing to carry on from. Playback leaves the file
        // as it is, the worker starts afresh.
        for other in [
            Unfinished::new(&dir, "f1", &picks, 999),
            Unfinished::new(&dir, "f1", &picks[..2], 1234),
            Unfinished::new(&dir, "f1", &[picks[0], Us(11), picks[2]], 1234),
        ] {
            assert!(other.pictures().is_empty());
            assert!(other.add(&one(0, None), By::Playback).is_err());
            assert_eq!(ours.pictures().len(), 3);
        }
        let other = Unfinished::new(&dir, "f1", &picks, 999);
        other.add(&one(0, None), By::Worker).unwrap();
        assert!(ours.pictures().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_adding_at_once_keep_every_picture() {
        let dir = test_dir("two_adding");
        let picks = every_ten_seconds(400);
        let ours = Unfinished::new(&dir, "f1", &picks, 1234);
        let jpeg = |i: usize| Some(vec![i as u8; 1 + (i * 37) % 3000]);
        std::thread::scope(|s| {
            for (by, first) in [(By::Worker, 0), (By::Playback, 1)] {
                let (ours, picks) = (&ours, &picks);
                s.spawn(move || {
                    for i in (first..picks.len()).step_by(2) {
                        ours.add(&one(picks[i].0, jpeg(i)), by).unwrap();
                    }
                });
            }
        });
        let all = ours.pictures();
        assert_eq!(all.len(), picks.len());
        for (i, p) in picks.iter().enumerate() {
            assert_eq!(all[&p.0], jpeg(i));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
