//! Read-only loader for legacy v1 `watch.json` files (used to migrate history into the v2
//! library) plus the shared `WState` shape, `now()`, and `write_atomic()`.

use crate::json::{self, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WState {
    #[serde(default)]
    pub pos: i64,
    #[serde(default, skip_serializing_if = "crate::json::is_zero_i64")]
    pub dur: i64,
    #[serde(default)]
    pub watched: bool,
    #[serde(default, skip_serializing_if = "crate::json::is_zero_i64")]
    pub plays: i64,
    #[serde(default)]
    pub at: f64,
}

impl WState {
    pub fn to_json(self) -> Value {
        json::to_value(&self)
    }

    fn from_json(v: &Value) -> WState {
        json::from_value(v).unwrap_or_default()
    }
}

/// Unix seconds, to the millisecond.
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64 / 1000.0)
}

/// Read-only snapshot of v1 watch states (`watch.json` import or v2-backed view).
#[derive(Default)]
pub struct Watch {
    m: BTreeMap<String, WState>,
    sequences: BTreeMap<String, Vec<(String, i64)>>,
}

impl Watch {
    pub fn memory() -> Watch {
        Watch::default()
    }

    /// Reads a legacy `watch.json` file for one-time migration into the v2 library.
    pub fn load(path: &Path) -> Watch {
        let mut w = Watch::memory();
        let Ok(s) = std::fs::read_to_string(path) else {
            return w;
        };
        let Ok(Value::Obj(entries)) = json::parse(&s) else {
            eprintln!(
                "core-engine: {} is damaged; ignoring legacy watch file",
                path.display()
            );
            return w;
        };
        for (id, v) in entries {
            if !matches!(v, Value::Obj(_)) {
                continue;
            }
            if let Some(Value::Obj(seqs)) = v.get("sequences") {
                let recent = seqs
                    .iter()
                    .filter_map(|(session, n)| match n {
                        Value::Num(n) => Some((session.clone(), *n as i64)),
                        _ => None,
                    })
                    .collect();
                w.sequences.insert(id.clone(), recent);
            }
            let mut st = WState::from_json(&v);
            if st.watched && st.pos > 0 {
                st.watched = false;
            }
            w.m.insert(id, st);
        }
        w
    }

    pub fn get(&self, id: &str) -> Option<WState> {
        self.m.get(id).copied()
    }

    pub(crate) fn sequences(&self, id: &str) -> Vec<(String, i64)> {
        self.sequences.get(id).cloned().unwrap_or_default()
    }

    pub fn entries(&self) -> Vec<(String, WState)> {
        self.m.iter().map(|(k, v)| (k.clone(), *v)).collect()
    }

    pub fn view(states: impl IntoIterator<Item = (String, WState)>) -> Watch {
        Watch {
            m: states.into_iter().collect(),
            sequences: BTreeMap::new(),
        }
    }
}

/// Writes `path` whole or not at all: a temporary file beside it (`0600`), then atomic rename.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}
