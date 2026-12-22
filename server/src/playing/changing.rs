//! What goes out otherwise than the film has it: tracks a player can't play as they are, and
//! pictures it would only throw away.

use crate::playing::audio_decode::{self, PcmDecoder, Wake};
use crate::playing::media::Media;
use crate::server::Shared;
use shared::codec::dovi::P7ToP81;
use shared::codec::{nal, RefCheck, Transform};
use shared::media::{Packet, Track, TrackId};
use shared::{Error, Result, Us};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// Leaving out, after an exact seek, the pictures before its target that nothing refers to:
/// the player decodes them only to throw them away. Keyframes, reference pictures, sound and
/// subtitles all go, so the picture at the target comes out the same.
pub struct Thin {
    track: TrackId,
    check: RefCheck,
    /// NAL length size of the track's packets (0: start codes).
    length_size: usize,
    until: Us,
}

impl Thin {
    /// For an exact seek to `until` on `media` as it is selected now; None when its picture
    /// can't be thinned (no picture, or a codec whose pictures can't be told apart).
    pub fn new(media: &Media, until: Us) -> Option<Thin> {
        let track = media.video_track()?;
        let t = media.manifest.info.track(track)?;
        let (check, length_size) = RefCheck::for_track(t)?;
        Some(Thin {
            track,
            check,
            length_size,
            until,
        })
    }

    /// Whether nothing more can be left out: `p` is decoded at or after the target, and every
    /// later packet shows at or after it too.
    pub fn over(&self, p: &Packet) -> bool {
        p.track == self.track
            && (p.dts.unwrap_or(p.pts) >= self.until || p.pts >= self.until + Us::from_secs(5))
    }

    pub fn skips(&self, p: &Packet) -> bool {
        p.track == self.track
            && !p.key
            && p.pts < self.until
            && self.check.droppable_packet(&p.data, self.length_size)
    }
}

/// The tracks one connection sends changed, and what changes them.
pub struct Changes {
    shared: Arc<Shared>,
    /// Video tracks sent as Dolby Vision 8.1, each with its converter.
    dovi: HashMap<TrackId, P7ToP81>,
    /// Sound tracks sent as PCM, with the most channels each may have; their decoders, made
    /// at the first packet after each seek.
    pcm: HashMap<TrackId, (Track, u16)>,
    decoders: HashMap<TrackId, PcmDecoder>,
    /// Decoders that failed since the last seek: that sound is left out until the next.
    broken: HashSet<TrackId>,
    wake: Wake,
}

/// How long the end of a film waits for a decoder's last sound.
const PCM_DRAIN: Duration = Duration::from_secs(5);

impl Changes {
    pub fn new(shared: Arc<Shared>, wake: Wake) -> Changes {
        Changes {
            shared,
            dovi: HashMap::new(),
            pcm: HashMap::new(),
            decoders: HashMap::new(),
            broken: HashSet::new(),
            wake,
        }
    }

    pub fn add(&mut self, media: &Media, track: TrackId, kind: Transform) -> Result<()> {
        let t = media
            .manifest
            .info
            .track(track)
            .filter(|t| kind.applies(t))
            .ok_or_else(|| Error::unsupported(format!("can't change track {track} so")))?;
        match kind {
            Transform::DoviP81 => {
                // Annex B when the track has no hvcC to say otherwise.
                let len = nal::parse_hvcc(&t.private).map_or(0, |h| h.length_size);
                self.dovi.entry(track).or_insert_with(|| P7ToP81::new(len));
            }
            Transform::AudioPcm | Transform::AudioPcmMax(_) => {
                if !audio_decode::available() {
                    return Err(Error::unsupported("no ffmpeg to decode sound with"));
                }
                let max = kind.max_channels().unwrap_or(8);
                self.pcm.insert(track, (t.clone(), max));
            }
        }
        Ok(())
    }

    /// After a seek: the decoders start again from the next packet.
    pub fn restart(&mut self) {
        self.decoders.clear();
        self.broken.clear();
    }

    /// Only these tracks are sent now: other decoders go.
    pub fn keep_only(&mut self, tracks: &[TrackId]) {
        self.decoders.retain(|t, _| tracks.contains(t));
    }

    pub fn video(&mut self, p: &mut Packet) {
        if let Some(f) = self.dovi.get_mut(&p.track) {
            let (c, e) = (f.converted, f.el_dropped);
            f.convert(&mut p.data);
            let mut stats = self.shared.stats();
            stats.dovi_rpus += f.converted - c;
            stats.dovi_el_dropped += f.el_dropped - e;
        }
    }

    /// What goes out for packet `p`: itself, changed or not, or for a decoded track the PCM
    /// made so far.
    pub fn pass(&mut self, mut p: Packet) -> Vec<Packet> {
        let Some((t, max)) = self.pcm.get(&p.track) else {
            self.video(&mut p);
            return vec![p];
        };
        if self.broken.contains(&p.track) {
            return Vec::new();
        }
        if !self.decoders.contains_key(&p.track) {
            match PcmDecoder::start(t, *max, p.pts, self.wake.clone()) {
                Ok(d) => {
                    self.shared.stats().pcm_decoders += 1;
                    self.decoders.insert(p.track, d);
                }
                Err(_) => {
                    self.broken.insert(p.track);
                    return Vec::new();
                }
            }
        }
        let d = self.decoders.get_mut(&p.track).expect("just made");
        if d.feed(&p).is_err() {
            let id = p.track;
            self.decoders.remove(&id);
            self.broken.insert(id);
            return Vec::new();
        }
        let out = d.take();
        self.shared.stats().pcm_packets += out.len() as u64;
        out
    }

    /// PCM every decoder has ready.
    pub fn ready(&mut self) -> Vec<Packet> {
        let mut out = Vec::new();
        for d in self.decoders.values_mut() {
            out.extend(d.take());
        }
        self.shared.stats().pcm_packets += out.len() as u64;
        out
    }

    /// The end of the film: the rest of every decoder's sound, then they go.
    pub fn finish(&mut self) -> Vec<Packet> {
        let mut out = Vec::new();
        for (_, mut d) in self.decoders.drain() {
            out.extend(d.finish(PCM_DRAIN));
        }
        out.sort_by_key(|p| p.pts);
        self.shared.stats().pcm_packets += out.len() as u64;
        out
    }
}
