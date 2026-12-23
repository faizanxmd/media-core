//! Fetching where a seek is about to land: what it will read first, and doing so once a finger
//! rests on the scrub bar.

use crate::playing::media::Manifest;
use shared::Us;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A drag rests this long (no newer scrub or hint) before its landing is fetched ahead.
pub const AHEAD_SETTLE: Duration = Duration::from_millis(350);
/// A landing's warm-up covers this much film from its keyframe...
const AHEAD_SPAN: Us = Us::from_secs(6);
/// ...in no more bytes than this, and no fewer (a keyframe with nothing indexed after it).
const AHEAD_MAX: u64 = 16 << 20;
const AHEAD_MIN: u64 = 1 << 20;
/// A seek's first bytes further than this before the keyframe's are fetched apart, this many.
const AHEAD_HEAD_GAP: u64 = 1 << 20;
const AHEAD_HEAD: u64 = 256 << 10;

/// What a landing reads first: its keyframe and the file's byte ranges `(offset, len)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landing {
    pub keyframe: Us,
    pub ranges: Vec<(u64, u64)>,
}

impl Landing {
    /// For diagnostics.
    pub fn detail(&self, to: Us) -> String {
        let mut s = format!("to_ms={} kf_ms={}", to.ms(), self.keyframe.ms());
        for (off, len) in &self.ranges {
            s += &format!(" range={off}+{len}");
        }
        s
    }
}

impl Manifest {
    /// The bytes a seek to `to` reads first, by the index, in a file of `file_len` bytes:
    /// from where the seek starts reading through about `AHEAD_SPAN` of film, bounded.
    /// None without an index.
    pub fn landing(&self, to: Us, file_len: u64) -> Option<Landing> {
        let idx = &self.index;
        let i = idx.partition_point(|k| k.time <= to).checked_sub(1).or(
            // Before the first keyframe a seek lands on the first.
            (!idx.is_empty()).then_some(0),
        )?;
        let k = idx[i];
        let at = k.at.max(k.head);
        if at >= file_len {
            return None;
        }
        let until = k.time + AHEAD_SPAN;
        let next = idx[i + 1..]
            .iter()
            .find(|n| n.time >= until)
            .map(|n| n.head)
            .filter(|&e| e > at)
            .unwrap_or(file_len);
        let end = next.clamp(at + AHEAD_MIN, at + AHEAD_MAX).min(file_len);
        let mut ranges = Vec::with_capacity(2);
        let head = k.head.min(at);
        if at - head <= AHEAD_HEAD_GAP {
            ranges.push((head, end - head));
        } else {
            ranges.push((head, AHEAD_HEAD));
            ranges.push((at, end - at));
        }
        Some(Landing {
            keyframe: k.time,
            ranges,
        })
    }
}

/// Fetches where a drag settles, ahead of the landing that likely follows: each scrub or
/// hint restarts a short wait, and once the drag has rested `AHEAD_SETTLE` its landing's
/// bytes go to `fetch` (a cache's low-priority prefetch, where a newer landing replaces what
/// is left of an older one). A seek in the meantime calls it off, and `forget` drops what is
/// still queued: the seek reads those bytes itself. Nothing here touches a stream, its position or
/// what was watched. One thread, started at the first hint, ends with this.
pub struct ScrubAhead {
    inner: Arc<Ahead>,
}

type Fetch = Box<dyn Fn(Us, &Landing) + Send>;

struct Ahead {
    m: Mutex<AheadState>,
    cv: Condvar,
    forget: Box<dyn Fn() + Send + Sync>,
}

impl Ahead {
    fn lock(&self) -> MutexGuard<'_, AheadState> {
        self.m.lock().unwrap_or_else(|p| p.into_inner())
    }
}

struct AheadState {
    /// The latest place asked, and when.
    hint: Option<(Us, Instant)>,
    /// What the worker needs, until it starts.
    job: Option<(Arc<Manifest>, u64, Fetch)>,
    /// The first range last fetched: the same landing twice in a row goes once.
    last: Option<(u64, u64)>,
    closed: bool,
}

