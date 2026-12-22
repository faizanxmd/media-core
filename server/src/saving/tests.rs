//! A library folder made for one test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new(name: &str) -> Folder {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let at = format!("core-engine-saving-{name}-{}-{n}", std::process::id());
        let at = std::env::temp_dir().join(at);
        let _ = std::fs::remove_dir_all(&at);
        std::fs::create_dir_all(&at).unwrap();
        Folder(at)
    }

    pub fn put(&self, file: &str, size: usize) -> PathBuf {
        let file = self.0.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, vec![0u8; size]).unwrap();
        file
    }

    pub fn files(&self, folder: &str) -> Vec<String> {
        let files = std::fs::read_dir(self.0.join(folder)).unwrap();
        let name = |f: std::fs::DirEntry| f.file_name().into_string().unwrap();
        let mut names: Vec<_> = files.map(|f| name(f.unwrap())).collect();
        names.sort();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
