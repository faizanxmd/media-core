//! Looking into a release before it is taken: what its file really holds, whatever its name
//! says. For that it goes into the TorBox account for a moment.

use crate::choosing::index::Release;
use crate::pictures::making::{black_bars_at, OPEN_CHUNK};
use crate::torbox::account::Account;
use crate::torbox::{media_of, Identity, TorBox};
use shared::bytes::Who;
use shared::container::{self, Demuxer};
use shared::json::Value;
use shared::Us;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Longest one release is looked into while its finder waits.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long a look is remembered, so that other preferences don't mean looking again.
const REMEMBERED: Duration = Duration::from_secs(6 * 3600);

/// What a look showed: nothing when the release couldn't be read.
#[derive(Clone, Debug, Default)]
pub struct Look {
    /// The file's picture, sound and subtitles, as the library writes them.
    pub media: Option<Value>,
    pub spot: Option<Spot>,
}

/// The shape of the picture inside its black bars, in one place of the film. Other scenes
/// may differ, so it is shown but never decides.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub ratio: f64,
    /// Seconds into the film.
    pub at: u64,
}

/// The looks taken, by the release's hash.
#[derive(Default)]
pub struct Looks {
    taken: Mutex<HashMap<String, (Look, Instant)>>,
    /// Releases that are in the account only while they are looked into.
    borrowed: Mutex<HashSet<String>>,
}

impl Looks {
    fn taken(&self) -> MutexGuard<'_, HashMap<String, (Look, Instant)>> {
        self.taken.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn borrowed(&self) -> MutexGuard<'_, HashSet<String>> {
        self.borrowed.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The look taken at a release before.
    pub fn at(&self, hash: &str) -> Option<Look> {
        let taken = self.taken();
        let (look, at) = taken.get(hash)?;
        (at.elapsed() < REMEMBERED).then(|| look.clone())
    }

    /// Whether a torrent is in the account only for a look, and so not in the library.
    pub fn borrows(&self, hash: &str) -> bool {
        self.borrowed().contains(&hash.to_ascii_lowercase())
    }

    /// Looks into a release that is ready at TorBox, and remembers what was there. `mine`:
    /// it is in the account already, and stays. `measure`: look for black bars too.
    pub fn take(&self, tb: &TorBox, r: &Release, mine: bool, measure: bool) -> Look {
        let look = self.look(tb, r, mine, measure).unwrap_or_default();
        let mut taken = self.taken();
        taken.retain(|_, (_, at)| at.elapsed() < REMEMBERED);
        taken.insert(r.hash.clone(), (look.clone(), Instant::now()));
        look
    }

    /// It is opened like any film, so it waits its turn behind whoever is watching, and when
    /// it is picked its beginning is here already.
    fn look(&self, tb: &TorBox, r: &Release, mine: bool, measure: bool) -> Option<Look> {
        let mut borrowed = (!mine).then(|| Borrowed::new(self, &tb.account, &r.hash));
        let torrent = tb.account.add_release(&r.hash, true).ok()?;
        if let Some(b) = &mut borrowed {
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
        let spot = measure.then(|| spot(film.as_mut(), &media)).flatten();
        drop(done);
        src.cancel();
        let media = Some(media);
        Some(Look { media, spot })
    }
}

/// A release in the account for a look: it leaves again however the look ends.
struct Borrowed<'a> {
    looks: &'a Looks,
    account: &'a Account,
    hash: String,
    torrent: u64,
}

impl<'a> Borrowed<'a> {
    fn new(looks: &'a Looks, account: &'a Account, hash: &str) -> Self {
        let hash = hash.to_ascii_lowercase();
        looks.borrowed().insert(hash.clone());
        Borrowed {
            looks,
            account,
            hash,
            torrent: 0,
        }
    }
}

impl Drop for Borrowed<'_> {
    fn drop(&mut self) {
        if self.torrent > 0 {
            let _ = self.account.delete(self.torrent);
        }
        self.looks.borrowed().remove(&self.hash);
    }
}

/// Measures the picture a third of the way in. A frame wider than 16:9 shows its shape by
/// itself.
fn spot(film: &mut dyn Demuxer, media: &Value) -> Option<Spot> {
    let (w, h) = (media.n("w"), media.n("h"));
    if w <= 0.0 || h <= 0.0 || w / h > 1.86 {
        return None;
    }
    let at = match media.n("dur") {
        long if long > 600.0 => (long / 3.0) as u64,
        _ => 300,
    };
    let said = black_bars_at(film, Us::from_secs(at as i64))?;
    let ratio = ratio_of(&said)?;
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