impl ScrubAhead {
    /// For `manifest`'s film, `file_len` bytes long.
    pub fn new(
        manifest: Arc<Manifest>,
        file_len: u64,
        fetch: impl Fn(Us, &Landing) + Send + 'static,
        forget: impl Fn() + Send + Sync + 'static,
    ) -> ScrubAhead {
        ScrubAhead {
            inner: Arc::new(Ahead {
                m: Mutex::new(AheadState {
                    hint: None,
                    job: Some((manifest, file_len, Box::new(fetch))),
                    last: None,
                    closed: false,
                }),
                cv: Condvar::new(),
                forget: Box::new(forget),
            }),
        }
    }

    /// The drag is at `to` now. The same place again (a held key pinned at the film's end
    /// repeats it) keeps the wait already running: resting there is what settling means.
    pub fn hint(&self, to: Us) {
        let mut s = self.inner.lock();
        if s.closed || s.hint.is_some_and(|(at, _)| at == to) {
            return;
        }
        s.hint = Some((to, Instant::now()));
        if let Some(job) = s.job.take() {
            let inner = self.inner.clone();
            let started = std::thread::Builder::new()
                .name("core-engine-scrub-ahead".into())
                .spawn(move || ahead(inner, job));
            if started.is_err() {
                // No thread: no fetching ahead, and nothing else changes.
                s.closed = true;
            }
        }
        drop(s);
        self.inner.cv.notify_all();
    }

    /// A seek: what was hinted is not fetched ahead.
    pub fn cancel(&self) {
        let mut s = self.inner.lock();
        s.hint = None;
        let fetched = s.last.take().is_some();
        drop(s);
        if fetched {
            (self.inner.forget)();
        }
    }
}

impl Drop for ScrubAhead {
    fn drop(&mut self) {
        self.inner.lock().closed = true;
        self.inner.cv.notify_all();
    }
}

