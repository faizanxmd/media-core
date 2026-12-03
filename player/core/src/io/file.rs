use super::{ByteSource, SourceStats};
use crate::error::Result;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_os = "linux")]
mod advise {
    use std::fs::File;
    use std::os::fd::AsRawFd;

    const POSIX_FADV_SEQUENTIAL: i32 = 2;
    const POSIX_FADV_WILLNEED: i32 = 3;

    extern "C" {
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }

    pub fn sequential(file: &File) {
        // SAFETY: `as_raw_fd` is a valid open file descriptor; `posix_fadvise` is advisory.
        unsafe {
            posix_fadvise(file.as_raw_fd(), 0, 0, POSIX_FADV_SEQUENTIAL);
        }
    }

    pub fn will_need(file: &File, offset: u64, len: u64) {
        if let (Ok(off), Ok(l)) = (i64::try_from(offset), i64::try_from(len)) {
            // SAFETY: `as_raw_fd` is a valid open file descriptor; `posix_fadvise` is advisory.
            unsafe {
                posix_fadvise(file.as_raw_fd(), off, l, POSIX_FADV_WILLNEED);
            }
        }
    }
}

/// A local file: offline copies on the device, and every test on the desktop.
pub struct FileSource {
    file: File,
    len: u64,
    read: AtomicU64,
}

impl FileSource {
    pub fn open(path: &str) -> Result<FileSource> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        #[cfg(target_os = "linux")]
        advise::sequential(&file);
        Ok(FileSource {
            file,
            len,
            read: AtomicU64::new(0),
        })
    }
}

impl ByteSource for FileSource {
    fn len(&self) -> Option<u64> {
        Some(self.len)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if offset >= self.len {
            return Ok(0);
        }
        let n = self.file.read_at(buf, offset)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
    fn will_read(&self, offset: u64) {
        #[cfg(target_os = "linux")]
        if offset < self.len {
            advise::will_need(&self.file, offset, (2 << 20).min(self.len - offset));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = offset;
    }
    fn stats(&self) -> SourceStats {
        SourceStats {
            bytes_in: self.read.load(Ordering::Relaxed),
            ..Default::default()
        }
    }
}
