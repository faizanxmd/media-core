//! Files of our own: saving one so that it is never left half written, and reading it.

use shared::json::{self, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Writes `path` whole or not at all, readable only by this user: into a file of its own
/// beside it, which then takes its place. Two writers never meet, and a power cut leaves the
/// old file as it was.
pub(crate) fn save_whole(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let tmp = path.with_file_name(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let res = write_private(&tmp, data).and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// The entries of a JSON file that is one object; none when it isn't there.
pub(crate) fn read_map(path: &Path) -> HashMap<String, Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    match json::parse(&text) {
        Ok(Value::Obj(entries)) => entries.into_iter().collect(),
        _ => HashMap::new(),
    }
}

/// Writes the entries as `read_map` reads them, in order of their names.
pub(crate) fn save_map(path: &Path, entries: HashMap<String, Value>) -> std::io::Result<()> {
    let mut entries: Vec<(String, Value)> = entries.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    save_whole(path, Value::Obj(entries).to_json().as_bytes())
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut how = std::fs::OpenOptions::new();
    how.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut how, 0o600);
    let mut f = how.open(path)?;
    f.write_all(data)?;
    f.sync_all()
}
