//! The audio lane: compressed frames straight to the TV, or decoded PCM, into the audio output.
//! It also drives the clock: what the hardware reports as heard *is* the current time.
//!
//! What fails is mended here where it can be: a decoder that errors is replaced, and an
//! output that dies (HDMI replugged, the audio server restarted) is opened again. Control hears
//! of the rest: an output that won't take compressed sound, a track with no way to play.

use super::clock::Mode;
use super::queue::Pop;
use super::select;
use super::state::{lock, AudioPath, AudioWant, Core, HwToken, Msg};
use crate::decoding::audio::{encoding, TRUEHD_UNIT};
use crate::platform::{AudioDecoder, AudioFormat, AudioOutput, Pcm};
use shared::error::{Error, Result};
use shared::media::{Kind, Packet};
use shared::time::Us;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Report ready once this much is written (or the input ended).
const READY_AT: Us = Us::from_ms(120);
/// Where the audio's timestamps have drifted this far from the sound written (dropped frames
/// and small holes adding up) and stay so for `DRIFT_HOLDS`, the clock moves over a gap of
/// that size when the speakers get there.
const DRIFT: Us = Us::from_ms(50);
/// Some files stamp their sound unevenly: up to 75 ms off and back within a second or two,
/// with no sound missing (a DTS track beside H.264 did it 900 times an episode). Following
/// that would jump the picture each time, so a small drift must last this much sound first.
const DRIFT_HOLDS: Us = Us::from_secs(5);
/// A drift this large is a hole or an overlap in the file, and is followed at once.
const HOLE: Us = Us::from_ms(200);
/// How often the hardware is asked what it has played (on Android each ask is a Binder call).
/// Promptly while the clock waits for the first word, faster while a report matters (gliding,
/// a gap on its way, the first reports), and calmly once all runs smoothly.
const POLL_WAITING: Duration = Duration::from_millis(15);
const POLL_FAST: Duration = Duration::from_millis(25);
const POLL_STEADY: Duration = Duration::from_millis(35);
/// A report of more played than was ever written, by more than this, is bogus (a HAL fresh
/// from a flush reporting an old position, or a head that counts bytes): never followed.
const PLAYED_SLACK: Us = Us::from_ms(500);
/// TrueHD comes in 1/1200 s units: one write each is over a thousand JNI calls and AudioTrack
/// writes a second. Up to this many contiguous queued units go to the output as one write.
const COALESCE_UNITS: usize = 16;
/// Never more bytes than this in one coalesced write (the output's buffer holds 64 KiB).
const COALESCE_BYTES: usize = 48 * 1024;
/// Units this close to where the last one ended are contiguous (container times are rounded).
const CONTIGUOUS: Us = Us::from_ms(2);
/// Once everything is written, the sound has ended this long after what was buffered has had
/// time to play: TVs stop reporting short of the end (Android's last timestamp lags the last
/// sample), so the reports alone would never say so.
const DRAIN_SLACK: Duration = Duration::from_millis(250);
/// Outputs that die are replaced at most this many times in `REVIVE_WINDOW`, and decoders
/// that fail at most this many times in theirs; then the sound is given up on, as broken.
const MAX_REVIVALS: usize = 3;
const REVIVE_WINDOW: Duration = Duration::from_secs(30);
/// Between attempts at a new output while the old one's link comes back: this, times the
/// attempts already made.
const REVIVE_STEP: Duration = Duration::from_millis(150);
const MAX_REPLACED: usize = 3;
const REPLACE_WINDOW: Duration = Duration::from_secs(30);

/// What failed, so the lane knows what to replace.
enum Fault {
    /// The decoder: a new one carries on.
    Decoder(Error),
    /// The output, or no way to play the track: control decides (decode it instead, or play
    /// on without sound).
    Output(Error),
}

type Step<T> = std::result::Result<T, Fault>;

/// Audio bytes waiting to go to the output: either a shared packet straight from the queue
/// (zero-copy passthrough) or a newly decoded PCM buffer.
enum ChunkBuf {
    Shared(Arc<Packet>),
    Owned(Vec<u8>),
}

impl ChunkBuf {
    fn as_slice(&self) -> &[u8] {
        match self {
            ChunkBuf::Shared(p) => &p.data,
            ChunkBuf::Owned(v) => v,
        }
    }
    fn len(&self) -> usize {
        self.as_slice().len()
    }
}

struct Chunk {
    data: ChunkBuf,
    pts: Us,
    /// How long all of `data` plays.
    dur: Us,
    /// The same in nanoseconds, kept exact: summed over hours, microseconds truncated on every
    /// TrueHD unit (833.33 us) would lose 1.4 s an hour.
    dur_ns: i64,
    at: usize,
}

/// Nanoseconds the first `at` of `len` bytes play, of `dur_ns` for all of them. Successive
/// differences sum exactly to `dur_ns` however a chunk is cut into writes.
fn part_ns(dur_ns: i64, at: usize, len: usize) -> i64 {
    (dur_ns as i128 * at as i128 / len.max(1) as i128) as i64
}

