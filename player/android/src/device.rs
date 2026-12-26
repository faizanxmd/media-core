//! The Android device as the player sees it: which decoders exist (scanned once in Kotlin from
//! MediaCodecList), which audio can pass straight through, and the screen to draw on.

use crate::audio_out::JavaAudioOut;
use crate::caps::Caps;
use crate::decoders;
use crate::mediacodec::Codec;
use crate::ndk::{self, ANativeWindow};
use jni::objects::GlobalRef;
use jni::JavaVM;
use playback::decoding::DecoderConfig;
use playback::platform::{AudioDecoder, AudioFormat, AudioOutput, Platform, VideoDecoder};
use playback::raw_pcm::RawPcm;
use shared::Result;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A Choreographer sample older than this is no longer trusted (Kotlin samples every 2 s
/// while playing).
const VSYNC_ANCHOR_MAX_AGE_NS: i64 = 6_000_000_000;

/// The display's true refresh, measured from Choreographer samples: a TV may say 60 Hz and run
/// at 59.94, and a grid built on what it says is a tenth of a refresh off 2 s later.
#[derive(Default)]
struct Refresh {
    /// What the display says (ns).
    said: i64,
    /// The first and last samples of the run being measured, and the refreshes between them.
    first: i64,
    last: i64,
    count: i64,
}

impl Refresh {
    /// Takes a sample; the period as well as it is known (ns).
    fn sample(&mut self, said: i64, at: i64) -> i64 {
        let gap = at - self.last;
        let n = (gap as f64 / said as f64).round() as i64;
        // Off by a quarter of a refresh, the count of them is a guess; a long gap likewise.
        let sure = (gap - n * said).abs() <= said / 4;
        if said != self.said || gap > VSYNC_ANCHOR_MAX_AGE_NS || n < 1 || !sure {
            *self = Refresh {
                said,
                first: at,
                last: at,
                count: 0,
            };
            return said;
        }
        self.last = at;
        self.count += n;
        (at - self.first) / self.count
    }
}

pub struct Device {
    pub caps: Caps,
    pub vm: Arc<JavaVM>,
    /// None for a head start's device: it picks tracks but never opens sound.
    pub bridge: Option<GlobalRef>,
    pub window: Window,
    /// Live display vsync period in nanoseconds (initialized from `caps.vsync_ns`).
    pub vsync_ns: AtomicU64,
    /// Live Choreographer vsync timestamp (`CLOCK_MONOTONIC`), 0 when unset.
    pub vsync_phase_ns: AtomicI64,
    refresh: Mutex<Refresh>,
}

impl Device {
    pub fn new(caps: Caps, vm: Arc<JavaVM>, bridge: Option<GlobalRef>, window: Window) -> Device {
        let vsync_ns = AtomicU64::new(caps.vsync_ns);
        Device {
            caps,
            vm,
            bridge,
            window,
            vsync_ns,
            vsync_phase_ns: AtomicI64::new(0),
            refresh: Mutex::default(),
        }
    }

    /// Updates live vsync period (> 0) and/or Choreographer phase (> 0; < 0 clears to unset).
    /// With both, the period is the one measured from the samples so far.
    pub fn set_vsync(&self, period_ns: i64, phase_ns: i64) {
        let period_ns = if period_ns > 0 && phase_ns > 0 {
            let mut refresh = self.refresh.lock().unwrap_or_else(|p| p.into_inner());
            refresh.sample(period_ns, phase_ns)
        } else {
            period_ns
        };
        if period_ns > 0 {
            self.vsync_ns.store(period_ns as u64, Ordering::Release);
        }
        if phase_ns > 0 {
            self.vsync_phase_ns.store(phase_ns, Ordering::Release);
        } else if phase_ns < 0 {
            self.vsync_phase_ns.store(0, Ordering::Release);
        }
    }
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

/// 16-bit PCM needs no decoder: it goes straight to the output (`RawPcm`), so it plays on
/// every device and takes no MediaCodec instance. Sound a `core://` server decoded comes so.
fn plain_pcm(cfg: &DecoderConfig) -> bool {
    cfg.mime == "audio/raw" && cfg.audio.is_some()
}

impl Platform for Device {
    fn supports(&self, cfg: &DecoderConfig) -> bool {
        plain_pcm(cfg) || self.caps.candidates(cfg).next().is_some()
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
        if plain_pcm(cfg) {
            ndk::log(ndk::LOG_INFO, &format!("audio: core.pcm for {}", cfg.label));
            return Some(Box::new(RawPcm::new(cfg)));
        }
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

    fn max_pcm_channels(&self) -> u16 {
        match self.caps.max_pcm {
            0 => 8,
            n => n,
        }
    }

    fn passthrough(&self, encoding: i32, _rate: u32, channels: u16) -> bool {
        self.caps
            .passthrough
            .iter()
            .any(|(e, ch)| *e == encoding && channels <= *ch)
    }

    fn audio_output(&self, f: &AudioFormat) -> Result<Box<dyn AudioOutput>> {
        let Some(bridge) = &self.bridge else {
            return Err(shared::Error::Platform("no audio output yet".into()));
        };
        Ok(Box::new(JavaAudioOut::open(self.vm.clone(), bridge, f)?))
    }

    fn vsync(&self) -> Duration {
        let ns = self.vsync_ns.load(Ordering::Acquire);
        Duration::from_nanos(if ns > 0 { ns } else { self.caps.vsync_ns })
    }

    fn vsync_anchor_ns(&self) -> Option<i64> {
        let ns = self.vsync_phase_ns.load(Ordering::Acquire);
        // An old sample (after a long pause) has drifted off the real grid by the refresh
        // rate's error times the refreshes since: frames go at their due time until a new one.
        (ns > 0 && self.now_ns().saturating_sub(ns) <= VSYNC_ANCHOR_MAX_AGE_NS).then_some(ns)
    }

    fn boost_thread(&self) {
        #[cfg(target_os = "android")]
        {
            // PRIO_PROCESS (0), who = 0 -> current thread on Linux/Android;
            // -16 matches ANDROID_PRIORITY_AUDIO.
            const PRIO_PROCESS: std::os::raw::c_int = 0;
            extern "C" {
                fn setpriority(
                    which: std::os::raw::c_int,
                    who: u32,
                    prio: std::os::raw::c_int,
                ) -> std::os::raw::c_int;
            }
            // SAFETY: constant syscall arguments; EACCES or similar errors are harmless.
            unsafe {
                setpriority(PRIO_PROCESS, 0, -16);
            }
        }
    }

    fn log(&self, line: &str) {
        crate::ndk::log(crate::ndk::LOG_INFO, line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use playback::decoding;
    use playback::platform::AudioDecoder;
    use shared::codec::Transform;
    use shared::media::{AudioParams, Codec, Kind, Track};
    use shared::Us;

    #[test]
    fn a_tv_that_says_60_hz_is_measured_at_59_94() {
        let (said, real) = (16_666_666, 1e9 / 59.94);
        let mut r = Refresh::default();
        let at = |n: i64| 9_000_000_000 + (n as f64 * real) as i64;
        assert_eq!(r.sample(said, at(0)), said);
        for i in 1..30 {
            // Samples come about every 2 s, a little off.
            let got = r.sample(said, at(i * 121) + (i % 3) * 50_000);
            assert!((got - real as i64).abs() < 1_000, "{got} after {i}");
        }
        // After a long pause, or on another mode, it starts over from what the display says.
        assert_eq!(r.sample(said, at(9_000)), said);
        assert_eq!(r.sample(41_666_666, at(9_121)), 41_666_666);
        // A sample from nowhere near a refresh isn't measured with.
        assert_eq!(r.sample(said, at(9_300)), said);
        assert_eq!(r.sample(said, at(9_421) + said / 2), said);
    }

    fn truehd() -> Track {
        Track {
            id: 1,
            kind: Kind::Audio,
            codec: Codec::TrueHd,
            codec_id: "A_TRUEHD".into(),
            private: std::sync::Arc::from(Vec::new()),
            language: "en".into(),
            name: String::new(),
            default: true,
            forced: false,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: Some(AudioParams {
                sample_rate: 96_000,
                channels: 8,
                bits: 24,
            }),
        }
    }

    #[test]
    fn server_decoded_sound_needs_no_mediacodec() {
        let mut t = truehd();
        Transform::AudioPcm.apply_to(&mut t);
        let cfg = decoding::options(&t).unwrap().remove(0);
        assert!(plain_pcm(&cfg));
        // 7.1 at 48 kHz, 16-bit: frames of 16 bytes, passed through with their times.
        let mut d = RawPcm::new(&cfg);
        let f = d.format().unwrap();
        assert_eq!((f.encoding, f.sample_rate, f.channels), (2, 48_000, 8));
        assert!(d.queue(&[1u8; 16 * 10 + 3], Us::from_ms(40)).unwrap());
        let pcm = d.dequeue(std::time::Duration::ZERO).unwrap().unwrap();
        assert_eq!((pcm.pts, pcm.data.len()), (Us::from_ms(40), 160));
        assert!(d.dequeue(std::time::Duration::ZERO).unwrap().is_none());
        // The source track itself would need a TrueHD decoder.
        let cfg = decoding::options(&truehd()).unwrap().remove(0);
        assert!(!plain_pcm(&cfg));
    }

    #[test]
    fn pcm_slots_fill_and_flush() {
        let mut t = truehd();
        Transform::AudioPcm.apply_to(&mut t);
        let cfg = decoding::options(&t).unwrap().remove(0);
        let mut d = RawPcm::new(&cfg);
        let mut taken = 0;
        while d.queue(&[0u8; 32], Us::ZERO).unwrap() {
            taken += 1;
            assert!(taken < 100);
        }
        assert!(taken > 0);
        d.flush().unwrap();
        assert!(d.queue(&[0u8; 32], Us::ZERO).unwrap());
    }
}
