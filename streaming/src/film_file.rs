//! One remote file's bytes on disk, kept piece by piece.
//!
//! The data file (`<stem>.data`) is as long as the remote file and sparse: only the pieces that
//! were fetched take space. A small map (`<stem>.map`) says which pieces hold real bytes and
//! what they are kept for, which decides what is dropped first.
//!
//! The map is only ever written after the data it describes is on disk (`sync_data`), through
//! a temporary file and a rename, so a crash leaves either the old map or the new one: never a
//! map that claims bytes the data file lacks. A map that is missing, cut short, damaged or for
//! another size is not an error: the file simply starts empty again.
//!
//! Dropping a piece punches a hole in the data file (Linux `fallocate`), giving its blocks back
//! to the disk. Where that is not supported (another OS, a FUSE or mergerfs mount) a dropped
//! piece is only forgotten; `probe_punch_hole` tells which, once, at startup.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const MAP_MAGIC: &[u8; 8] = b"MCSPARSE";
const MAP_VERSION: u32 = 1;
/// Magic, version, piece size, file size, piece count.
const MAP_HEADER: usize = 8 + 4 + 4 + 8 + 8;

/// The exact, unchanging file a cache entry holds: its id (a hash, a TorBox file id) and size.
/// Two different files never share a key; the same file always gets the same one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub id: String,
    pub size: u64,
}

impl CacheKey {
    pub fn new(id: impl Into<String>, size: u64) -> CacheKey {
        CacheKey {
            id: id.into(),
            size,
        }
    }

    /// The file name both cache files start with: the id made safe for any file system
    /// (letters, digits, `-`, `_`, `.` kept, at most 64 of them), then a hash of the exact id
    /// and size, so ids that tidy to the same text still get different files.
    pub fn file_stem(&self) -> String {
        let mut safe: String = self
            .id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .take(60)
            .collect();
        // Never hidden, never `.` or `..`.
        while safe.starts_with('.') {
            safe.replace_range(..1, "_");
        }
        let mut h = Fnv::new();
        h.write(self.id.as_bytes());
        h.write(&self.size.to_le_bytes());
        format!("mc2-{safe}-{:016x}", h.finish())
    }
}

/// Why a piece is kept, as the map says it. An older server also wrote 2 and 3, for what it
/// had fetched ahead: those count as watched.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum KeptFor {
    Watching = 1,
    /// Fetched only for a scrub picture: the first to go.
    Pictures = 4,
}

/// One file's pieces on disk. Reads and writes of piece data take `&self` (positioned I/O);
/// changing the map takes `&mut self`.
pub(crate) struct FilmFile {
    data: File,
    data_path: PathBuf,
    map_path: PathBuf,
    size: u64,
    piece_size: u64,
    /// 0 for an empty piece, else what it is `KeptFor`.
    states: Vec<u8>,
    /// The states the map on disk holds: only pieces whose data is durable.
    saved: Vec<u8>,
    present: u64,
    /// The map changed since it was last written.
    dirty: bool,
}

impl FilmFile {
    /// Inspect a closed file without creating, truncating or repairing anything.
    pub fn saved_bytes(dir: &Path, key: &CacheKey, piece_size: usize) -> Option<u64> {
        let stem = key.file_stem();
        let map = fs::read(dir.join(format!("{stem}.map"))).ok()?;
        if fs::metadata(dir.join(format!("{stem}.data"))).ok()?.len() != key.size {
            return None;
        }
        let pieces = key.size.div_ceil(piece_size as u64) as usize;
        let states = parse_map(&map, key.size, piece_size as u32, pieces)?;
        Some(
            states
                .iter()
                .enumerate()
                .filter(|(_, state)| **state != 0)
                .map(|(i, _)| (key.size - (i * piece_size) as u64).min(piece_size as u64))
                .sum(),
        )
    }

