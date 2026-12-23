//! Sound that needs no decoder.

use crate::decoding::{audio::encoding, DecoderConfig};
use crate::platform::{AudioDecoder, AudioFormat, Pcm};
use shared::error::Result;
use shared::time::Us;
use std::collections::VecDeque;
use std::time::Duration;

/// The "decoder" for 16-bit little-endian PCM (`audio/raw`, after any `Pcm16` filter): the
/// packets already are what the output takes, so they go straight through with their own
/// times. No hardware decoder is used up, and nothing is lost or delayed.
pub struct RawPcm {
    format: AudioFormat,
    queue: VecDeque<Pcm>,
}

impl RawPcm {
    /// Packets held before `queue` says "full", as a hardware decoder's input slots do.
    const SLOTS: usize = 8;

    pub fn new(cfg: &DecoderConfig) -> RawPcm {
        let a = cfg.audio.clone().unwrap_or_default();
        RawPcm {
            format: AudioFormat {
                encoding: encoding::PCM_16,
                sample_rate: a.sample_rate.max(1),
                channels: a.channels.max(1),
            },
            queue: VecDeque::new(),
        }
    }
}

impl AudioDecoder for RawPcm {
    fn name(&self) -> String {
        "core.pcm".into()
    }
    fn queue(&mut self, data: &[u8], pts: Us) -> Result<bool> {
        if self.queue.len() >= Self::SLOTS {
            return Ok(false);
        }
        // Whole frames only: a torn one would swap the channels of everything after it.
        let fb = self.format.frame_bytes();
        let whole = data.len() - data.len() % fb.max(1);
        if whole > 0 {
            self.queue.push_back(Pcm {
                pts,
                data: data[..whole].to_vec(),
            });
        }
        Ok(true)
    }
    fn dequeue(&mut self, _wait: Duration) -> Result<Option<Pcm>> {
        Ok(self.queue.pop_front())
    }
    fn format(&self) -> Option<AudioFormat> {
        Some(self.format)
    }
    fn flush(&mut self) -> Result<()> {
        self.queue.clear();
        Ok(())
    }
}
