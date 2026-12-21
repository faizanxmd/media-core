//! Per-connection packet transforms requested by a player (`ClientMsg::Transform`):
//! Dolby Vision profile 7 -> 8.1 conversion and server-side ffmpeg PCM audio decoding.

use crate::audio_decode::{self, PcmDecoder, Wake};
use crate::media::Media;
use crate::Stats;
use coreplayer::codec::dovi::P7ToP81;
use coreplayer::codec::{nal, Transform};
use coreplayer::media::{Packet, Track, TrackId};
use coreplayer::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// How long the end of a film waits for a decoder's last sound.
const PCM_DRAIN: Duration = Duration::from_secs(5);

/// The tracks one connection sends changed, and what changes them.
pub(crate) struct Changes {
    dovi: HashMap<TrackId, P7ToP81>,
    pcm: HashMap<TrackId, (Track, u16)>,
    decoders: HashMap<TrackId, PcmDecoder>,
    broken: HashSet<TrackId>,
    wake: Wake,
}

impl Changes {
    pub(crate) fn new(wake: Wake) -> Changes {
        Changes {
            dovi: HashMap::new(),
            pcm: HashMap::new(),
            decoders: HashMap::new(),
            broken: HashSet::new(),
            wake,
        }
    }

    pub(crate) fn add(&mut self, media: &Media, track: TrackId, kind: Transform) -> Result<()> {
        let t = media
            .manifest
            .info
            .track(track)
            .filter(|t| kind.applies(t))
            .ok_or_else(|| Error::unsupported(format!("can't change track {track} so")))?;
        match kind {
            Transform::DoviP81 => {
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

    pub(crate) fn restart(&mut self) {
        self.decoders.clear();
        self.broken.clear();
    }

    pub(crate) fn keep_only(&mut self, tracks: &[TrackId]) {
        self.decoders.retain(|t, _| tracks.contains(t));
    }

    pub(crate) fn video(&mut self, p: &mut Packet, local: &mut Stats) {
        if self.dovi.is_empty() {
            return;
        }
        if let Some(f) = self.dovi.get_mut(&p.track) {
            let (c, e) = (f.converted, f.el_dropped);
            f.convert(&mut p.data);
            local.dovi_rpus += f.converted - c;
            local.dovi_el_dropped += f.el_dropped - e;
        }
    }

    /// Streams packet `p` directly without allocating on the direct-play path, or feeds
    /// a server-side PCM decoder when enabled for that track.
    pub(crate) fn pass(
        &mut self,
        mut p: Packet,
        local: &mut Stats,
        mut emit: impl FnMut(&Packet, &mut Stats) -> Result<()>,
    ) -> Result<()> {
        if self.pcm.is_empty() {
            self.video(&mut p, local);
            return emit(&p, local);
        }
        let Some((t, max)) = self.pcm.get(&p.track) else {
            self.video(&mut p, local);
            return emit(&p, local);
        };
        if self.broken.contains(&p.track) {
            return Ok(());
        }
        if !self.decoders.contains_key(&p.track) {
            match PcmDecoder::start(t, *max, p.pts, self.wake.clone()) {
                Ok(d) => {
                    local.pcm_decoders += 1;
                    self.decoders.insert(p.track, d);
                }
                Err(_) => {
                    self.broken.insert(p.track);
                    return Ok(());
                }
            }
        }
        let d = self.decoders.get_mut(&p.track).expect("just made");
        if d.feed(&p).is_err() {
            let id = p.track;
            self.decoders.remove(&id);
            self.broken.insert(id);
            return Ok(());
        }
        let out = d.take();
        local.pcm_packets += out.len() as u64;
        for pkt in &out {
            emit(pkt, local)?;
        }
        Ok(())
    }

    pub(crate) fn ready(&mut self, local: &mut Stats) -> Vec<Packet> {
        let mut out = Vec::new();
        for d in self.decoders.values_mut() {
            out.extend(d.take());
        }
        local.pcm_packets += out.len() as u64;
        out
    }

    pub(crate) fn finish(&mut self, local: &mut Stats) -> Vec<Packet> {
        let mut out = Vec::new();
        for (_, mut d) in self.decoders.drain() {
            out.extend(d.finish(PCM_DRAIN));
        }
        out.sort_by_key(|p| p.pts);
        local.pcm_packets += out.len() as u64;
        out
    }
}
