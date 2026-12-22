//! One remote file's bytes on disk, kept chunk by chunk.
//!
//! The data file (`<stem>.data`) is as long as the remote file and sparse: only the chunks that
//! were fetched take space. A small map (`<stem>.map`) says which chunks hold real bytes and
//! why they were fetched (their tier, which decides what is dropped first).
//!
//! The map is only ever written after the data it describes is on disk (`sync_data`), through
//! a temporary file and a rename, so a crash leaves either the old map or the new one: never a
//! map that claims bytes the data file lacks. A map that is missing, cut short, damaged or for
//! another size is not an error: the file simply starts empty again.
//!
//! Dropping a chunk punches a hole in the data file (Linux `fallocate`), giving its blocks back
//! to the disk. Where that is not supported (another OS, a FUSE or mergerfs mount) a dropped
//! chunk is only forgotten; `probe_punch_hole` tells which, once, at startup.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const MAP_MAGIC: &[u8; 8] = b"MCSPARSE";
const MAP_VERSION: u32 = 1;
/// Magic, version, chunk size, file size, chunk count.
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

/// Why a chunk was fetched. Lower numbers matter more: under pressure the highest go first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ChunkTier {
    /// Bytes the player actually read while playing.
    Playback = 1,
    /// Fetched ahead of a likely seek.
    Prefetch = 2,
    /// Fetched by the stream ahead of the reader, not read yet.
    ReadAhead = 3,
    /// Opening a file, or a thumbnail: wanted once, dropped first.
    ProbeOrThumb = 4,
}

impl ChunkTier {
    pub fn from_u8(v: u8) -> Option<ChunkTier> {
        match v {
            1 => Some(ChunkTier::Playback),
            2 => Some(ChunkTier::Prefetch),
            3 => Some(ChunkTier::ReadAhead),
            4 => Some(ChunkTier::ProbeOrThumb),
            _ => None,
        }
    }

