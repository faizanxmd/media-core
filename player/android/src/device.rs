//! The Android device as the engine sees it: which decoders exist (scanned once in Kotlin from
//! MediaCodecList), which audio can pass straight through, and the screen to draw on.

use crate::audio_out::JavaAudioOut;
use crate::decoders;
use crate::ndk::{self, ANativeWindow};
use coreplayer::codec::DecoderConfig;
use coreplayer::platform::{AudioDecoder, AudioFormat, AudioOutput, Platform, VideoDecoder};
use coreplayer::Result;
use jni::objects::GlobalRef;
use jni::JavaVM;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug, Default)]
pub struct DecoderInfo {
    pub mime: String,
    pub name: String,
    pub max_width: u32,
    pub max_height: u32,
    /// (profile, highest level) pairs, MediaCodecInfo.CodecProfileLevel constants.
    pub profiles: Vec<(i32, i32)>,
}

#[derive(Clone, Debug, Default)]
pub struct Caps {
    pub decoders: Vec<DecoderInfo>,
    /// (AudioFormat encoding, most channels) the output takes compressed.
    pub passthrough: Vec<(i32, u16)>,
    pub vsync_ns: u64,
    /// The device's RAM in bytes, when Kotlin said.
    pub ram: Option<u64>,
}

impl Caps {
    /// Lines from Kotlin, one per fact:
    /// `video|mime|name|maxW|maxH|p:l;p:l`, `audio|mime|name`, `pass|encoding|channels`, `vsync|ns`,
    /// `memory|bytes`.
    pub fn parse(lines: &[String]) -> Caps {
        let mut c = Caps {
            vsync_ns: 16_683_333,
            ..Default::default()
        };
        for l in lines {
            let f: Vec<&str> = l.split('|').collect();
            match f.as_slice() {
                ["video", mime, name, w, h, profiles] | ["audio", mime, name, w, h, profiles] => {
                    c.decoders.push(DecoderInfo {
                        mime: mime.to_string(),
                        name: name.to_string(),
                        max_width: w.parse().unwrap_or(0),
                        max_height: h.parse().unwrap_or(0),
                        profiles: profiles
                            .split(';')
                            .filter_map(|pl| {
                                let (p, l) = pl.split_once(':')?;
                                Some((p.parse().ok()?, l.parse().ok()?))
                            })
                            .collect(),
                    });
                }
                ["pass", enc, ch] => {
                    if let (Ok(e), Ok(n)) = (enc.parse(), ch.parse()) {
                        c.passthrough.push((e, n));
                    }
                }
                ["vsync", ns] => c.vsync_ns = ns.parse().unwrap_or(16_683_333),
                ["memory", b] => c.ram = b.parse().ok(),
                _ => {}
            }
        }
        c
    }

    /// Decoders that can take `cfg`, best first (the order Kotlin listed: hardware first).
    pub fn candidates<'a>(
        &'a self,
        cfg: &'a DecoderConfig,
    ) -> impl Iterator<Item = &'a DecoderInfo> + 'a {
        self.decoders
            .iter()
            .filter(move |d| d.mime == cfg.mime && fits(d, cfg))
    }
}

fn fits(d: &DecoderInfo, cfg: &DecoderConfig) -> bool {
    if let Some(v) = &cfg.video {
        // Width and height may be swapped (portrait video); compare the long and short sides.
        let (long, short) = (v.width.max(v.height), v.width.min(v.height));
        let (dl, ds) = (d.max_width.max(d.max_height), d.max_width.min(d.max_height));
        if dl > 0 && (long > dl || short > ds) {
            return false;
        }
    }
    let Some(p) = cfg.profile else { return true };
    if d.profiles.is_empty() {
        return true;
    }
    let dolby = cfg.mime == "video/dolby-vision";
    d.profiles.iter().any(|(dp, _)| {
        *dp == p
            // HEVC Main 10 decoders play HDR10 even when they don't list the HDR10 profile.
            || (!dolby && p == 0x1000 && *dp == 0x2)
            // Every H.264 decoder plays 8-bit High, listed or not.
            || (cfg.mime == "video/avc" && p == 0x08)
    })
}

pub struct Device {
    pub caps: Caps,
    pub vm: Arc<JavaVM>,
    pub bridge: GlobalRef,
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
            match decoders::Video::open(&d.name, cfg, self.window.0) {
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
            match decoders::Audio::open(&d.name, cfg) {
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
        Ok(Box::new(JavaAudioOut::open(
            self.vm.clone(),
            &self.bridge,
            f,
        )?))
    }

    fn vsync(&self) -> Duration {
        Duration::from_nanos(self.caps.vsync_ns)
    }
    fn log(&self, line: &str) {
        crate::ndk::log(crate::ndk::LOG_INFO, line);
    }
}