    /// Opens (or creates) `key`'s files in `dir`. A map that can't be used is replaced by an
    /// empty one, and the data file's old bytes are let go.
    pub fn open(dir: &Path, key: &CacheKey, piece_size: usize) -> io::Result<FilmFile> {
        assert!(piece_size >= 512, "pieces too small");
        fs::create_dir_all(dir)?;
        let stem = key.file_stem();
        let data_path = dir.join(format!("{stem}.data"));
        let map_path = dir.join(format!("{stem}.map"));
        let data = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&data_path)?;
        let pieces = key.size.div_ceil(piece_size as u64) as usize;
        let loaded = fs::read(&map_path)
            .ok()
            .and_then(|b| parse_map(&b, key.size, piece_size as u32, pieces));
        let len_ok = data.metadata()?.len() == key.size;
        let mut f = FilmFile {
            data,
            data_path,
            map_path,
            size: key.size,
            piece_size: piece_size as u64,
            states: vec![0; pieces],
            saved: vec![0; pieces],
            present: 0,
            dirty: false,
        };
        match loaded {
            Some(states) if len_ok => {
                f.saved = states.clone();
                f.present = states.iter().filter(|&&s| s != 0).count() as u64;
                f.states = states;
            }
            _ => {
                // Nothing trustworthy: start empty, and give back whatever the old data held.
                // The old map goes first and for good: left beside the emptied data file, a
                // later open would find it valid (the length matches again) and serve holes
                // as the file's bytes.
                match fs::remove_file(&f.map_path) {
                    Ok(()) => sync_dir(&f.map_path),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                f.data.set_len(0)?;
                f.data.set_len(key.size)?;
                f.dirty = true;
            }
        }
        Ok(f)
    }

    pub fn pieces(&self) -> u64 {
        self.states.len() as u64
    }
    /// Pieces holding real bytes.
    pub fn present(&self) -> u64 {
        self.present
    }
    pub fn data_path(&self) -> &Path {
        &self.data_path
    }
    pub fn map_path(&self) -> &Path {
        &self.map_path
    }
    /// Every piece's state as stored: 0 empty, else what it is `KeptFor`.
    pub fn raw_states(&self) -> &[u8] {
        &self.states
    }
    /// The data file itself, for positioned reads that must not wait on the map.
    pub fn data_file(&self) -> &File {
        &self.data
    }

    /// Bytes in piece `idx` (the last one may be short).
    pub fn len_of(&self, idx: u64) -> u64 {
        let start = idx * self.piece_size;
        self.piece_size.min(self.size.saturating_sub(start))
    }

    pub fn is_present(&self, idx: u64) -> bool {
        self.states.get(idx as usize).is_some_and(|&v| v != 0)
    }

    /// Writes piece `idx` (all of it) and marks it present. The map says so on disk only after
    /// the next `checkpoint`, which first makes the data durable.
    pub fn write(&mut self, idx: u64, data: &[u8], what: KeptFor) -> io::Result<()> {
        if idx >= self.pieces() || data.len() as u64 != self.len_of(idx) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "piece outside the file or of the wrong size",
            ));
        }
        self.data.write_all_at(data, idx * self.piece_size)?;
        let s = &mut self.states[idx as usize];
        if *s == 0 {
            self.present += 1;
            *s = what as u8;
        } else {
            *s = (*s).min(what as u8);
        }
        self.dirty = true;
        Ok(())
    }

    /// Says what a piece is kept for from now on (an empty one stays empty).
    pub fn keep_for(&mut self, idx: u64, what: KeptFor) {
        if let Some(s) = self.states.get_mut(idx as usize) {
            if *s != 0 && *s != what as u8 {
                *s = what as u8;
                self.dirty = true;
            }
        }
    }

    /// Forgets the pieces in `idxs`, and gives their blocks back to the disk when `punch` is
    /// set. The map saying they are gone is written first: a crash between the two must never
    /// leave a map claiming bytes that are now a hole. That map is the last durable one less
    /// these pieces, so it needs no wait for other data. If the map can't be written the pieces
    /// are forgotten here but keep their blocks.
    pub fn evict_many(&mut self, idxs: &[u64], punch: bool) -> io::Result<()> {
        let mut gone = Vec::new();
        for &idx in idxs {
            if !self.is_present(idx) {
                continue;
            }
            self.states[idx as usize] = 0;
            self.present -= 1;
            self.dirty = true;
            if self.saved[idx as usize] != 0 {
                self.saved[idx as usize] = 0;
                gone.push(idx);
            } else if punch {
                // Never in a durable map: nothing to rewrite before letting it go.
                let _ = punch_hole(&self.data, idx * self.piece_size, self.len_of(idx));
            }
        }
        if gone.is_empty() {
            return Ok(());
        }
        self.write_map(&self.saved.clone())?;
        if punch {
            // The rename must be durable before the bytes go: a crash could otherwise bring
            // back the old map over the new holes.
            sync_dir(&self.map_path);
            for idx in gone {
                let _ = punch_hole(&self.data, idx * self.piece_size, self.len_of(idx));
            }
        }
        Ok(())
    }

    /// Makes the data durable, then writes the map beside it in one step. Nothing to do when
    /// the map has not changed.
    pub fn checkpoint(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.data.sync_data()?;
        let states = self.states.clone();
        self.write_map(&states)?;
        self.saved = states;
        self.dirty = false;
        Ok(())
    }

    /// Replaces the map on disk with `states`, all at once.
    fn write_map(&self, states: &[u8]) -> io::Result<()> {
        write_map_file(&self.map_path, states, self.size, self.piece_size as u32)
    }

    /// Notes that the film was used now: the map's time says when, across restarts.
    pub fn touch(&self) {
        let map = File::options().write(true).open(&self.map_path);
        let _ = map.and_then(|f| f.set_modified(std::time::SystemTime::now()));
    }
}