    /// The more important of two reasons a chunk is kept.
    pub fn best(self, other: ChunkTier) -> ChunkTier {
        self.min(other)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkState {
    Empty,
    Present(ChunkTier),
}

/// One file's chunks on disk. Reads and writes of chunk data take `&self` (positioned I/O);
/// changing the map takes `&mut self`.
pub struct SparseFile {
    data: File,
    data_path: PathBuf,
    map_path: PathBuf,
    size: u64,
    chunk: u64,
    /// 0 for an empty chunk, else a `ChunkTier`.
    states: Vec<u8>,
    /// The states the map on disk holds: only chunks whose data is durable.
    saved: Vec<u8>,
    present: u64,
    present_bytes: u64,
    /// The map changed since it was last written.
    dirty: bool,
}

impl SparseFile {
    /// Inspect a closed file without creating, truncating or repairing anything.
    pub(crate) fn saved_bytes(dir: &Path, key: &CacheKey, chunk: usize) -> Option<u64> {
        let stem = key.file_stem();
        let map = fs::read(dir.join(format!("{stem}.map"))).ok()?;
        if fs::metadata(dir.join(format!("{stem}.data"))).ok()?.len() != key.size {
            return None;
        }
        let chunks = key.size.div_ceil(chunk as u64) as usize;
        let states = parse_map(&map, key.size, chunk as u32, chunks)?;
        Some(
            states
                .iter()
                .enumerate()
                .filter(|(_, state)| **state != 0)
                .map(|(i, _)| (key.size - (i * chunk) as u64).min(chunk as u64))
                .sum(),
        )
    }

    /// Opens (or creates) `key`'s files in `dir`. A map that can't be used is replaced by an
    /// empty one, and the data file's old bytes are let go.
    pub fn open(dir: &Path, key: &CacheKey, chunk: usize) -> io::Result<SparseFile> {
        assert!(chunk >= 512, "chunk size too small");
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
        let chunks = key.size.div_ceil(chunk as u64) as usize;
        let loaded = fs::read(&map_path)
            .ok()
            .and_then(|b| parse_map(&b, key.size, chunk as u32, chunks));
        let len_ok = data.metadata()?.len() == key.size;
        let mut f = SparseFile {
            data,
            data_path,
            map_path,
            size: key.size,
            chunk: chunk as u64,
            states: vec![0; chunks],
            saved: vec![0; chunks],
            present: 0,
            present_bytes: 0,
            dirty: false,
        };
        match loaded {
            Some(states) if len_ok => {
                f.saved = states.clone();
                f.states = states;
                f.recount();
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

    fn recount(&mut self) {
        self.present = 0;
        self.present_bytes = 0;
        for i in 0..self.states.len() {
            if self.states[i] != 0 {
                self.present += 1;
                self.present_bytes += self.chunk_len(i as u64);
            }
        }
    }

    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn chunk_size(&self) -> u64 {
        self.chunk
    }
    pub fn chunks(&self) -> u64 {
        self.states.len() as u64
    }
    /// Chunks holding real bytes.
    pub fn present(&self) -> u64 {
        self.present
    }
    /// Bytes those chunks hold.
    pub fn present_bytes(&self) -> u64 {
        self.present_bytes
    }
    pub fn data_path(&self) -> &Path {
        &self.data_path
    }
    pub fn map_path(&self) -> &Path {
        &self.map_path
    }
    /// Every chunk's state as stored: 0 empty, else the tier's number.
    pub fn raw_states(&self) -> &[u8] {
        &self.states
    }
    /// The data file itself, for positioned reads that must not wait on the map.
    pub fn data_file(&self) -> &File {
        &self.data
    }

    /// Bytes in chunk `idx` (the last one may be short).
    pub fn chunk_len(&self, idx: u64) -> u64 {
        let start = idx * self.chunk;
        self.chunk.min(self.size.saturating_sub(start))
    }

    pub fn state(&self, idx: u64) -> ChunkState {
        match self
            .states
            .get(idx as usize)
            .and_then(|&v| ChunkTier::from_u8(v))
        {
            Some(t) => ChunkState::Present(t),
            None => ChunkState::Empty,
        }
    }

    pub fn is_present(&self, idx: u64) -> bool {
        self.states.get(idx as usize).is_some_and(|&v| v != 0)
    }

    /// Writes chunk `idx` (all of it) and marks it present. The map says so on disk only after
    /// the next `checkpoint`, which first makes the data durable.
    pub fn write_chunk(&mut self, idx: u64, data: &[u8], tier: ChunkTier) -> io::Result<()> {
        if idx >= self.chunks() || data.len() as u64 != self.chunk_len(idx) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "chunk outside the file or of the wrong size",
            ));
        }
        self.data.write_all_at(data, idx * self.chunk)?;
        let s = &mut self.states[idx as usize];
        if *s == 0 {
            self.present += 1;
            self.present_bytes += data.len() as u64;
            *s = tier as u8;
        } else {
            *s = (*s).min(tier as u8);
        }
        self.dirty = true;
        Ok(())
    }

    /// Reads from chunk `idx`, starting `from` bytes in. 0 when the chunk is empty.
    pub fn read_chunk(&self, idx: u64, from: usize, buf: &mut [u8]) -> io::Result<usize> {
        if !self.is_present(idx) {
            return Ok(0);
        }
        read_exact_at(&self.data, idx * self.chunk, self.chunk_len(idx), from, buf)
    }

    /// Sets a present chunk's tier (an empty chunk stays empty).
    pub fn set_tier(&mut self, idx: u64, tier: ChunkTier) {
        if let Some(s) = self.states.get_mut(idx as usize) {
            if *s != 0 && *s != tier as u8 {
                *s = tier as u8;
                self.dirty = true;
            }
        }
    }

    /// Forgets chunk `idx`; see `evict_many`.
    pub fn evict(&mut self, idx: u64, punch: bool) -> io::Result<u64> {
        self.evict_many(&[idx], punch)
    }

    /// Forgets the chunks in `idxs`, and gives their blocks back to the disk when `punch` is
    /// set. The map saying they are gone is written first: a crash between the two must never
    /// leave a map claiming bytes that are now a hole. That map is the last durable one less
    /// these chunks, so it needs no wait for other data. Returns the bytes they held. If the
    /// map can't be written the chunks are forgotten here but keep their blocks.
    pub fn evict_many(&mut self, idxs: &[u64], punch: bool) -> io::Result<u64> {
        let mut gone = Vec::new();
        let mut freed = 0;
        for &idx in idxs {
            if !self.is_present(idx) {
                continue;
            }
            let len = self.chunk_len(idx);
            self.states[idx as usize] = 0;
            self.present -= 1;
            self.present_bytes -= len;
            self.dirty = true;
            freed += len;
            if self.saved[idx as usize] != 0 {
                self.saved[idx as usize] = 0;
                gone.push(idx);
            } else if punch {
                // Never in a durable map: nothing to rewrite before letting it go.
                let _ = punch_hole(&self.data, idx * self.chunk, len);
            }
        }
        if gone.is_empty() {
            return Ok(freed);
        }
        self.write_map(&self.saved.clone())?;
        if punch {
            // The rename must be durable before the bytes go: a crash could otherwise bring
            // back the old map over the new holes.
            sync_dir(&self.map_path);
            for idx in gone {
                let _ = punch_hole(&self.data, idx * self.chunk, self.chunk_len(idx));
            }
        }
        Ok(freed)
    }

    /// Ranges of the file (start, length) with no bytes yet, in order: what a full download
    /// would still have to fetch.
    pub fn missing_ranges(&self) -> Vec<(u64, u64)> {
        missing_ranges(&self.states, self.chunk, self.size)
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
        write_map_file(&self.map_path, states, self.size, self.chunk as u32)
    }

    /// Notes that the film was used now: the map's time says when, across restarts.
    pub(crate) fn touch(&self) {
        let map = File::options().write(true).open(&self.map_path);
        let _ = map.and_then(|f| f.set_modified(std::time::SystemTime::now()));
    }

    /// Deletes both files.
    pub fn remove(self) -> io::Result<()> {
        let _ = fs::remove_file(&self.map_path);
        fs::remove_file(&self.data_path)
    }
}

/// Replaces the map at `map_path` with `states`, all at once: a temporary file, then a rename.
fn write_map_file(map_path: &Path, states: &[u8], size: u64, chunk: u32) -> io::Result<()> {
    let bytes = encode_map(states, size, chunk);
    let tmp = map_path.with_extension("map.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_data()?;
    }
    fs::rename(&tmp, map_path)
}

/// What `strip_closed` did to one closed entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stripped {
    /// Chunks dropped from the map (their blocks punched out).
    pub chunks: u64,
    /// Bytes those chunks held.
    pub bytes: u64,
}

/// Drops the chunks of a closed entry (`<stem>.data` and `.map` in `dir`, no coordinator
/// open on them) kept only at `min_tier` or a less important tier, except where they overlap
/// the file's first `keep_head` or last `keep_tail` bytes (what opening it again reads).
/// Chunks kept for any better reason stay.
///
/// Never creates either file: a missing or unusable entry is left alone (`None`). The new map
/// is durable before any hole is punched, as in `evict_many`, and keeps the old map's
/// modification time, which is when the entry was last used.
pub(crate) fn strip_closed(
    dir: &Path,
    stem: &str,
    chunk: usize,
    min_tier: ChunkTier,
    keep_head: u64,
    keep_tail: u64,
) -> io::Result<Option<Stripped>> {
    let map_path = dir.join(format!("{stem}.map"));
    let data_path = dir.join(format!("{stem}.data"));
    let raw = match fs::read(&map_path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if raw.len() < MAP_HEADER {
        return Ok(None);
    }
    let size = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let chunk = chunk as u64;
    let Some(mut states) = parse_map(&raw, size, chunk as u32, size.div_ceil(chunk) as usize)
    else {
        return Ok(None);
    };
    let data = match OpenOptions::new().write(true).open(&data_path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if data.metadata()?.len() != size {
        return Ok(None);
    }
    let used = fs::metadata(&map_path)?.modified().ok();
    let tail_start = size.saturating_sub(keep_tail);
    let mut gone = Vec::new();
    let mut out = Stripped::default();
    for (i, st) in states.iter_mut().enumerate() {
        if *st == 0 || *st < min_tier as u8 {
            continue;
        }
        let start = i as u64 * chunk;
        let end = (start + chunk).min(size);
        if start < keep_head || end > tail_start {
            continue;
        }
        *st = 0;
        gone.push((start, end - start));
        out.chunks += 1;
        out.bytes += end - start;
    }
    if gone.is_empty() {
        return Ok(Some(out));
    }
    write_map_file(&map_path, &states, size, chunk as u32)?;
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
    Ok(Some(out))
}

/// Makes a change to the folder holding `path` (a rename, a deletion) durable, as far as the
/// platform lets us: best effort, an error changes nothing.
fn sync_dir(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = File::open(dir).and_then(|d| d.sync_all());
    }
}

/// Reads into `buf` from the chunk at `start` (`len` bytes long), `from` bytes in, until the
/// chunk or `buf` ends.
pub(crate) fn read_exact_at(
    file: &File,
    start: u64,
    len: u64,
    from: usize,
    buf: &mut [u8],
) -> io::Result<usize> {
    let avail = len.saturating_sub(from as u64);
    let want = (buf.len() as u64).min(avail) as usize;
    let mut got = 0;
    while got < want {
        let n = file.read_at(&mut buf[got..want], start + (from + got) as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "cache data file shorter than its map",
            ));
        }
        got += n;
    }
    Ok(got)
}

