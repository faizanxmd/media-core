//! Looking into a release before it is taken: what its file really holds, whatever its name
//! says. For that it goes into the TorBox account for a moment.

use super::measured::Measured;
use crate::choosing::index::Release;
use crate::pictures::making::black_bars_at;
use crate::torbox::account::Account;
use crate::torbox::{media_of, Identity, TorBox, Torrent};
use shared::bytes::Who;
use shared::container::{self, Demuxer, OPEN_CHUNK};
use shared::json::Value;
use shared::Us;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

/// Longest one release is looked into while its finder waits.
const PATIENCE: Duration = Duration::from_secs(30);
/// Retain ownership claims long enough to cover slow account requests.
const CLAIM_LIFE: Duration = Duration::from_secs(6 * 3600);
/// Longest it takes TorBox to put a release in the account and list it.
const ADDING: Duration = Duration::from_secs(60);

/// What a look showed: nothing when the release couldn't be read.
#[derive(Clone, Debug, Default)]
pub struct Look {
    /// The file's picture, sound and subtitles, as the library writes them.
    pub media: Option<Value>,
    pub spot: Option<Spot>,
    /// A framing request has already tried to measure the picture, even if it failed.
    pub tried_spot: bool,
}

/// The shape of the picture inside its black bars, in one place of the film. Other scenes
/// may differ, so it is shown but never decides.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub ratio: f64,
    /// Seconds into the film.
    pub at: u64,
}

impl Spot {
    pub(super) fn to_json(self) -> Value {
        let mut spot = Value::obj();
        spot.push("ratio", self.ratio);
        spot.push("at", self.at as i64);
        spot
    }
}

/// File observations are per file. Account operations are per torrent.
#[derive(Default)]
pub struct Looks {
    taken: Measured,
    active: Mutex<HashSet<String>>,
    /// Releases that are in the account only while they are looked into, and when it was
    /// last seen what is in there.
    borrowed: Mutex<HashMap<String, Instant>>,
    /// Releases the owner added, and when. One of these stays, whoever is looking into it.
    claimed: Mutex<HashMap<String, Instant>>,
    /// Read while a borrowed release leaves, so that it can't be claimed halfway.
    leaving: RwLock<()>,
}

/// What was in the account before a search looked into anything.
pub struct Before {
    torrents: Vec<Torrent>,
    at: Instant,
}

impl Before {
    pub fn now(account: &Account) -> Result<Before, String> {
        let at = Instant::now();
        let torrents = account.torrents_now()?;
        Ok(Before { torrents, at })
    }
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Looks {
    pub fn open(path: Option<std::path::PathBuf>) -> Self {
        Self {
            taken: Measured::open(path),
            ..Self::default()
        }
    }

    pub fn at(&self, hash: &str, filename: &str) -> Option<Look> {
        self.taken.get(hash, filename)
    }

    pub fn active(&self, hash: &str) -> bool {
        lock(&self.active).contains(hash)
    }

    /// Reserve before spawning so that a second search sees the work already underway.
    pub(super) fn reserve(self: &Arc<Self>, release: Release) -> Option<Inspection> {
        let mut active = lock(&self.active);
        if !active.insert(release.hash.clone()) {
            return None;
        }
        Some(Inspection {
            looks: self.clone(),
            release,
        })
    }

    pub(super) fn save(&self) {
        self.taken.save();
    }

    /// Whether a torrent is in the account only for a look, and so not in the library.
    pub fn borrows(&self, hash: &str) -> bool {
        let hash = hash.to_ascii_lowercase();
        let since = lock(&self.borrowed).get(&hash).copied();
        since.is_some_and(|since| !self.is_claimed(&hash, since))
    }

    /// The owner is about to add this release: from now on no look takes it away again.
    pub fn claim(&self, hash: &str) {
        let _none = self.leaving.write().unwrap_or_else(PoisonError::into_inner);
        let mut claimed = lock(&self.claimed);
        claimed.retain(|_, at| at.elapsed() < CLAIM_LIFE);
        claimed.insert(hash.to_ascii_lowercase(), Instant::now());
    }

    /// Whether the owner added it too late to be in what the account held at `since`.
    fn is_claimed(&self, hash: &str, since: Instant) -> bool {
        let claimed = lock(&self.claimed).get(hash).copied();
        claimed.is_some_and(|at| at + ADDING >= since)
    }

    /// Looks into a release that is ready at TorBox, and remembers what was there. What was
    /// in the account `before` stays. `measure`: look for black bars too.
    pub fn take(&self, tb: &TorBox, r: &Release, before: &Before, measure: bool) -> Look {
        self.look(tb, r, before, measure).unwrap_or_else(|| {
            let failed = Look {
                tried_spot: measure,
                ..Look::default()
            };
            self.taken.put(&r.hash, &r.filename, failed.clone());
            failed
        })
    }

    /// It is opened like any film, so it waits its turn behind whoever is watching, and when
    /// it is picked its beginning is here already.
    fn look(&self, tb: &TorBox, r: &Release, before: &Before, measure: bool) -> Option<Look> {
        let mut there = before.torrents.iter();
        let mine = there.any(|t| t.hash.eq_ignore_ascii_case(&r.hash));
        let mut borrowed = (!mine).then(|| Borrowed::new(self, &tb.account, &r.hash, before.at));
        let torrent = tb.account.add_release(&r.hash, true).ok()?;
        if torrent == 0 {
            return None;
        }
        // TorBox may answer with an equal torrent under another hash, which can be the owner's.
        let added = !before.torrents.iter().any(|t| t.id == torrent);
        if let Some(b) = borrowed.as_mut().filter(|_| added) {
            b.torrent = torrent;
        }
        let t = tb.account.torrent(torrent).ok()??;
        let file = t.film(&r.filename).filter(|_| t.ready)?;
        let identity = Identity {
            hash: t.hash.trim().to_ascii_lowercase(),
            size: file.size,
        };
        let bytes = tb.open_known(t.id, file.id, Some(identity), Who::Looking);
        let src = bytes.ok()?.src;
        let (done, slow) = mpsc::channel::<()>();
        let late = src.clone();
        std::thread::spawn(move || {
            if slow.recv_timeout(PATIENCE) == Err(RecvTimeoutError::Timeout) {
                late.cancel();
            }
        });
        let mut film = container::open_with_chunk(src.clone(), OPEN_CHUNK).ok()?;
        let media = media_of(film.as_ref(), &file.short_name, file.size);
        // Publish the header before seeking, decoding, or waiting for TorBox cleanup.
        let mut look = Look {
            media: Some(media.clone()),
            ..Look::default()
        };
        self.taken.put(&r.hash, &r.filename, look.clone());
        if measure {
            look.spot = spot(film.as_mut(), &media);
            look.tried_spot = true;
            self.taken.put(&r.hash, &r.filename, look.clone());
        }
        drop(done);
        src.cancel();
        Some(look)
    }
}

/// Releasing the reservation also covers failed account lookups and thread startup.
pub(super) struct Inspection {
    pub release: Release,
    looks: Arc<Looks>,
}

impl Drop for Inspection {
    fn drop(&mut self) {
        lock(&self.looks.active).remove(&self.release.hash);
    }
}

/// A release in the account for a look: it leaves again however the look ends.
struct Borrowed<'a> {
    looks: &'a Looks,
    account: &'a Account,
    hash: String,
    since: Instant,
    /// 0 while there is nothing to take away.
    torrent: u64,
}