/// Replaces the map at `map_path` with `states`, all at once: a temporary file, then a rename.
fn write_map_file(map_path: &Path, states: &[u8], size: u64, piece_size: u32) -> io::Result<()> {
    let bytes = encode_map(states, size, piece_size);
    let tmp = map_path.with_extension("map.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_data()?;
    }
    fs::rename(&tmp, map_path)
}

/// Drops what a closed film (`<stem>.data` and `.map` in `dir`) keeps only for scrub pictures,
/// except where it overlaps the first `keep_head` or last `keep_tail` bytes: opening the film
/// again reads those.
///
/// Never creates either file: a missing or unusable one is left alone. The new map is durable
/// before any hole is punched, as in `evict_many`, and keeps the old map's time, which says
/// when the film was last used.
pub fn strip_closed(
    dir: &Path,
    stem: &str,
    piece_size: usize,
    keep_head: u64,
    keep_tail: u64,
) -> io::Result<()> {
    let map_path = dir.join(format!("{stem}.map"));
    let data_path = dir.join(format!("{stem}.data"));
    let raw = match fs::read(&map_path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if raw.len() < MAP_HEADER {
        return Ok(());
    }
    let size = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let piece_size = piece_size as u64;
    let Some(mut states) = parse_map(
        &raw,
        size,
        piece_size as u32,
        size.div_ceil(piece_size) as usize,
    ) else {
        return Ok(());
    };
    let data = match OpenOptions::new().write(true).open(&data_path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if data.metadata()?.len() != size {
        return Ok(());
    }
    let used = fs::metadata(&map_path)?.modified().ok();
    let tail_start = size.saturating_sub(keep_tail);
    let mut gone = Vec::new();
    for (i, st) in states.iter_mut().enumerate() {
        if *st != KeptFor::Pictures as u8 {
            continue;
        }
        let start = i as u64 * piece_size;
        let end = (start + piece_size).min(size);
        if start < keep_head || end > tail_start {
            continue;
        }
        *st = 0;
        gone.push((start, end - start));
    }
    if gone.is_empty() {
        return Ok(());
    }
    write_map_file(&map_path, &states, size, piece_size as u32)?;
    if let Some(t) = used {
        // Best effort: a fresh time would only make this entry look recently used.
        let _ = File::options()
            .write(true)
            .open(&map_path)
            .and_then(|f| f.set_modified(t));
    }
    sync_dir(&map_path);
    for (start, len) in gone {
        let _ = punch_hole(&data, start, len);
    }
    Ok(())
}

/// Makes a change to the folder holding `path` (a rename, a deletion) durable, as far as the
/// platform lets us: best effort, an error changes nothing.
fn sync_dir(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = File::open(dir).and_then(|d| d.sync_all());
    }
}

fn encode_map(states: &[u8], size: u64, piece_size: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(MAP_HEADER + states.len() + 8);
    b.extend_from_slice(MAP_MAGIC);
    b.extend_from_slice(&MAP_VERSION.to_le_bytes());
    b.extend_from_slice(&piece_size.to_le_bytes());
    b.extend_from_slice(&size.to_le_bytes());
    b.extend_from_slice(&(states.len() as u64).to_le_bytes());
    b.extend_from_slice(states);
    let mut h = Fnv::new();
    h.write(&b);
    b.extend_from_slice(&h.finish().to_le_bytes());
    b
}

/// The piece states in a map file, if it is whole, undamaged and for this exact layout.
fn parse_map(b: &[u8], size: u64, piece_size: u32, pieces: usize) -> Option<Vec<u8>> {
    if b.len() != MAP_HEADER + pieces + 8 || &b[..8] != MAP_MAGIC {
        return None;
    }
    let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
    let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    if u32_at(8) != MAP_VERSION
        || u32_at(12) != piece_size
        || u64_at(16) != size
        || u64_at(24) != pieces as u64
    {
        return None;
    }
    let body = &b[..b.len() - 8];
    let mut h = Fnv::new();
    h.write(body);
    if h.finish() != u64_at(b.len() - 8) {
        return None;
    }
    let states = body[MAP_HEADER..].to_vec();
    let known = states.iter().all(|&s| s <= KeptFor::Pictures as u8);
    known.then_some(states)
}

/// FNV-1a, 64 bits: a checksum and a name hash, no dependency.
struct Fnv(u64);

impl Fnv {
    fn new() -> Fnv {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod sys {
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

    const FALLOC_FL_KEEP_SIZE: i32 = 0x01;
    const FALLOC_FL_PUNCH_HOLE: i32 = 0x02;

    extern "C" {
        // The 64-bit-offset entry point: plain `fallocate` takes a 32-bit `off_t` on 32-bit
        // glibc and bionic. musl has only the one, already 64-bit.
        #[cfg_attr(
            any(target_env = "gnu", target_os = "android"),
            link_name = "fallocate64"
        )]
        fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
    }

    pub fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<()> {
        let (Ok(off), Ok(len)) = (i64::try_from(offset), i64::try_from(len)) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "offset too big",
            ));
        };
        // SAFETY: a valid open descriptor; fallocate only changes the file's allocation.
        let r = unsafe {
            fallocate(
                file.as_raw_fd(),
                FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
                off,
                len,
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod sys {
    use std::fs::File;
    use std::io;

    pub fn punch_hole(_file: &File, _offset: u64, _len: u64) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no hole punching here",
        ))
    }
}