/// `dur` in nanoseconds, recovering what truncating to whole microseconds lost when it is a
/// whole number of samples at `rate` (a DTS frame is 10 666.67 us, a TrueHD unit 833.33 us).
fn exact_ns(dur: Us, rate: u32) -> i64 {
    if rate == 0 || dur.0 <= 0 {
        return dur.0.saturating_mul(1000);
    }
    let r = rate as i128;
    let d = dur.0 as i128;
    // The true length lies in [dur, dur + 1 us): the samples in it, rounded up.
    let samples = (d * r + 999_999) / 1_000_000;
    if samples * 1_000_000 / r == d {
        (samples * 1_000_000_000 / r) as i64
    } else {
        dur.0.saturating_mul(1000)
    }
}

/// How long one passthrough packet plays: the container's word, else its header's, else the
/// usual length.
fn passthrough_dur(p: &Packet, truehd: bool, rate: u32) -> (Us, i64) {
    let unit = TRUEHD_UNIT;
    let dur = p
        .duration
        .or_else(|| shared::codec::audio::frame_duration(&p.data))
        .unwrap_or(if truehd { unit } else { Us::from_ms(32) });
    let ns = if truehd && dur == unit {
        1_000_000_000 / 1200
    } else {
        exact_ns(dur, rate)
    };
    (dur, ns)
}

/// Gathers `first` and the contiguous packets `pull` has ready after it (up to
/// `COALESCE_UNITS`, or `COALESCE_BYTES`) into one chunk. Stops at the first packet that
/// isn't contiguous (a gap), and hands it back to be played next, on its own.
fn coalesce(
    first: Arc<Packet>,
    dur_ns: i64,
    mut pull: impl FnMut() -> Option<Arc<Packet>>,
    dur_of: impl Fn(&Packet) -> i64,
) -> (Chunk, Option<Arc<Packet>>) {
    let pts = first.pts;
    let mut total_ns = dur_ns;
    let mut joined: Option<Vec<u8>> = None;
    let mut units = 1;
    let mut left = None;
    while units < COALESCE_UNITS {
        let Some(p) = pull() else {
            break;
        };
        if p.data.is_empty() {
            continue; // nothing to play: the next unit then shows the hole, if there is one
        }
        let end = pts + Us(total_ns / 1000);
        let len = joined.as_ref().map_or(first.data.len(), |d| d.len());
        if (p.pts - end).0.abs() > CONTIGUOUS.0 || len + p.data.len() > COALESCE_BYTES {
            left = Some(p);
            break;
        }
        joined
            .get_or_insert_with(|| {
                let mut v =
                    Vec::with_capacity(COALESCE_BYTES.min(first.data.len() * COALESCE_UNITS));
                v.extend_from_slice(&first.data);
                v
            })
            .extend_from_slice(&p.data);
        total_ns += dur_of(&p);
        units += 1;
    }
    let data = match joined {
        Some(v) => ChunkBuf::Owned(v),
        None => ChunkBuf::Shared(first),
    };
    let chunk = Chunk {
        data,
        pts,
        dur: Us(total_ns / 1000),
        dur_ns: total_ns,
        at: 0,
    };
    (chunk, left)
}

/// Tells a gap in the sound from timestamps that only wobble.
#[derive(Default)]
struct Drift {
    /// A small drift being watched: what was written when it began, and the least it has been
    /// since (what is surely there, whatever the wobble on top).
    since: Option<(Us, Us)>,
}

impl Drift {
    /// How far the next sound at `pts` is from where the sound written so far says it should
    /// be (`base`, the media time at the first byte, plus `written`), if that is a gap to note.
    fn gap(&mut self, base: Us, written: Us, pts: Us) -> Option<Us> {
        let drift = pts - (base + written);
        let size = drift.0.abs();
        if size <= DRIFT.0 {
            self.since = None;
            return None;
        }
        if size > HOLE.0 {
            self.since = None;
            return Some(drift);
        }
        let (from, least) = match self.since {
            Some((from, least)) if (least.0 > 0) == (drift.0 > 0) => {
                (from, if size < least.0.abs() { drift } else { least })
            }
            _ => (written, drift),
        };
        if written - from >= DRIFT_HOLDS {
            self.since = None;
            return Some(least);
        }
        self.since = Some((from, least));
        None
    }
}

struct Lane {
    core: Arc<Core>,
    /// None while a new track's way to play is being made, or when there is none.
    path: Option<AudioPath>,
    out: Option<Box<dyn AudioOutput>>,
    out_format: Option<AudioFormat>,
    gen: u64,
    keep_from: Option<Us>,
    /// Media time of the first byte written since the last flush: the clock is the anchor
    /// plus what the hardware has played. Gaps move it as the speakers reach them.
    anchor: Option<Us>,
    /// The same with every gap noted so far already in: where the next chunk's timestamp
    /// should be is this plus everything written. Drift from it is a gap.
    wbase: Option<Us>,
    drift: Drift,
    /// Exactly how long everything written since the flush plays, in nanoseconds.
    written_ns: i64,
    /// Gaps still on their way to the speakers: (played position they are heard at, size).
    gaps: VecDeque<(Us, Us)>,
    /// When the hardware was last asked what it has played.
    polled_at: Option<Instant>,
    chunk: Option<Chunk>,
    pending: Option<Arc<Packet>>,
    running: bool,
    volume: f32,
    ready_sent: bool,
    input_ended: bool,
    end_sent: bool,
    /// Everything is written: by then the speakers have played it all.
    drained_by: Option<Instant>,
    /// What the hardware last said it had played since the flush.
    played: Us,
    /// The output took sound: if it fails now, it died (rather than refused to start).
    out_worked: bool,
    /// An output died and its replacement hasn't taken sound yet: a new one failing too is the
    /// same death, not a refusal.
    reviving: bool,
    /// The next output is opened no sooner than this.
    revive_at: Option<Instant>,
    /// When outputs that died were replaced, and decoders that failed, recently.
    revived: VecDeque<Instant>,
    replaced: VecDeque<Instant>,
    /// The `Core::audio_switch` last followed.
    switch: u64,
    /// After a sound switch, until the first byte is written: the new sound joins the clock
    /// where it stands, cut to the sample (it plays on, or is paused there).
    joining: bool,
}