pub(crate) fn missing_ranges(states: &[u8], chunk: u64, size: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (i, &s) in states.iter().enumerate() {
        if s != 0 {
            continue;
        }
        let start = i as u64 * chunk;
        let len = chunk.min(size - start);
        match out.last_mut() {
            Some((a, l)) if *a + *l == start => *l += len,
            _ => out.push((start, len)),
        }
    }
    out
}

fn encode_map(states: &[u8], size: u64, chunk: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(MAP_HEADER + states.len() + 8);
    b.extend_from_slice(MAP_MAGIC);
    b.extend_from_slice(&MAP_VERSION.to_le_bytes());
    b.extend_from_slice(&chunk.to_le_bytes());
    b.extend_from_slice(&size.to_le_bytes());
    b.extend_from_slice(&(states.len() as u64).to_le_bytes());
    b.extend_from_slice(states);
    let mut h = Fnv::new();
    h.write(&b);
    b.extend_from_slice(&h.finish().to_le_bytes());
    b
}

/// The chunk states in a map file, if it is whole, undamaged and for this exact layout.
fn parse_map(b: &[u8], size: u64, chunk: u32, chunks: usize) -> Option<Vec<u8>> {
    if b.len() != MAP_HEADER + chunks + 8 || &b[..8] != MAP_MAGIC {
        return None;
    }
    let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
    let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    if u32_at(8) != MAP_VERSION
        || u32_at(12) != chunk
        || u64_at(16) != size
        || u64_at(24) != chunks as u64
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
    if states
        .iter()
        .any(|&s| s != 0 && ChunkTier::from_u8(s).is_none())
    {
        return None;
    }
    Some(states)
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
pub fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<()> {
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
    statvfs::available(dir)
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

    pub fn available(dir: &Path) -> Option<u64> {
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
        let _ = (head.blocks, head.bfree);
        // A no-op where the counts are already 64-bit; macOS's are 32.
        #[allow(clippy::useless_conversion)]
        let avail = u64::from(head.bavail);
        Some(avail.saturating_mul(unit))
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
    pub fn available(_dir: &Path) -> Option<u64> {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh, empty folder under the system temp folder, removed when dropped.
    pub struct TempDir(pub PathBuf);
    impl TempDir {
        pub fn new(tag: &str) -> TempDir {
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
    fn map_survives_reopen_and_tracks_missing_ranges() {
        let dir = TempDir::new("sparse-reopen");
        let key = CacheKey::new("film-a", 10_000);
        let mut f = SparseFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.chunks(), 10);
        f.write_chunk(0, &bytes(1024, 1), ChunkTier::Playback)
            .unwrap();
        f.write_chunk(9, &bytes(784, 9), ChunkTier::ProbeOrThumb)
            .unwrap();
        assert!(f
            .write_chunk(9, &bytes(1024, 9), ChunkTier::Playback)
            .is_err());
        f.checkpoint().unwrap();
        drop(f);
        let f = SparseFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.present(), 2);
        assert_eq!(f.present_bytes(), 1024 + 784);
        assert_eq!(f.state(9), ChunkState::Present(ChunkTier::ProbeOrThumb));
        let mut b = vec![0u8; 100];
        assert_eq!(f.read_chunk(9, 700, &mut b).unwrap(), 84);
        assert_eq!(&b[..84], &bytes(784, 9)[700..]);
        assert_eq!(f.missing_ranges(), vec![(1024, 8 * 1024)]);
    }

    #[test]
    fn a_bad_map_starts_empty_without_failing() {
        let dir = TempDir::new("sparse-corrupt");
        let key = CacheKey::new("film-b", 8192);
        let mut f = SparseFile::open(&dir.0, &key, 1024).unwrap();
        for i in 0..8 {
            f.write_chunk(i, &bytes(1024, i as u8), ChunkTier::Playback)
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
        let f = SparseFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.present(), 0);
        drop(f);

        // Cut short.
        fs::write(&map, &good[..good.len() / 2]).unwrap();
        assert_eq!(SparseFile::open(&dir.0, &key, 1024).unwrap().present(), 0);

        // Missing (the open before already deleted the bad one).
        assert!(!map.exists());
        assert_eq!(SparseFile::open(&dir.0, &key, 1024).unwrap().present(), 0);

        // For another chunk size.
        fs::write(&map, &good).unwrap();
        assert_eq!(SparseFile::open(&dir.0, &key, 2048).unwrap().present(), 0);
    }

    #[test]
    fn a_reset_data_file_never_keeps_its_old_map() {
        let dir = TempDir::new("sparse-reset");
        let key = CacheKey::new("film-r", 8192);
        let mut f = SparseFile::open(&dir.0, &key, 1024).unwrap();
        for i in 0..8 {
            f.write_chunk(i, &bytes(1024, i as u8), ChunkTier::Playback)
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
        let f = SparseFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.present(), 0);
        assert!(!map.exists(), "the old map outlived the reset");
        // Closed without writing anything: the next open must not trust the old map.
        drop(f);
        let f = SparseFile::open(&dir.0, &key, 1024).unwrap();
        assert_eq!(f.present(), 0);
        assert_eq!(f.missing_ranges(), vec![(0, 8192)]);
    }

    #[test]
    fn stripping_a_closed_entry_keeps_better_tiers_and_never_creates_files() {
        let dir = TempDir::new("sparse-strip");
        let key = CacheKey::new("film-strip", 64 << 10);
        let stem = key.file_stem();
        let cs = 4096;
        assert_eq!(
            strip_closed(&dir.0, &stem, cs, ChunkTier::ProbeOrThumb, 0, 0).unwrap(),
            None
        );
        assert!(fs::read_dir(&dir.0).unwrap().next().is_none());
        {
            let mut f = SparseFile::open(&dir.0, &key, cs).unwrap();
            f.write_chunk(0, &bytes(cs, 1), ChunkTier::ProbeOrThumb)
                .unwrap();
            f.write_chunk(5, &bytes(cs, 2), ChunkTier::ProbeOrThumb)
                .unwrap();
            f.write_chunk(6, &bytes(cs, 3), ChunkTier::Playback)
                .unwrap();
            f.write_chunk(7, &bytes(cs, 4), ChunkTier::ReadAhead)
                .unwrap();
            f.write_chunk(15, &bytes(cs, 5), ChunkTier::ProbeOrThumb)
                .unwrap();
            f.checkpoint().unwrap();
        }
        let got = strip_closed(&dir.0, &stem, cs, ChunkTier::ProbeOrThumb, 4096, 4096).unwrap();
        assert_eq!(
            got,
            Some(Stripped {
                chunks: 1,
                bytes: 4096
            })
        );
        let f = SparseFile::open(&dir.0, &key, cs).unwrap();
        assert!(f.is_present(0) && f.is_present(15), "head and tail kept");
        assert!(!f.is_present(5));
        let mut b = vec![0u8; cs];
        assert_eq!(f.read_chunk(6, 0, &mut b).unwrap(), cs);
        assert_eq!(b, bytes(cs, 3));
        assert!(f.is_present(7));
    }

    #[test]
    fn punching_frees_blocks_when_supported() {
        use std::os::unix::fs::MetadataExt;
        let dir = TempDir::new("sparse-punch");
        let supported = probe_punch_hole(&dir.0);
        let key = CacheKey::new("film-c", 64 << 10);
        let mut f = SparseFile::open(&dir.0, &key, 16 << 10).unwrap();
        for i in 0..4 {
            f.write_chunk(i, &bytes(16 << 10, 7), ChunkTier::Playback)
                .unwrap();
        }
        f.checkpoint().unwrap();
        let before = fs::metadata(f.data_path()).unwrap().blocks();
        assert_eq!(f.evict(1, supported).unwrap(), 16 << 10);
        assert_eq!(f.evict(1, supported).unwrap(), 0);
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