/// Gives the blocks under `[offset, offset + len)` back to the disk; the file keeps its size
/// and reads there return zeros.
fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<()> {
    sys::punch_hole(file, offset, len)
}

/// Does punching a hole in a file in `dir` really free disk space there? Writes a small file,
/// punches it, checks its allocated blocks dropped, and deletes it. False on any failure: a
/// FUSE or mergerfs mount may accept the call and free nothing.
pub fn probe_punch_hole(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let path = dir.join(format!(
        ".punch-probe-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let Ok(f) = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
    else {
        return false;
    };
    let probe = || -> io::Result<bool> {
        let len = 1u64 << 20;
        f.write_all_at(&vec![0xA5u8; len as usize], 0)?;
        f.sync_data()?;
        let before = f.metadata()?.blocks();
        if before == 0 {
            return Ok(false);
        }
        punch_hole(&f, 0, len)?;
        f.sync_data()?;
        let after = f.metadata()?.blocks();
        let mut b = [1u8; 16];
        f.read_exact_at(&mut b, 4096)?;
        Ok(after < before && b == [0u8; 16] && f.metadata()?.len() == len)
    };
    let ok = probe().unwrap_or(false);
    let _ = fs::remove_file(&path);
    ok
}

/// Bytes an unprivileged writer may still use on the file system holding `dir`, when the
/// platform can tell (64-bit Linux, Android and macOS).
pub fn free_space(dir: &Path) -> Option<u64> {
    space(dir).map(|(_, free)| free)
}

/// How big the file system holding `dir` is, and `free_space`.
pub fn space(dir: &Path) -> Option<(u64, u64)> {
    statvfs::space(dir)
}

#[cfg(all(
    target_pointer_width = "64",
    any(target_os = "linux", target_os = "android", target_os = "macos")
))]
mod statvfs {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    #[cfg(target_os = "macos")]
    type Blocks = u32;
    #[cfg(not(target_os = "macos"))]
    type Blocks = u64;