fn ahead(inner: Arc<Ahead>, (manifest, file_len, fetch): (Arc<Manifest>, u64, Fetch)) {
    let mut s = inner.lock();
    loop {
        if s.closed {
            return;
        }
        let Some((to, at)) = s.hint else {
            s = inner.cv.wait(s).unwrap_or_else(|p| p.into_inner());
            continue;
        };
        let rest = AHEAD_SETTLE.saturating_sub(at.elapsed());
        if !rest.is_zero() {
            s = inner
                .cv
                .wait_timeout(s, rest)
                .unwrap_or_else(|p| p.into_inner())
                .0;
            continue;
        }
        s.hint = None;
        let Some(landing) = manifest.landing(to, file_len) else {
            continue;
        };
        let first = landing.ranges.first().copied();
        if s.last == first {
            continue;
        }
        s.last = first;
        // Under the lock, so a seek's `cancel` comes wholly before or after it: never a
        // landing queued just after the seek forgot the last one. (`fetch` only queues.)
        fetch(to, &landing);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::bytes::{ByteSource, FileSource, Source};
    use shared::container::{self, IndexedKeyframe};
    use shared::media::{Kind, MediaInfo};
    use shared::Result;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn clip(name: &str) -> Source {
        let p = format!("{}/../shared/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
        Arc::new(FileSource::open(&p).unwrap())
    }

    /// A file that notes every offset read.
    struct Noted {
        inner: Source,
        reads: Mutex<Vec<u64>>,
    }

    impl ByteSource for Noted {
        fn len(&self) -> Option<u64> {
            self.inner.len()
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            self.reads.lock().unwrap().push(offset);
            self.inner.read_at(offset, buf)
        }
    }

    fn covered(l: &Landing, at: u64) -> bool {
        l.ranges.iter().any(|&(o, n)| (o..o + n).contains(&at))
    }

    /// The index's bytes are where a real seek reads: every read a landing makes, up to its
    /// keyframe, falls in what is fetched ahead, and the first range starts where it reads.
    /// Small read chunks, so the reads say where the seek went.
    #[test]
    fn a_landing_fetches_exactly_where_the_seek_reads() {
        for name in ["clip.mkv", "clip.mp4", "frag-sidx.mp4"] {
            let noted = Arc::new(Noted {
                inner: clip(name),
                reads: Mutex::default(),
            });
            let len = noted.len().unwrap();
            let open = || container::open_with_chunk(noted.clone(), 4096).unwrap();
            let d = open();
            let man = Manifest {
                info: d.info().clone(),
                keyframes: d.keyframes().to_vec(),
                index: d.keyframe_index(),
            };
            assert!(
                man.index.len() > 1 && man.index.len() == man.keyframes.len(),
                "{name}: {} indexed",
                man.index.len()
            );
            // And together the stretches between them are the rest of the file.
            let weight = man.weight(len);
            assert_eq!(weight.len(), man.keyframes.len(), "{name}");
            let whole: u64 = weight.iter().map(|n| u64::from(*n)).sum();
            assert_eq!(whole, len - man.index[0].head, "{name}");
            let video = man.info.of_kind(Kind::Video).next().unwrap().id;
            let mut checked = 0;
            for (i, k) in man.index.iter().enumerate() {
                assert_eq!(k.time, man.keyframes[i], "{name}");
                assert!(k.head <= k.at && k.at < len, "{name} {k:?}");
                // Between two keyframes: the one before is where it lands.
                for to in [k.time, k.time + Us::from_ms(10)] {
                    let landing = man.landing(to, len).unwrap();
                    assert_eq!(landing.keyframe, k.time, "{name} {to:?}");
                    let mut d = open();
                    noted.reads.lock().unwrap().clear();
                    assert_eq!(d.seek(to).unwrap(), k.time, "{name}");
                    let kf = loop {
                        let p = d.read().unwrap();
                        if p.track == video && p.key {
                            break p;
                        }
                    };
                    assert_eq!(kf.pts, k.time, "{name}");
                    assert!(
                        covered(&landing, kf.pos),
                        "{name} {to:?} {landing:?} {}",
                        kf.pos
                    );
                    let reads = noted.reads.lock().unwrap().clone();
                    if reads.is_empty() || name.starts_with("frag") {
                        // Still buffered from opening: nothing to fetch. A fragmented file's
                        // seek also rereads the start's samples of a track whose fragment there
                        // isn't scanned yet: bytes opening read already.
                        continue;
                    }
                    checked += 1;
                    for r in &reads {
                        assert!(covered(&landing, *r), "{name} {to:?} {landing:?} read {r}");
                    }
                    // Where it starts reading, give or take a fragment's header (a fragment
                    // already scanned is read from its samples).
                    let first = *reads.iter().min().unwrap();
                    let start = landing.ranges[0].0;
                    assert!(
                        first >= start && first - start < 4096,
                        "{name} {to:?}: reads from {first}, fetched from {start}"
                    );
                }
            }
            if !name.starts_with("frag") {
                assert!(checked >= man.index.len(), "{name}: {checked} seeks read");
            }
        }
    }

    fn manifest(index: &[(i64, u64, u64)]) -> Manifest {
        Manifest {
            info: MediaInfo::default(),
            keyframes: index.iter().map(|k| Us::from_secs(k.0)).collect(),
            index: index
                .iter()
                .map(|&(t, head, at)| IndexedKeyframe {
                    time: Us::from_secs(t),
                    head,
                    at,
                })
                .collect(),
        }
    }

    #[test]
    fn a_landing_covers_a_few_seconds_within_bounds() {
        const MB: u64 = 1 << 20;
        let m = manifest(&[
            (0, 0, 0),
            (4, 3 * MB, 3 * MB + 100),
            (8, 6 * MB, 6 * MB),
            (12, 40 * MB, 40 * MB),
            (16, 41 * MB, 44 * MB),
        ]);
        let len = 100 * MB;
        let at = |s: i64| m.landing(Us::from_secs(s), len).unwrap();
        // Up to the keyframe `AHEAD_SPAN` on: 0 s reads to the 8 s keyframe.
        assert_eq!(at(1).ranges, vec![(0, 6 * MB)]);
        // A cluster's header just before the block comes in the same range.
        assert_eq!(at(5).ranges, vec![(3 * MB, AHEAD_MAX + 100)]);
        // A long gap of film costs no more than AHEAD_MAX.
        assert_eq!(at(9).ranges, vec![(6 * MB, AHEAD_MAX)]);
        // The seek's first bytes far before the block: a small range of their own.
        assert_eq!(
            at(17).ranges,
            vec![(41 * MB, AHEAD_HEAD), (44 * MB, AHEAD_MAX)]
        );
        assert_eq!(at(17).keyframe, Us::from_secs(16));
        // Before the first keyframe: the first. Past the file's end: nothing.
        assert_eq!(
            m.landing(Us::from_secs(-1), len).unwrap().keyframe,
            Us::ZERO
        );
        assert_eq!(m.landing(Us::from_secs(13), 40 * MB), None);
        // The last keyframe reads to the end of the file, at most.
        assert_eq!(
            m.landing(Us::from_secs(13), 40 * MB + 10).unwrap().ranges,
            vec![(40 * MB, 10)]
        );
        assert_eq!(manifest(&[]).landing(Us::ZERO, len), None);
    }

    type Fetched = Arc<Mutex<Vec<(Us, Landing)>>>;

    fn ahead_with(index: &[(i64, u64, u64)]) -> (ScrubAhead, Fetched, Arc<AtomicUsize>) {
        let got: Fetched = Arc::default();
        let forgot = Arc::new(AtomicUsize::new(0));
        let g = got.clone();
        let f = forgot.clone();
        let a = ScrubAhead::new(
            Arc::new(manifest(index)),
            1 << 30,
            move |to, l| {
                g.lock().unwrap().push((to, l.clone()));
            },
            move || {
                f.fetch_add(1, Ordering::Relaxed);
            },
        );
        (a, got, forgot)
    }

    const INDEX: &[(i64, u64, u64)] = &[
        (0, 0, 0),
        (10, 10 << 20, 10 << 20),
        (20, 20 << 20, 20 << 20),
    ];

    #[test]
    fn scrub_ahead_fetches_once_the_drag_settles() {
        let (a, got, _) = ahead_with(INDEX);
        // A drag: a hint every 50 ms is never fetched while it moves.
        for s in 0..8 {
            a.hint(Us::from_secs(s * 2));
            std::thread::sleep(Duration::from_millis(50));
            assert!(got.lock().unwrap().is_empty(), "fetched mid-drag");
        }
        std::thread::sleep(AHEAD_SETTLE * 3);
        let got = got.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, Us::from_secs(14));
        assert_eq!(got[0].1.keyframe, Us::from_secs(10));
        assert_eq!(got[0].1.ranges[0].0, 10 << 20);
    }

    #[test]
    fn scrub_ahead_settles_while_the_same_place_repeats() {
        let (a, got, _) = ahead_with(INDEX);
        // A held key pinned at the end hints the same place every 50 ms.
        let until = Instant::now() + AHEAD_SETTLE * 3;
        while Instant::now() < until {
            a.hint(Us::from_secs(25));
            std::thread::sleep(Duration::from_millis(50));
        }
        let got = got.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].1.keyframe, Us::from_secs(20));
    }

    #[test]
    fn scrub_ahead_skips_a_repeat_and_what_a_seek_calls_off() {
        let (a, got, forgot) = ahead_with(INDEX);
        // A seek with nothing fetched ahead has nothing to forget.
        a.cancel();
        assert_eq!(forgot.load(Ordering::Relaxed), 0);
        a.hint(Us::from_secs(12));
        std::thread::sleep(AHEAD_SETTLE * 3);
        // The same landing again: already on its way.
        a.hint(Us::from_secs(15));
        std::thread::sleep(AHEAD_SETTLE * 3);
        assert_eq!(got.lock().unwrap().len(), 1);
        // A seek before the drag settles: it reads those bytes itself, and what is still
        // queued of the landing fetched before is dropped.
        a.hint(Us::from_secs(25));
        a.cancel();
        assert_eq!(forgot.load(Ordering::Relaxed), 1);
        std::thread::sleep(AHEAD_SETTLE * 3);
        assert_eq!(got.lock().unwrap().len(), 1);
        // After a seek the same place may be warmed again.
        a.hint(Us::from_secs(12));
        std::thread::sleep(AHEAD_SETTLE * 3);
        assert_eq!(got.lock().unwrap().len(), 2);
        // Closed: nothing more, and its thread ends.
        a.hint(Us::from_secs(25));
        drop(a);
        std::thread::sleep(AHEAD_SETTLE * 3);
        assert_eq!(got.lock().unwrap().len(), 2);
    }
}
