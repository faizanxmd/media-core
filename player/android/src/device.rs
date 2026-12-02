//! The Android device as the engine sees it: which decoders exist (scanned once in Kotlin from
//! MediaCodecList), which audio can pass straight through, and the screen to draw on.

use crate::audio_out::JavaAudioOut;
use crate::caps::Caps;
use crate::decoders;
use crate::mediacodec::Codec;
use crate::ndk::{self, ANativeWindow};
use coreplayer::codec::DecoderConfig;
use coreplayer::platform::{AudioDecoder, AudioFormat, AudioOutput, Platform, VideoDecoder};
use coreplayer::Result;
use jni::objects::GlobalRef;
use jni::JavaVM;
use std::sync::Arc;
use std::time::Duration;

pub struct Device {
    pub caps: Caps,
    pub vm: Arc<JavaVM>,
    /// None for a prewarm's device: it picks tracks but never opens sound.
    pub bridge: Option<GlobalRef>,
    pub window: Window,
}

/// The ANativeWindow for the app's Surface, released once nothing uses it.
pub struct Window(pub *mut ANativeWindow);
// SAFETY: ANativeWindow is reference-counted and thread-safe; we only pass it to MediaCodec.
unsafe impl Send for Window {}
unsafe impl Sync for Window {}

impl Drop for Window {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: acquired with ANativeWindow_fromSurface, released once.
            unsafe { ndk::ANativeWindow_release(self.0) };
        }
    }
}

impl Platform for Device {
    fn supports(&self, cfg: &DecoderConfig) -> bool {
        self.caps.candidates(cfg).next().is_some()
    }

    fn video_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn VideoDecoder>> {
        for d in self.caps.candidates(cfg) {
            match Codec::open(&d.name, cfg, self.window.0).map(|c| decoders::Video::new(c, cfg)) {
                Ok(v) => {
                    ndk::log(
                        ndk::LOG_INFO,
                        &format!("video: {} for {}", d.name, cfg.label),
                    );
                    return Some(Box::new(v));
                }
                Err(e) => ndk::log(
                    ndk::LOG_WARN,
                    &format!("video: {} refused {}: {e}", d.name, cfg.label),
                ),
            }
        }
        None
    }

    fn audio_decoder(&self, cfg: &DecoderConfig) -> Option<Box<dyn AudioDecoder>> {
        for d in self.caps.candidates(cfg) {
            match Codec::open(&d.name, cfg, std::ptr::null_mut())
                .map(|c| decoders::Audio::new(c, cfg))
            {
                Ok(a) => {
                    ndk::log(
                        ndk::LOG_INFO,
                        &format!("audio: {} for {}", d.name, cfg.label),
                    );
                    return Some(Box::new(a));
                }
                Err(e) => ndk::log(
                    ndk::LOG_WARN,
                    &format!("audio: {} refused {}: {e}", d.name, cfg.label),
                ),
            }
        }
        None
    }

    fn passthrough(&self, encoding: i32, _rate: u32, channels: u16) -> bool {
        self.caps
            .passthrough
            .iter()
            .any(|(e, ch)| *e == encoding && channels <= *ch)
    }

    fn audio_output(&self, f: &AudioFormat) -> Result<Box<dyn AudioOutput>> {
        let Some(bridge) = &self.bridge else {
            return Err(coreplayer::Error::Platform("no audio output yet".into()));
        };
        Ok(Box::new(JavaAudioOut::open(self.vm.clone(), bridge, f)?))
    }

    fn vsync(&self) -> Duration {
        Duration::from_nanos(self.caps.vsync_ns)
    }
    fn log(&self, line: &str) {
        crate::ndk::log(crate::ndk::LOG_INFO, line);
    }
}