    /// The start of `struct statvfs`, which is all we read. On these 64-bit targets it begins
    /// `unsigned long f_bsize, f_frsize;` then the block counts.
    #[repr(C)]
    struct Head {
        bsize: u64,
        frsize: u64,
        blocks: Blocks,
        bfree: Blocks,
        bavail: Blocks,
    }

    extern "C" {
        fn statvfs(path: *const std::ffi::c_char, buf: *mut u8) -> i32;
    }

    pub fn space(dir: &Path) -> Option<(u64, u64)> {
        let c = CString::new(dir.as_os_str().as_bytes()).ok()?;
        // Far bigger than any platform's struct statvfs, 8-byte aligned: the call can't write
        // past it whatever the exact layout.
        let mut buf = [0u64; 64];
        // SAFETY: `c` is a valid C string; `buf` is writable and larger than the struct.
        let r = unsafe { statvfs(c.as_ptr(), buf.as_mut_ptr().cast()) };
        if r != 0 {
            return None;
        }
        // SAFETY: the buffer is aligned for `Head` and the call filled at least its fields.
        let head = unsafe { &*(buf.as_ptr() as *const Head) };
        let unit = if head.frsize != 0 {
            head.frsize
        } else {
            head.bsize
        };
        let _ = head.bfree;
        // A no-op where the counts are already 64-bit; macOS's are 32.
        #[allow(clippy::useless_conversion)]
        let (all, free) = (u64::from(head.blocks), u64::from(head.bavail));
        Some((all.saturating_mul(unit), free.saturating_mul(unit)))
    }
}

#[cfg(not(all(
    target_pointer_width = "64",
    any(target_os = "linux", target_os = "android", target_os = "macos")
)))]
mod statvfs {
    use std::path::Path;