/// Stands in while a failed decoder is replaced.
struct Gone;

impl AudioDecoder for Gone {
    fn name(&self) -> String {
        String::new()
    }
    fn queue(&mut self, _: &[u8], _: Us) -> Result<bool> {
        Err(Error::platform("no audio decoder"))
    }
    fn dequeue(&mut self, _: Duration) -> Result<Option<Pcm>> {
        Err(Error::platform("no audio decoder"))
    }
    fn format(&self) -> Option<AudioFormat> {
        None
    }
    fn flush(&mut self) -> Result<()> {
        Err(Error::platform("no audio decoder"))
    }
}

pub(super) fn run(core: Arc<Core>, path: AudioPath, _hw: HwToken) {
    // Sound that misses its slot is heard: this thread goes ahead of ordinary work.
    core.platform.boost_thread();
    let mut lane = Lane {
        core,
        path: None,
        out: None,
        out_format: None,
        gen: 0,
        keep_from: None,
        anchor: None,
        wbase: None,
        drift: Drift::default(),
        written_ns: 0,
        gaps: VecDeque::new(),
        polled_at: None,
        chunk: None,
        pending: None,
        running: false,
        volume: -1.0,
        ready_sent: false,
        input_ended: false,
        end_sent: false,
        drained_by: None,
        played: Us::ZERO,
        out_worked: false,
        reviving: false,
        revive_at: None,
        revived: VecDeque::new(),
        replaced: VecDeque::new(),
        switch: 0,
        joining: false,
    };
    lane.switch = lane.core.audio_switch.load(Ordering::Acquire);
    lane.set_path(Some(path));
    while !lane.core.stopping() {
        let error = match lane.step() {
            Ok(()) => continue,
            Err(Fault::Decoder(e)) => match lane.replace_decoder(e) {
                Ok(()) => {
                    lane.core.send(Msg::Repaired {
                        kind: Kind::Audio,
                        gen: lane.gen,
                    });
                    None
                }
                Err(e) => {
                    lane.core.report.fault(Some("audio_decoder"));
                    Some(e)
                }
            },
            Err(Fault::Output(e)) => {
                lane.core.report.fault(Some("audio_output"));
                Some(e)
            }
        };
        if let Some(error) = error {
            lane.core.send(Msg::LaneError {
                kind: Kind::Audio,
                gen: lane.gen,
                error,
            });
        }
        // Control answers with a restart (a new generation), or leaves the sound off.
        let g = lane.gen;
        while lane.core.gen() == g && !lane.core.stopping() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if let Some(o) = lane.out.as_mut() {
        o.pause();
        o.flush();
    }
}

/// Bytes of PCM that play for `gap`: whole frames, never more than `len`. Wide arithmetic: an
/// hour at 192 kHz in 8 channels of 32 bits overflows 32 bits many times over.
fn trim_bytes(gap: Us, rate: u32, frame_bytes: usize, len: usize) -> usize {
    let frames = gap.0.max(0) as u128 * rate as u128 / 1_000_000;
    (frames * frame_bytes as u128).min(len as u128) as usize
}

impl Lane {
    /// What the output played and was given counts from zero again: it was flushed, or is a
    /// new one. The clock's anchor comes from the next byte written.
    fn forget_output(&mut self) {
        self.anchor = None;
        self.wbase = None;
        self.drift = Drift::default();
        self.written_ns = 0;
        self.gaps.clear();
        self.played = Us::ZERO;
        self.polled_at = None;
    }

    /// Exactly how long everything written since the flush plays.
    fn written(&self) -> Us {
        Us(self.written_ns / 1000)
    }

    fn set_path(&mut self, path: Option<AudioPath>) {
        let (label, passthrough) = match &path {
            Some(AudioPath::Passthrough { label, .. }) => (label.clone(), true),
            Some(AudioPath::Decode { label, .. }) => (label.clone(), false),
            None => (String::new(), false),
        };
        self.path = path;
        self.core
            .audio_passthrough
            .store(passthrough, Ordering::Release);
        self.core.stats().audio_path = label;
    }

    fn reset(&mut self, gen: u64) -> Step<()> {
        // First: whatever fails below fails for this generation, and waits for the next one
        // instead of being tried again at once.
        self.gen = gen;
        self.keep_from = None;
        // A seek takes any switch asked before it along (it builds `audio_next` too).
        self.switch = self.core.audio_switch.load(Ordering::Acquire);
        self.joining = false;
        self.restart()
    }

    /// A sound switch inside the generation: the picture and the clock go on. What the output
    /// and decoder hold goes, the new track's way to play is made, and its sound joins the
    /// clock where it stands (`write`).
    fn switch_track(&mut self, switch: u64) -> Step<()> {
        self.switch = switch;
        self.joining = true;
        self.core
            .log("sound switch: joining the picture where it is");
        self.restart()
    }

    /// Lets go of everything written and held, and picks up `audio_next`.
    fn restart(&mut self) -> Step<()> {
        self.forget_output();
        self.chunk = None;
        self.pending = None;
        self.ready_sent = false;
        self.input_ended = false;
        self.end_sent = false;
        self.drained_by = None;
        if let Some(o) = self.out.as_mut() {
            o.pause();
            o.flush();
        }
        self.running = false;
        let want = lock(&self.core.audio_next).take();
        if let Some(want) = want {
            self.build(want)?;
        }
        if let Some(AudioPath::Decode { decoder, .. }) = self.path.as_mut() {
            decoder.flush().map_err(Fault::Decoder)?;
        }
        // A different format needs a different output.
        if let (Some(f), Some(AudioPath::Passthrough { format, .. })) =
            (self.out_format, &self.path)
        {
            if f != *format {
                self.out = None;
                self.out_format = None;
            }
        }
        Ok(())
    }

    /// Makes the way to play a new track (or the same one, decoded here instead).
    fn build(&mut self, want: AudioWant) -> Step<()> {
        // The old decoder goes before the new one is made: TVs often allow one at a time.
        self.set_path(None);
        let mut prefs = self.core.opts.prefs.clone();
        prefs.passthrough &= want.passthrough;
        let path = select::audio_path(&want.track, self.core.platform.as_ref(), &prefs)
            .map_err(Fault::Output)?;
        self.set_path(Some(path));
        Ok(())
    }

    /// Swaps a failed decoder for a new one; the error back when that's not to be.
    fn replace_decoder(&mut self, e: Error) -> Result<()> {
        let now = Instant::now();
        while self
            .replaced
            .front()
            .is_some_and(|t| now.duration_since(*t) > REPLACE_WINDOW)
        {
            self.replaced.pop_front();
        }
        let Some(AudioPath::Decode { decoder, cfg, .. }) = self.path.as_mut() else {
            return Err(e);
        };
        if self.replaced.len() >= MAX_REPLACED
            || matches!(e, Error::Cancelled)
            || !self.core.hw_open()
        {
            return Err(e);
        }
        self.replaced.push_back(now);
        self.core
            .log(&format!("sound decoder failed ({e}): making a new one"));
        self.pending = None;
        self.chunk = None;
        // The old one goes first.
        *decoder = Box::new(Gone);
        *decoder = self
            .core
            .platform
            .audio_decoder(cfg)
            .ok_or_else(|| Error::platform(format!("no new sound decoder after: {e}")))?;
        Ok(())
    }

    fn step(&mut self) -> Step<()> {
        if self.core.scrubbing.load(Ordering::Acquire) {
            // Every preview is a new generation, but none has sound: the output pauses
            // (control stopped it) and stays as it is until the drag ends, when the seek that
            // ends it brings one flush, instead of one per step.
            self.follow_control();
            std::thread::sleep(Duration::from_millis(5));
            return Ok(());
        }
        let g = self.core.gen();
        if g != self.gen {
            self.reset(g)?;
        }
        let sw = self.core.audio_switch.load(Ordering::Acquire);
        if sw != self.switch {
            self.switch_track(sw)?;
        }
        if self.path.is_none() {
            std::thread::sleep(Duration::from_millis(20));
            return Ok(());
        }
        self.follow_control();
        let mut busy = false;
        if self.chunk.is_none() {
            busy |= self.next_chunk()?;
            if let Some(pts) = self.chunk.as_ref().map(|c| c.pts) {
                self.note_drift(pts);
            }
        }
        busy |= self.write()?;
        self.check_dry();
        self.sync_clock();
        self.report();
        if !busy {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// Plays or pauses the output as control asks; applies the volume.
    fn follow_control(&mut self) {
        let want = self.core.audio_run.load(Ordering::Acquire);
        let vol = *lock(&self.core.volume);
        if let Some(o) = self.out.as_mut() {
            if want != self.running {
                if want {
                    o.play();
                    self.polled_at = None;
                } else {
                    o.pause();
                }
                self.running = want;
            }
            if vol != self.volume {
                o.set_volume(vol);
                self.volume = vol;
            }
        }
    }

    /// Counts a revival; false once there have been too many lately.
    fn may_revive(&mut self) -> bool {
        let now = Instant::now();
        while self
            .revived
            .front()
            .is_some_and(|t| now.duration_since(*t) > REVIVE_WINDOW)
        {
            self.revived.pop_front();
        }
        if self.revived.len() >= MAX_REVIVALS {
            return false;
        }
        self.revived.push_back(now);
        true
    }

    fn keep_from(&mut self) -> Option<Us> {
        if self.keep_from.is_none() {
            self.keep_from = self.core.keep_from(self.gen);
        }
        self.keep_from
    }

    /// Gets the next piece of output ready. True if anything moved.
    fn next_chunk(&mut self) -> Step<bool> {
        match &mut self.path {
            Some(AudioPath::Passthrough { .. }) => {
                // A packet that ended the last coalesced run goes first.
                let p = match self.pending.take() {
                    Some(p) => p,
                    None => match self.core.audio.pop(self.gen, Duration::from_millis(4)) {
                        Pop::Packet(p) => p,
                        Pop::Ended => {
                            self.input_ended = true;
                            return Ok(false);
                        }
                        _ => return Ok(false),
                    },
                };
                if p.data.is_empty() {
                    return Ok(true); // nothing to play (a damaged or padding block)
                }
                self.atmos(&p.data);
                // TrueHD units between major syncs say nothing of their length: all the same.
                let Some(AudioPath::Passthrough { format, .. }) = &self.path else {
                    return Ok(false);
                };
                let (truehd, rate) = (
                    format.encoding == encoding::DOLBY_TRUEHD,
                    format.sample_rate,
                );
                let (dur, dur_ns) = passthrough_dur(&p, truehd, rate);
                if self.keep_from().is_some_and(|k| p.pts + dur <= k) {
                    return Ok(true); // before the target
                }
                if truehd {
                    let (core, gen) = (&self.core, self.gen);
                    let pull = || match core.audio.pop(gen, Duration::ZERO) {
                        Pop::Packet(p) => Some(p),
                        _ => None,
                    };
                    let (chunk, left) =
                        coalesce(p, dur_ns, pull, |p| passthrough_dur(p, true, rate).1);
                    self.chunk = Some(chunk);
                    self.pending = left;
                } else {
                    self.chunk = Some(Chunk {
                        pts: p.pts,
                        dur,
                        dur_ns,
                        data: ChunkBuf::Shared(p),
                        at: 0,
                    });
                }
                Ok(true)
            }
            Some(AudioPath::Decode { .. }) => self.decode(),
            None => Ok(false),
        }
    }

    /// DD+ with Atmos goes to the TV as Atmos (E-AC-3 JOC) when it takes that: decided from the
    /// first frame, before the output opens. The bitstream is the same either way.
    fn atmos(&mut self, frame: &[u8]) {
        if self.out.is_some() {
            return;
        }
        let Some(AudioPath::Passthrough { format, label }) = &mut self.path else {
            return;
        };
        if format.encoding == encoding::DTS
            && shared::codec::audio::dts_exss(frame)
            && self
                .core
                .platform
                .passthrough(encoding::DTS_HD, format.sample_rate, format.channels)
        {
            // DTS-HD in a file that called it DTS: sent whole, lossless and all.
            format.encoding = encoding::DTS_HD;
            *label = "DTS-HD (to the TV)".into();
            self.core.stats().audio_path = label.clone();
            return;
        }
        if format.encoding == encoding::E_AC3
            && shared::codec::audio::eac3_atmos(frame)
            && self.core.platform.passthrough(
                encoding::E_AC3_JOC,
                format.sample_rate,
                format.channels,
            )
        {
            format.encoding = encoding::E_AC3_JOC;
            *label = "DD+ Atmos (to the TV)".into();
            self.core.stats().audio_path = label.clone();
        }
    }

    fn decode(&mut self) -> Step<bool> {
        let mut moved = false;
        let keep = self.keep_from();
        let Some(AudioPath::Decode {
            decoder, filters, ..
        }) = &mut self.path
        else {
            return Ok(false);
        };
        // Feed.
        for _ in 0..4 {
            let p = match self.pending.take() {
                Some(p) => p,
                None => match self.core.audio.pop(self.gen, Duration::ZERO) {
                    Pop::Packet(p) => {
                        if filters.is_empty() {
                            p
                        } else {
                            let mut owned = Arc::unwrap_or_clone(p);
                            // A packet the filters can't make sense of is skipped, not the sound.
                            if filters
                                .iter_mut()
                                .try_for_each(|f| f.apply(&mut owned))
                                .is_err()
                            {
                                moved = true;
                                continue;
                            }
                            Arc::new(owned)
                        }
                    }
                    Pop::Ended => {
                        self.input_ended = true;
                        break;
                    }
                    _ => break,
                },
            };
            if decoder.queue(&p.data, p.pts).map_err(Fault::Decoder)? {
                moved = true;
            } else {
                self.pending = Some(p);
                break;
            }
        }
        // Take PCM out, trimmed to the target.
        let wait = Duration::from_millis(if moved { 0 } else { 3 });
        if let Some(pcm) = decoder.dequeue(wait).map_err(Fault::Decoder)? {
            moved = true;
            let fmt = decoder
                .format()
                .ok_or_else(|| Fault::Decoder(Error::platform("audio decoder gave no format")))?;
            let mut data = pcm.data;
            let mut pts = pcm.pts;
            if let Some(k) = keep {
                if pts < k {
                    let cut = trim_bytes(k - pts, fmt.sample_rate, fmt.frame_bytes(), data.len());
                    data.drain(..cut);
                    pts = k;
                }
            }
            if !data.is_empty() {
                let frames = (data.len() / fmt.frame_bytes().max(1)) as i64;
                let dur_ns = frames * 1_000_000_000 / fmt.sample_rate.max(1) as i64;
                self.chunk = Some(Chunk {
                    data: ChunkBuf::Owned(data),
                    pts,
                    dur: Us(dur_ns / 1000),
                    dur_ns,
                    at: 0,
                });
            }
        }
        Ok(moved)
    }

    /// Writes the current chunk into the output. True if anything was written.
    fn write(&mut self) -> Step<bool> {
        let Some(chunk) = self.chunk.as_ref() else {
            return Ok(false);
        };
        // Into a fresh output while the clock runs (the picture plays on its own, the old
        // output died, or the sound was switched): sound from before now is dropped, and sound
        // from later waits until it is due. Either way the clock would jump to it. A switched
        // sound is cut to the sample, paused or not.
        let clock = &self.core.clock;
        let running = clock.running();
        if self.anchor.is_none() && (running || self.joining) {
            let now = clock.now(self.core.now_ns());
            if chunk.pts + chunk.dur < now {
                self.chunk = None;
                return Ok(true);
            }
            if running && chunk.pts > now + Us::from_ms(40) {
                return Ok(false);
            }
            if self.joining && chunk.pts < now {
                self.cut_to(now);
                if self.chunk.is_none() {
                    return Ok(true);
                }
            }
        }
        if let Some(at) = self.revive_at {
            if Instant::now() < at {
                return Ok(false);
            }
            self.revive_at = None;
        }
        let format = match &self.path {
            Some(AudioPath::Passthrough { format, .. }) => *format,
            Some(AudioPath::Decode { decoder, .. }) => decoder
                .format()
                .ok_or_else(|| Fault::Decoder(Error::platform("no PCM format")))?,
            None => return Ok(false),
        };
        if self.out_format != Some(format) {
            // A new output (the stream changed format) counts from zero: so does the clock's
            // anchor, from the first byte written to it.
            self.out = None;
            self.forget_output();
        }
        if self.out.is_none() {
            match self.core.platform.audio_output(&format) {
                Ok(mut o) => {
                    o.set_volume(*lock(&self.core.volume));
                    self.out = Some(o);
                    self.out_format = Some(format);
                    self.running = false;
                    self.out_worked = false;
                    self.follow_control();
                }
                Err(e) => return self.output_failed(e),
            }
        }
        let written = self.written_ns;
        let chunk = self.chunk.as_mut().unwrap();
        let out = self.out.as_mut().unwrap();
        let len = chunk.data.len();
        let done_ns = part_ns(chunk.dur_ns, chunk.at, len);
        // Time of the first unwritten byte, and how long the rest plays: in whole microseconds
        // cut where the exact total falls, so what the output sums never drifts from it.
        let pts = chunk.pts + Us(done_ns / 1000);
        let rest_ns = chunk.dur_ns - done_ns;
        let dur = Us((written + rest_ns) / 1000 - written / 1000);
        let n = match out.write(
            &chunk.data.as_slice()[chunk.at..],
            pts,
            dur,
            Duration::from_millis(8),
        ) {
            Ok(n) => n,
            Err(e) => return self.output_failed(e),
        };
        chunk.at = (chunk.at + n).min(len);
        let took_ns = part_ns(chunk.dur_ns, chunk.at, len) - done_ns;
        if chunk.at >= len {
            self.chunk = None;
        }
        if n > 0 {
            if self.anchor.is_none() {
                // Counted from the flush: after the output ran dry mid-stream, what it played
                // before goes on counting, so the new sound's place is taken off it.
                let base = pts - Us(written / 1000);
                self.anchor = Some(base);
                self.wbase = Some(base);
                if std::mem::take(&mut self.joining) {
                    // Its reports pull a running clock over gently (`Clock::glide`): the new
                    // output's latency never jumps or stalls the picture.
                    if self.core.clock.running() {
                        self.core.clock.glide();
                    }
                    self.core
                        .log(&format!("sound switch: new sound joined at {pts}"));
                }
            }
            self.written_ns += took_ns;
            self.drained_by = None;
            self.out_worked = true;
            self.reviving = false;
        }
        Ok(n > 0)
    }

    /// Cuts the start of the current chunk off up to `now`, to the sample: decoded PCM only
    /// (a compressed frame for the TV plays whole, or not at all).
    fn cut_to(&mut self, now: Us) {
        let fmt = match &self.path {
            Some(AudioPath::Decode { decoder, .. }) => decoder.format(),
            _ => None,
        };
        let (Some(fmt), Some(c)) = (fmt, self.chunk.as_mut()) else {
            return;
        };
        let ChunkBuf::Owned(data) = &mut c.data else {
            return;
        };
        if c.at != 0 || !fmt.is_pcm() || fmt.sample_rate == 0 {
            return;
        }
        let fb = fmt.frame_bytes().max(1);
        let cut = trim_bytes(now - c.pts, fmt.sample_rate, fb, data.len());
        if cut >= data.len() {
            self.chunk = None;
            return;
        }
        data.drain(..cut);
        let frames = (cut / fb) as i64;
        let shift = Us(frames * 1_000_000 / fmt.sample_rate as i64);
        c.pts += shift;
        let shift_ns = frames * 1_000_000_000 / fmt.sample_rate as i64;
        c.dur_ns = (c.dur_ns - shift_ns).max(0);
        c.dur = Us(c.dur_ns / 1000);
    }

    /// The output failed. One that worked died under us (Android's dead AudioTrack: HDMI
    /// replugged, the audio server restarted), and a new one may fail too while the link comes
    /// back: open another in a moment, a few times. What the dead one held is lost, and the
    /// clock re-anchors on the new one. Anything else is control's to decide.
    fn output_failed(&mut self, e: Error) -> Step<bool> {
        if (self.out_worked || self.reviving) && self.may_revive() {
            let n = self.revived.len() as u32;
            self.core
                .log(&format!("sound output failed ({e}): opening a new one"));
            self.out = None;
            self.out_format = None;
            self.forget_output();
            self.running = false;
            self.out_worked = false;
            self.reviving = true;
            self.revive_at = Some(Instant::now() + REVIVE_STEP * (n - 1));
            return Ok(true);
        }
        Err(Fault::Output(e))
    }

    /// The hardware plays what it is given back to back, so a hole in the file's audio would
    /// leave the clock (anchor + played) behind the picture by the hole's size for good, and
    /// small ones (a dropped 32 ms frame, a packet the filters skipped) would add up the same
    /// way. Where the next chunk's timestamp has drifted from everything written (`Drift`), a
    /// gap is noted at the point it will be heard (everything written so far), and the anchor moves
    /// when the speakers get there.
    fn note_drift(&mut self, pts: Us) {
        let Some(base) = self.wbase else {
            return;
        };
        let at = self.written();
        if let Some(gap) = self.drift.gap(base, at, pts) {
            self.gaps.push_back((at, gap));
            self.wbase = Some(base + gap);
        }
    }

    /// The output ran dry mid-play (nothing came in time, everything given was heard): it
    /// plays on from silence when sound comes again, while the picture went on. The sound
    /// that comes next is placed against the running clock, as into a fresh output, instead
    /// of pulling the clock back by the time it was silent.
    fn check_dry(&mut self) {
        if !self.running
            || self.anchor.is_none()
            || self.written_ns == 0
            || self.input_ended
            || self.chunk.is_some()
            || !self.core.clock.running()
        {
            return;
        }
        if self.out.as_ref().is_some_and(|o| o.buffered() <= Us::ZERO) {
            self.core
                .log("sound ran dry: placing what comes next against the picture");
            self.anchor = None;
            self.wbase = None;
            self.drift = Drift::default();
            self.gaps.clear();
        }
    }

    /// Moves the clock to what the speakers are actually playing.
    fn sync_clock(&mut self) {
        if !self.running {
            return;
        }
        let (Some(anchor), Some(out)) = (self.anchor, self.out.as_mut()) else {
            return;
        };
        let clock = &self.core.clock;
        let every = if clock.mode() == Mode::AwaitingAudio {
            POLL_WAITING
        } else if clock.gliding() || !self.gaps.is_empty() || self.played == Us::ZERO {
            POLL_FAST
        } else {
            POLL_STEADY
        };
        let now = Instant::now();
        if self
            .polled_at
            .is_some_and(|t| now.duration_since(t) < every)
        {
            return;
        }
        self.polled_at = Some(now);
        let Some((played, at)) = out.played() else {
            return;
        };
        // A report that no more sound was heard (the sound ran out, or the TV repeats its
        // last timestamp) says nothing about the time: following it would hold the picture
        // still. One that went back is taken (the clock damps it): a real timestamp coming
        // after an estimate may well be behind it, and must never be lost.
        if played == self.played && self.played > Us::ZERO {
            return;
        }
        let written = Us(self.written_ns / 1000);
        if played > written + PLAYED_SLACK {
            return; // more heard than was ever written: bogus
        }
        self.played = played;
        let mut anchor = anchor;
        let mut jumped = false;
        while let Some(&(heard_at, gap)) = self.gaps.front() {
            if played < heard_at {
                break;
            }
            anchor += gap;
            jumped = true;
            self.gaps.pop_front();
        }
        self.anchor = Some(anchor);
        if played > Us::ZERO {
            let fix = if jumped {
                clock.sync_audio_gap(anchor + played, at)
            } else {
                clock.sync_audio(anchor + played, at)
            };
            if let Some(fix) = fix {
                self.core.stats().audio_drift_ms = fix.0 as f32 / 1000.0;
            }
        }
    }

    fn report(&mut self) {
        let buffered = self.out.as_ref().map_or(Us::ZERO, |o| o.buffered());
        if !self.ready_sent && (buffered >= READY_AT || (self.input_ended && self.chunk.is_none()))
        {
            self.ready_sent = true;
            self.core.send(Msg::AudioReady { gen: self.gen });
        }
        if !self.input_ended || self.chunk.is_some() || self.pending.is_some() || self.end_sent {
            return;
        }
        let done = if self.written_ns == 0 {
            true
        } else if self.running {
            let by = *self.drained_by.get_or_insert_with(|| {
                Instant::now() + Duration::from_micros(buffered.0.max(0) as u64) + DRAIN_SLACK
            });
            buffered <= Us::ZERO || Instant::now() >= by
        } else {
            // Paused: what is left plays after the pause.
            self.drained_by = None;
            false
        };
        if done {
            self.end_sent = true;
            self.core.send(Msg::LaneEnded {
                kind: Kind::Audio,
                gen: self.gen,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trimming_never_overflows() {
        // 48 kHz stereo 16-bit: 10 ms is 480 frames of 4 bytes.
        assert_eq!(trim_bytes(Us::from_ms(10), 48_000, 4, 10_000), 1_920);
        assert_eq!(trim_bytes(Us::from_ms(10), 48_000, 4, 1_000), 1_000);
        assert_eq!(trim_bytes(Us::from_ms(-5), 48_000, 4, 1_000), 0);
        // Two hours at 192 kHz in 8 channels of 32 bits: far past 32 bits, clamped to the data.
        let len = 1 << 20;
        assert_eq!(trim_bytes(Us::from_secs(7_200), 192_000, 32, len), len);
    }

    #[test]
    fn exact_ns_eliminates_truehd_and_dts_truncation_drift() {
        // One hour of TrueHD 48 kHz units (40 samples = 833.333... us each = 4_320_000 units):
        // truncating to 833 us loses 1.44 s/hr; nanosecond tracking loses < 2 ms/hr.
        let unit_ns = exact_ns(Us(833), 48_000);
        assert_eq!(unit_ns, 833_333);
        let hour_us = (unit_ns * 1200 * 3600) / 1000;
        assert!((hour_us - 3_600_000_000).abs() < 2_000);

        // DTS 512-sample frame at 48 kHz (10_666.666... us).
        assert_eq!(exact_ns(Us(10_666), 48_000), 10_666_666);

        // Partial writes sum cleanly to the whole chunk duration.
        let dur_ns = 13_333_328i64;
        let len = 16_000usize;
        let mut sum = 0i64;
        let mut at = 0usize;
        for step in [3_333, 4_001, 2_777, 5_889] {
            let next = (at + step).min(len);
            sum += part_ns(dur_ns, next, len) - part_ns(dur_ns, at, len);
            at = next;
        }
        assert_eq!(at, len);
        assert_eq!(sum, dur_ns);
    }

    #[test]
    fn coalesces_contiguous_truehd_and_stops_at_gaps() {
        let mk = |pts_us: i64, size: usize| {
            Arc::new(Packet {
                track: 1,
                pts: Us(pts_us),
                dts: None,
                duration: Some(Us(833)),
                key: true,
                data: vec![0xAA; size],
                pos: 0,
            })
        };
        let unit_ns = 1_000_000_000i64 / 1200;
        let mut queue = VecDeque::new();
        for i in 1..20 {
            queue.push_back(mk((i * unit_ns) / 1000, 1000));
        }
        // Coalesces up to COALESCE_UNITS (16) contiguous packets.
        let (chunk, left) = coalesce(mk(0, 1000), unit_ns, || queue.pop_front(), |_| unit_ns);
        assert_eq!(chunk.data.len(), COALESCE_UNITS * 1000);
        assert_eq!(chunk.dur_ns, COALESCE_UNITS as i64 * unit_ns);
        assert!(left.is_none());
        assert_eq!(queue.len(), 4);

        // Stops at a timestamp gap and returns the gapped packet in `left`.
        let mut gapped = VecDeque::from([mk(833, 500), mk(50_000, 500)]);
        let (chunk, left) = coalesce(mk(0, 500), unit_ns, || gapped.pop_front(), |_| unit_ns);
        assert_eq!(chunk.data.len(), 1000);
        assert_eq!(left.unwrap().pts, Us(50_000));
    }

    /// Feeds 10 ms packets for `secs`, each stamped `off(written)` away from where it belongs;
    /// the gaps noted, as (written, size).
    fn gaps(secs: i64, off: impl Fn(Us) -> Us) -> Vec<(Us, Us)> {
        let (mut drift, mut base, mut noted) = (Drift::default(), Us::from_secs(10), Vec::new());
        for i in 0..secs * 100 {
            let at = Us::from_ms(i * 10);
            let pts = Us::from_secs(10) + at + off(at);
            if let Some(g) = drift.gap(base, at, pts) {
                base += g;
                noted.push((at, g));
            }
        }
        noted
    }

    #[test]
    fn uneven_timestamps_are_no_gap() {
        // As a real DTS track: 75 ms early or late for up to 2.4 s, then back.
        let off = |at: Us| match at.0 / 1000 % 6_000 {
            1_000..1_600 => Us::from_ms(-74),
            2_000..4_400 => Us::from_ms(-64),
            4_600..5_200 => Us::from_ms(75),
            _ => Us::ZERO,
        };
        assert_eq!(gaps(60, off), []);
    }

    #[test]
    fn a_drift_that_stays_is_a_gap_once() {
        for ms in [60i64, -60] {
            // It wobbles on top: the part that is always there is what counts.
            let off = |at: Us| {
                if at < Us::from_secs(2) {
                    return Us::ZERO;
                }
                Us::from_ms(ms + ms.signum() * (at.0 / 10_000 % 3) * 10)
            };
            assert_eq!(gaps(30, off), [(Us::from_secs(7), Us::from_ms(ms))]);
        }
    }

    #[test]
    fn a_hole_is_a_gap_at_once() {
        for ms in [250, -250] {
            let off = |at: Us| Us::from_ms(if at < Us::from_secs(2) { 0 } else { ms });
            assert_eq!(gaps(30, off), [(Us::from_secs(2), Us::from_ms(ms))]);
        }
    }
}
