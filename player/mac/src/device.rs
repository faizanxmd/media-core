//! The Mac as the player sees it: VideoToolbox for pictures, CoreAudio for sound, PCM only.

use crate::caps::Caps;
use crate::sink::Sink;
use playback::decoding::DecoderConfig;
use playback::platform::{AudioDecoder, AudioFormat, AudioOutput, Platform, VideoDecoder};
use playback::raw_pcm::RawPcm;
use shared::Result;
use std::sync::Arc;
use std::time::Duration;

pub struct Device {
    pub caps: Caps,
    /// None for a head start's device: it picks tracks but never makes a decoder or a sound.
    pub sink: Option<Arc<Sink>>,
}

impl Platform for Device {
    fn supports(&self, cfg: &DecoderConfig) -> bool {
        self.caps.supports(cfg)
    }

    fn video_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn VideoDecoder>> {
        if !self.caps.supports(cfg) {
            return None;
        }
        let sink = self.sink.clone()?;
        #[cfg(target_os = "macos")]
        {
            match crate::mac::video::VtDecoder::open(cfg, sink) {
                Ok(d) => {
                    self.log(&format!("video: VideoToolbox for {}", cfg.label));
                    Some(Box::new(d))
                }
                Err(e) => {
                    self.log(&format!("video: VideoToolbox refused {}: {e}", cfg.label));
                    None
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = sink;
            None
        }
    }

    fn audio_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn AudioDecoder>> {
        // 16-bit PCM (what core-engine decodes sound to) needs no decoder at all.
        (cfg.mime == "audio/raw" && cfg.audio.is_some())
            .then(|| Box::new(RawPcm::new(cfg)) as Box<dyn AudioDecoder>)
    }

    fn passthrough(&self, _encoding: i32, _rate: u32, _channels: u16) -> bool {
        false
    }

    fn max_pcm_channels(&self) -> u16 {
        match self.caps.max_channels {
            0 => 8, // asked of the device when the output opens: it mixes down itself
            n => n,
        }
    }

    fn audio_output(&self, f: &AudioFormat) -> Result<Box<dyn AudioOutput>> {
        if self.sink.is_none() {
            return Err(shared::Error::platform("no sound for a head start"));
        }
        #[cfg(target_os = "macos")]
        {
            Ok(Box::new(crate::mac::audio::AuOutput::open(
                f,
                self.caps.max_channels,
            )?))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(shared::Error::platform(format!(
                "no sound output on this system ({} Hz, {} ch)",
                f.sample_rate, f.channels
            )))
        }
    }

    fn vsync(&self) -> Duration {
        Duration::from_nanos(self.caps.vsync_ns)
    }

    fn log(&self, line: &str) {
        if std::env::var_os("COREPLAYER_LOG").is_some() {
            eprintln!("coreplayer: {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use playback::decoding;
    use shared::codec::Transform;
    use shared::media::{AudioParams, Codec, Kind, Track};
    use shared::Us;

    #[test]
    fn server_decoded_sound_plays_as_it_comes() {
        let mut t = Track {
            id: 1,
            kind: Kind::Audio,
            codec: Codec::Eac3,
            codec_id: "A_EAC3".into(),
            private: Arc::from(Vec::new()),
            language: "en".into(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: Some(AudioParams {
                sample_rate: 48_000,
                channels: 6,
                bits: 16,
            }),
        };
        let d = Device {
            caps: Caps::default(),
            sink: None,
        };
        let cfg = decoding::options(&t).unwrap().remove(0);
        assert!(!d.supports(&cfg));
        assert!(!d.passthrough(6, 48_000, 6));
        Transform::AudioPcm.apply_to(&mut t);
        let cfg = decoding::options(&t).unwrap().remove(0);
        assert!(d.supports(&cfg));
        let mut dec = d.audio_decoder(&cfg).unwrap();
        assert_eq!(dec.format().unwrap().channels, 6);
        assert!(dec.queue(&[0u8; 120], Us::ZERO).unwrap());
        // A head start never opens sound or pictures.
        assert!(d.audio_output(&dec.format().unwrap()).is_err());
        assert_eq!(d.vsync(), Duration::from_nanos(16_666_667));
    }
}