impl<'a> Borrowed<'a> {
    fn new(looks: &'a Looks, account: &'a Account, hash: &str, since: Instant) -> Self {
        let hash = hash.to_ascii_lowercase();
        lock(&looks.borrowed).insert(hash.clone(), since);
        Borrowed {
            looks,
            account,
            hash,
            since,
            torrent: 0,
        }
    }
}

impl Drop for Borrowed<'_> {
    fn drop(&mut self) {
        let leaving = self.looks.leaving.read();
        let _whole = leaving.unwrap_or_else(PoisonError::into_inner);
        if self.torrent > 0 && !self.looks.is_claimed(&self.hash, self.since) {
            let _ = self.account.delete(self.torrent);
        }
        lock(&self.looks.borrowed).remove(&self.hash);
    }
}

/// Measures the picture a third of the way in. A frame wider than 16:9 shows its shape by
/// itself.
fn spot(film: &mut dyn Demuxer, media: &Value) -> Option<Spot> {
    let (w, h) = (media.n("w"), media.n("h"));
    if w <= 0.0 || h <= 0.0 || w / h > 1.86 {
        return None;
    }
    // The crop is measured in pixels. Convert it to the shape seen on screen.
    let dar = media.n("dar");
    let pixel_aspect = if dar > 0.0 { dar * h / w } else { 1.0 };
    let at = match media.n("dur") {
        long if long > 600.0 => (long / 3.0) as u64,
        _ => 300,
    };
    let said = black_bars_at(film, Us::from_secs(at as i64))?;
    let ratio = ratio_of(&said)? * pixel_aspect;
    Some(Spot { ratio, at })
}

/// The shape of the last `crop=W:H:X:Y` ffmpeg said.
fn ratio_of(said: &str) -> Option<f64> {
    let crop = said.split_whitespace().rev();
    let mut crop = crop.filter_map(|word| word.strip_prefix("crop="));
    let mut sides = crop.next()?.split(':').map(str::parse::<f64>);
    let (w, h) = (sides.next()?.ok()?, sides.next()?.ok()?);
    (w > 0.0 && h > 0.0).then_some(w / h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::choosing::finding::progress;

    #[test]
    fn headers_and_samples_are_visible_while_another_file_is_still_open() {
        let looks = Arc::new(Looks::default());
        let one = Release::owned("one", "one.mkv", 100);
        let first = looks.reserve(one.clone()).unwrap();
        assert!(looks.reserve(one.clone()).is_none());
        let other = Release::owned("two", "two.mkv", 100);
        let second = looks.reserve(other.clone()).unwrap();
        let files = Value::from(vec![one.to_json(), other.to_json()]);
        let mut media = Value::obj();
        media.push("dar", 1.778);
        let mut look = Look {
            media: Some(media),
            ..Look::default()
        };
        looks.taken.put("one", "one.mkv", look.clone());
        let output = progress(&looks, &files);
        let rows = output.get("measurements").unwrap().arr();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].n("dar"), 1.778);
        assert!(rows[0].get("spot").is_none());
        look.spot = Some(Spot {
            ratio: 2.39,
            at: 200,
        });
        looks.taken.put("one", "one.mkv", look);
        drop(first);
        let output = progress(&looks, &files);
        assert_eq!(output.get("reading").unwrap().bool(), Some(true));
        let row = &output.get("measurements").unwrap().arr()[0];
        assert_eq!(row.get("spot").unwrap().n("ratio"), 2.39);
        drop(second);
        assert_eq!(
            progress(&looks, &files).get("reading").unwrap().bool(),
            Some(false)
        );
    }
}
