//! Releases the owner deleted that may still be in the account. TorBox doesn't always answer,
//! so each is written down here first. From then on it is in the library no more, and TorBox
//! is asked to delete it until it doesn't list it.

use super::account::Account;
use crate::disk::{read_map, save_whole};
use shared::json::Value;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

#[derive(Default)]
pub struct Leaving {
    path: Option<PathBuf>,
    hashes: Mutex<BTreeSet<String>>,
    /// Held while TorBox is asked, so that nothing goes that is being added again.
    asking: Mutex<()>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Leaving {
    pub fn load(path: Option<PathBuf>) -> Leaving {
        let known = path.as_deref().map(read_map).unwrap_or_default();
        Leaving {
            path,
            hashes: Mutex::new(known.into_keys().collect()),
            asking: Mutex::default(),
        }
    }

    /// The hashes of those that are leaving. None is added or taken off while this is held.
    pub fn now(&self) -> MutexGuard<'_, BTreeSet<String>> {
        lock(&self.hashes)
    }

    fn change(&self, how: impl FnOnce(&mut BTreeSet<String>)) -> std::io::Result<()> {
        let mut now = self.now();
        let mut next = now.clone();
        how(&mut next);
        if next == *now {
            return Ok(());
        }
        if let Some(path) = &self.path {
            let all = next.iter().map(|h| (h.clone(), true.into())).collect();
            save_whole(path, Value::Obj(all).to_json().as_bytes())?;
        }
        *now = next;
        Ok(())
    }

    pub fn add(&self, hashes: impl IntoIterator<Item = String>) -> std::io::Result<()> {
        self.change(|all| all.extend(hashes))
    }

    /// The owner is about to add this release again: it stays. Waits while TorBox is asked.
    pub fn stay(&self, hash: &str) -> std::io::Result<()> {
        let _none = lock(&self.asking);
        self.change(|all| {
            all.remove(&hash.to_ascii_lowercase());
        })
    }

    /// Asks TorBox to delete them. One it doesn't list any more is done.
    pub fn ask(&self, account: &Account) -> Result<(), String> {
        let _one = lock(&self.asking);
        let all = self.now().clone();
        if all.is_empty() {
            return Ok(());
        }
        let there = account.torrents_now()?;
        let mut gone = vec![];
        let mut last = Ok(());
        for hash in all {
            match there.iter().find(|t| t.hash.eq_ignore_ascii_case(&hash)) {
                Some(t) => last = account.delete(t.id).and(last),
                None => gone.push(hash),
            }
        }
        let kept = self.change(|all| all.retain(|h| !gone.contains(h)));
        kept.map_err(|e| e.to_string()).and(last)
    }
}