    /// Unknown here (32-bit layouts differ by C library): the budget and a full disk's
    /// write errors are the only limits.
    pub fn space(_dir: &Path) -> Option<(u64, u64)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh, empty folder under the system temp folder, removed when dropped.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "coreplayer-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn bytes(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn read(f: &FilmFile, idx: u64) -> Vec<u8> {
        let mut b = vec![0; f.len_of(idx) as usize];
        f.data_file()
            .read_exact_at(&mut b, idx * f.piece_size)
            .unwrap();
        b
    }

    #[test]
    fn stems_are_safe_and_distinct() {
        let a = CacheKey::new("../etc/passwd", 10).file_stem();
        assert!(!a.contains('/') && !a.starts_with('.'), "{a}");
        let b = CacheKey::new("..\\etc\\passwd", 10).file_stem();
        assert_ne!(a, b);
        let c = CacheKey::new("../etc/passwd", 11).file_stem();
        assert_ne!(a, c);
        let long = CacheKey::new("x".repeat(500), 1).file_stem();
        assert!(long.len() <= 64 + 17);
    }

    #[test]
    fn map_survives_reopen() {
        let dir = TempDir::new("sparse-reopen");
        let key = CacheKey::new("film-a", 10_000);
        let mut f = FilmFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.pieces(), 10);
        f.write(0, &bytes(1024, 1), KeptFor::Watching).unwrap();
        f.write(9, &bytes(784, 9), KeptFor::Pictures).unwrap();
        assert!(f.write(9, &bytes(1024, 9), KeptFor::Watching).is_err());
        f.checkpoint().unwrap();
        drop(f);
        let f = FilmFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.present(), 2);
        assert_eq!(f.raw_states(), [1, 0, 0, 0, 0, 0, 0, 0, 0, 4]);
        assert_eq!(read(&f, 9), bytes(784, 9));
    }

    #[test]
    fn a_bad_map_starts_empty_without_failing() {
        let dir = TempDir::new("sparse-corrupt");
        let key = CacheKey::new("film-b", 8192);
        let mut f = FilmFile::open(&dir.0, &key, 1024).unwrap();
        for i in 0..8 {
            f.write(i, &bytes(1024, i as u8), KeptFor::Watching)
                .unwrap();
        }
        f.checkpoint().unwrap();
        let map = f.map_path().to_path_buf();
        drop(f);
        let good = fs::read(&map).unwrap();

        // One flipped byte.
        let mut bad = good.clone();
        bad[MAP_HEADER + 3] ^= 0x01;
        fs::write(&map, &bad).unwrap();
        let f = FilmFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.present(), 0);
        drop(f);

        // Cut short.
        fs::write(&map, &good[..good.len() / 2]).unwrap();
        assert_eq!(FilmFile::open(&dir.0, &key, 1024).unwrap().present(), 0);

        // Missing (the open before already deleted the bad one).
        assert!(!map.exists());
        assert_eq!(FilmFile::open(&dir.0, &key, 1024).unwrap().present(), 0);

        // For another piece size.
        fs::write(&map, &good).unwrap();
        assert_eq!(FilmFile::open(&dir.0, &key, 2048).unwrap().present(), 0);
    }

    #[test]
    fn a_reset_data_file_never_keeps_its_old_map() {
        let dir = TempDir::new("sparse-reset");
        let key = CacheKey::new("film-r", 8192);
        let mut f = FilmFile::open(&dir.0, &key, 1024).unwrap();
        for i in 0..8 {
            f.write(i, &bytes(1024, i as u8), KeptFor::Watching)
                .unwrap();
        }
        f.checkpoint().unwrap();
        let (data, map) = (f.data_path().to_path_buf(), f.map_path().to_path_buf());
        drop(f);
        // The data file is the wrong length (cut short by a crash, or another tool).
        OpenOptions::new()
            .write(true)
            .open(&data)
            .unwrap()
            .set_len(100)
            .unwrap();
        let f = FilmFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.present(), 0);
        assert!(!map.exists(), "the old map outlived the reset");
        // Closed without writing anything: the next open must not trust the old map.
        drop(f);
        let f = FilmFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.present(), 0);
    }

    #[test]
    fn stripping_a_closed_entry_keeps_what_was_watched_and_never_creates_files() {
        let dir = TempDir::new("sparse-strip");
        let key = CacheKey::new("film-strip", 64 << 10);
        let stem = key.file_stem();
        let cs = 4096;
        strip_closed(&dir.0, &stem, cs, 0, 0).unwrap();
        assert!(fs::read_dir(&dir.0).unwrap().next().is_none());
        {
            let mut f = FilmFile::open(&dir.0, &key, cs).unwrap();
            f.write(0, &bytes(cs, 1), KeptFor::Pictures).unwrap();
            f.write(5, &bytes(cs, 2), KeptFor::Pictures).unwrap();
            f.write(6, &bytes(cs, 3), KeptFor::Watching).unwrap();
            f.write(7, &bytes(cs, 4), KeptFor::Watching).unwrap();
            // As an older server wrote it.
            f.states[7] = 3;
            f.write(15, &bytes(cs, 5), KeptFor::Pictures).unwrap();
            f.checkpoint().unwrap();
        }
        strip_closed(&dir.0, &stem, cs, 4096, 4096).unwrap();
        let f = FilmFile::open(&dir.0, &key, cs).unwrap();
        assert!(f.is_present(0) && f.is_present(15), "head and tail kept");
        assert!(!f.is_present(5));
        assert_eq!(read(&f, 6), bytes(cs, 3));
        assert!(f.is_present(7));
    }

    #[test]
    fn punching_frees_blocks_when_supported() {
        use std::os::unix::fs::MetadataExt;
        let dir = TempDir::new("sparse-punch");
        let supported = probe_punch_hole(&dir.0);
        let key = CacheKey::new("film-c", 64 << 10);
        let mut f = FilmFile::open(&dir.0, &key, 16 << 10).unwrap();
        for i in 0..4 {
            f.write(i, &bytes(16 << 10, 7), KeptFor::Watching).unwrap();
        }
        f.checkpoint().unwrap();
        let before = fs::metadata(f.data_path()).unwrap().blocks();
        f.evict_many(&[1], supported).unwrap();
        assert!(!f.is_present(1));
        if supported {
            let after = fs::metadata(f.data_path()).unwrap().blocks();
            assert!(after < before, "{after} < {before}");
        }
        // No probe files left behind.
        let left: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".punch"))
            .collect();
        assert!(left.is_empty());
    }

    #[test]
    fn free_space_is_known_on_64_bit() {
        if cfg!(target_pointer_width = "64") {
            assert!(free_space(&std::env::temp_dir()).is_some_and(|b| b > 0));
        }
    }
}
