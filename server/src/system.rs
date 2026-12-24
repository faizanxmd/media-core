//! The machine the server runs on, for the admin page: the library disk's size and free
//! space, memory, how busy the processor is, and whether a newer release is out.
//!
//! Linux numbers come from `/proc`; the disk from `statvfs`. Anything
//! that can't be read is left out rather than guessed.

use shared::json::Value;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use streaming::film_file;

/// Memory in bytes: (total, available).
pub fn memory() -> Option<(u64, u64)> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let field = |name: &str| -> Option<u64> {
        let line = text.lines().find(|l| l.starts_with(name))?;
        let kb: u64 = line[name.len()..]
            .trim_start_matches(':')
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        Some(kb * 1024)
    };
    Some((field("MemTotal")?, field("MemAvailable")?))
}

/// This process's resident memory in bytes.
pub fn own_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = text.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kb: u64 = line[6..].split_whitespace().next()?.parse().ok()?;
    Some(kb * 1024)
}

/// The 1-minute load average and the number of processors.
pub fn load() -> Option<(f64, usize)> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    let l: f64 = text.split_whitespace().next()?.parse().ok()?;
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    Some((l, cpus))
}

/// (busy, total) jiffies from `/proc/stat`'s first line.
fn cpu_times() -> Option<(u64, u64)> {
    parse_stat(&std::fs::read_to_string("/proc/stat").ok()?)
}

fn parse_stat(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().next()?;
    let nums: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|n| n.parse().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    let total: u64 = nums.iter().sum();
    // idle + iowait
    let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
    Some((total - idle, total))
}

/// How busy the processors are, in percent, since the last call (or the start).
pub struct Cpu {
    last: Mutex<Option<(u64, u64)>>,
}

impl Default for Cpu {
    fn default() -> Self {
        Cpu {
            last: Mutex::new(cpu_times()),
        }
    }
}

impl Cpu {
    pub fn percent(&self) -> Option<f64> {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        let (busy, all) = cpu_times()?;
        let (busy_then, all_then) = last.replace((busy, all))?;
        let passed = all.saturating_sub(all_then);
        let worked = busy.saturating_sub(busy_then) as f64;
        (passed > 0).then(|| (worked * 100.0 / passed as f64).clamp(0.0, 100.0))
    }
}

/// Where to ask for the newest release (GitHub's API).
pub const RELEASES: &str = "https://api.github.com/repos/faizanxmd/media-core/releases/latest";

/// How long an answer about releases is trusted.
const RECHECK: Duration = Duration::from_secs(6 * 3600);

/// What the newest release is, looked up now and then on a thread of its own so a page
/// never waits on GitHub.
pub struct Updates {
    url: String,
    state: Mutex<UpdateState>,
}

#[derive(Default)]
struct UpdateState {
    checked: Option<Instant>,
    checking: bool,
    latest: Option<String>,
    failed: bool,
}

impl Updates {
    pub fn new(url: impl Into<String>) -> Updates {
        Updates {
            url: url.into(),
            state: Mutex::default(),
        }
    }

    /// The newest release's version (`1.2.0`, no `v`), if known yet; starts a fresh look in
    /// the background when the last one is old.
    pub fn latest(self: &std::sync::Arc<Self>) -> (Option<String>, bool) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let due = st.checked.is_none_or(|t| t.elapsed() >= RECHECK);
        if due && !st.checking && !self.url.is_empty() {
            st.checking = true;
            let me = self.clone();
            let spawned = std::thread::Builder::new()
                .name("core-engine-updates".into())
                .spawn(move || me.check());
            if spawned.is_err() {
                st.checking = false;
            }
        }
        (st.latest.clone(), st.checking)
    }

    /// Looks now (blocking).
    pub fn check(&self) {
        let found = crate::web::ask(&self.url)
            .json()
            .ok()
            .map(|v| v.s("tag_name").trim_start_matches('v').to_string())
            .filter(|t| !t.is_empty());
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.checked = Some(Instant::now());
        st.checking = false;
        st.failed = found.is_none();
        if found.is_some() {
            st.latest = found;
        }
    }

    pub fn failed(&self) -> bool {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).failed
    }
}

/// Whether release `latest` is newer than `current` (`1.10.0` > `1.9.2`; `1.2.0` >
/// `1.2.0-rc.1`).
pub fn newer(latest: &str, current: &str) -> bool {
    fn parts(v: &str) -> (Vec<u64>, bool) {
        let v = v.trim().trim_start_matches('v');
        let (main, pre) = match v.split_once('-') {
            Some((m, _)) => (m, true),
            None => (v, false),
        };
        (
            main.split('.').map(|n| n.parse().unwrap_or(0)).collect(),
            pre,
        )
    }
    let (mut a, a_pre) = parts(latest);
    let (mut b, b_pre) = parts(current);
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    match a.cmp(&b) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => b_pre && !a_pre,
    }
}

/// Everything above as one JSON object for `/api/system`.
pub fn machine(root: &Path, cpu: &Cpu) -> Value {
    let mut v = Value::obj();
    if let Some((total, free)) = film_file::space(root) {
        let mut d = Value::obj();
        d.push("total", total as i64);
        d.push("free", free as i64);
        v.push("disk", d);
    }
    if let Some((total, avail)) = memory() {
        let mut m = Value::obj();
        m.push("total", total as i64);
        m.push("available", avail as i64);
        if let Some(own) = own_memory() {
            m.push("engine", own as i64);
        }
        v.push("memory", m);
    }
    if let Some(p) = cpu.percent() {
        v.push("cpu", (p * 10.0).round() / 10.0);
    }
    if let Some((l, n)) = load() {
        v.push("load", (l * 100.0).round() / 100.0);
        v.push("cpus", n as i64);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_meminfo_and_stat() {
        let mem = "MemTotal:       16000 kB\nMemFree:  100 kB\nMemAvailable:    8000 kB\n";
        assert_eq!(parse_meminfo(mem), Some((16_384_000, 8_192_000)));
        let stat = "cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 1 2 3 4\n";
        assert_eq!(parse_stat(stat), Some((200, 1000)));
    }

    #[test]
    fn compares_versions() {
        assert!(newer("1.10.0", "1.9.2"));
        assert!(newer("v0.2.0", "0.1.9"));
        assert!(newer("1.2.0", "1.2.0-rc.1"));
        assert!(!newer("1.2.0-rc.1", "1.2.0"));
        assert!(!newer("1.2.0", "1.2.0"));
        assert!(!newer("0.1.0", "0.2.0"));
    }

    #[test]
    fn this_machine_reports_something() {
        let v = machine(&std::env::temp_dir(), &Cpu::default());
        if cfg!(target_os = "linux") {
            assert!(v.get("memory").is_some());
            assert!(v.get("disk").is_some());
            let cpu = v.n("cpu");
            assert!((0.0..=100.0).contains(&cpu));
        }
    }
}
