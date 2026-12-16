//! The engine's `AudioOutput` on CoreAudio: the default output unit (AUHAL) pulls 16-bit PCM
//! from a `Ring` in its render callback. The render's host time plus the active output device's
//! hardware/safety/stream latency is when its first sample is heard, which keeps the picture in
//! step (`Ring::played`) even over Bluetooth or HDMI.

use super::sys::*;
use crate::ring::{self, Ring};
use coreplayer::platform::{mono_ns, AudioFormat, AudioOutput};
use coreplayer::{Error, Result, Us};
use std::ffi::c_void;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// How much sound is queued ahead of the speakers.
const RING: Us = Us::from_ms(400);

const DEFAULT_OUTPUT_ADDR: AudioObjectPropertyAddress = AudioObjectPropertyAddress {
    selector: kAudioHardwarePropertyDefaultOutputDevice,
    scope: kAudioObjectPropertyScopeGlobal,
    element: kAudioObjectPropertyElementMain,
};

struct Shared {
    ring: Mutex<Ring>,
    cv: Condvar,
    out_ch: usize,
    /// Cached device + safety offset + output stream latency in nanoseconds.
    latency_ns: AtomicI64,
    fallback_rate: f64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Ring> {
        self.ring.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn hal_u32(
    object: AudioObjectID,
    selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope,
) -> Option<u32> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope,
        element: kAudioObjectPropertyElementMain,
    };
    let mut val: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: reads one u32 property from CoreAudio HAL.
    let st = unsafe {
        AudioObjectGetPropertyData(
            object,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut val as *mut u32).cast(),
        )
    };
    (st == 0 && size as usize >= std::mem::size_of::<u32>()).then_some(val)
}

fn hal_f64(
    object: AudioObjectID,
    selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope,
) -> Option<f64> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope,
        element: kAudioObjectPropertyElementMain,
    };
    let mut val: f64 = 0.0;
    let mut size = std::mem::size_of::<f64>() as u32;
    // SAFETY: reads one f64 property from CoreAudio HAL.
    let st = unsafe {
        AudioObjectGetPropertyData(
            object,
            &addr,
            0,
            std::ptr::null(),
            &mut size,
            (&mut val as *mut f64).cast(),
        )
    };
    (st == 0 && size as usize >= std::mem::size_of::<f64>()).then_some(val)
}

fn output_stream_latency_frames(device: AudioDeviceID) -> u32 {
    let addr = AudioObjectPropertyAddress {
        selector: kAudioDevicePropertyStreams,
        scope: kAudioObjectPropertyScopeOutput,
        element: kAudioObjectPropertyElementMain,
    };
    let mut size: u32 = 0;
    // SAFETY: queries the byte size of the output stream ID array.
    let st =
        unsafe { AudioObjectGetPropertyDataSize(device, &addr, 0, std::ptr::null(), &mut size) };
    let elem = std::mem::size_of::<AudioStreamID>();
    if st != 0 || (size as usize) < elem {
        return 0;
    }
    let count = size as usize / elem;
    let mut streams = vec![kAudioObjectUnknown; count];
    let mut io_size = (count * elem) as u32;
    // SAFETY: fills `streams` with up to `count` AudioStreamIDs.
    let st = unsafe {
        AudioObjectGetPropertyData(
            device,
            &addr,
            0,
            std::ptr::null(),
            &mut io_size,
            streams.as_mut_ptr().cast(),
        )
    };
    if st != 0 || (io_size as usize) < elem {
        return 0;
    }
    let stream = streams[0];
    hal_u32(
        stream,
        kAudioStreamPropertyLatency,
        kAudioObjectPropertyScopeGlobal,
    )
    .or_else(|| {
        hal_u32(
            stream,
            kAudioStreamPropertyLatency,
            kAudioObjectPropertyScopeOutput,
        )
    })
    .unwrap_or(0)
}

/// Queries the current default output device's combined device latency, safety offset, and
/// primary output stream latency in nanoseconds.
fn query_output_latency_ns(fallback_rate: f64) -> i64 {
    let mut dev: AudioDeviceID = kAudioObjectUnknown;
    let mut size = std::mem::size_of::<AudioDeviceID>() as u32;
    // SAFETY: reads the default output AudioDeviceID from the system object.
    let st = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject,
            &DEFAULT_OUTPUT_ADDR,
            0,
            std::ptr::null(),
            &mut size,
            (&mut dev as *mut AudioDeviceID).cast(),
        )
    };
    if st != 0 || dev == kAudioObjectUnknown {
        return 0;
    }
    let rate = hal_f64(
        dev,
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
    )
    .filter(|r| r.is_finite() && *r > 0.0)
    .unwrap_or(fallback_rate);
    let dev_latency = hal_u32(
        dev,
        kAudioDevicePropertyLatency,
        kAudioObjectPropertyScopeOutput,
    )
    .unwrap_or(0);
    let safety = hal_u32(
        dev,
        kAudioDevicePropertySafetyOffset,
        kAudioObjectPropertyScopeOutput,
    )
    .unwrap_or(0);
    let stream_latency = output_stream_latency_frames(dev);
    let total_frames = dev_latency as u64 + safety as u64 + stream_latency as u64;
    ring::frames_to_ns(total_frames, rate)
}

extern "C" fn on_default_device_change(
    _object_id: AudioObjectID,
    _num_addresses: u32,
    _addresses: *const AudioObjectPropertyAddress,
    client_data: *mut c_void,
) -> OSStatus {
    if client_data.is_null() {
        return 0;
    }
    // SAFETY: `client_data` is `Arc::as_ptr(&shared)`, kept alive until after
    // `AudioObjectRemovePropertyListener` returns in `Drop`.
    let shared = unsafe { &*(client_data as *const Shared) };
    let ns = query_output_latency_ns(shared.fallback_rate);
    shared.latency_ns.store(ns, Ordering::Relaxed);
    0
}

extern "C" fn render(
    refcon: *mut c_void,
    _flags: *mut u32,
    time: *const AudioTimeStamp,
    _bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> OSStatus {
    // SAFETY: refcon is the Arc<Shared> the output holds until the unit is disposed; `data`
    // and `time` are valid for the call. The stream is interleaved: one buffer.
    let (shared, abl) = unsafe { (&*(refcon as *const Shared), &mut *data) };
    if abl.number_buffers == 0 || abl.buffers[0].data.is_null() {
        return 0;
    }
    let b = &mut abl.buffers[0];
    let max_samples = (frames as usize)
        .saturating_mul(shared.out_ch)
        .min(b.data_byte_size as usize / 2);
    // SAFETY: the buffer holds at least max_samples 16-bit samples as we asked for.
    let out = unsafe { std::slice::from_raw_parts_mut(b.data.cast::<i16>(), max_samples) };
    // SAFETY: as above.
    let base_host = unsafe { time.as_ref() }
        .filter(|t| t.flags & kAudioTimeStampHostTimeValid != 0)
        .map_or_else(mono_ns, |t| host_ticks_to_ns(t.host_time));
    let host = base_host.saturating_add(shared.latency_ns.load(Ordering::Relaxed));
    // Never block the audio thread: if the engine holds the lock this instant, play silence.
    match shared.ring.try_lock() {
        Ok(mut r) => {
            r.render(out, host);
        }
        Err(_) => out.fill(0),
    }
    shared.cv.notify_all();
    0
}

struct Unit(AudioUnit);
// SAFETY: an AudioUnit may be driven from any thread; the output owning it is used by one
// thread at a time.
unsafe impl Send for Unit {}

pub struct AuOutput {
    unit: Unit,
    shared: Arc<Shared>,
    playing: bool,
    start_err: Option<OSStatus>,
    listener_registered: bool,
}

fn check(st: OSStatus, what: &str) -> Result<()> {
    if st == 0 {
        Ok(())
    } else {
        Err(Error::platform(format!("CoreAudio: {what} failed ({st})")))
    }
}

impl AuOutput {
    /// An output for `f` (16-bit PCM); `max_channels` caps what the device is sent (0: ask it).
    pub fn open(f: &AudioFormat, max_channels: u16) -> Result<AuOutput> {
        if f.encoding != coreplayer::codec::audio::encoding::PCM_16 {
            return Err(Error::platform(format!(
                "CoreAudio: only 16-bit PCM plays here (encoding {})",
                f.encoding
            )));
        }
        let desc = AudioComponentDescription {
            component_type: kAudioUnitType_Output,
            component_sub_type: kAudioUnitSubType_DefaultOutput,
            component_manufacturer: kAudioUnitManufacturer_Apple,
            component_flags: 0,
            component_flags_mask: 0,
        };
        // SAFETY: a valid description; the first match.
        let comp = unsafe { AudioComponentFindNext(std::ptr::null_mut(), &desc) };
        if comp.is_null() {
            return Err(Error::platform("CoreAudio: no output unit"));
        }
        let mut unit: AudioUnit = std::ptr::null_mut();
        // SAFETY: a component from FindNext.
        check(
            unsafe { AudioComponentInstanceNew(comp, &mut unit) },
            "opening the output",
        )?;
        let unit = Unit(unit);
        let disposer = Disposer(unit.0);

        // What the device itself takes: the output scope of element 0.
        let mut hw = AudioStreamBasicDescription::default();
        let mut size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
        // SAFETY: reads one ASBD.
        let device = if unsafe {
            AudioUnitGetProperty(
                unit.0,
                kAudioUnitProperty_StreamFormat,
                kAudioUnitScope_Output,
                0,
                (&mut hw as *mut AudioStreamBasicDescription).cast(),
                &mut size,
            )
        } == 0
        {
            hw.channels_per_frame.clamp(1, 16) as u16
        } else {
            2
        };
        let device = if max_channels > 0 {
            device.min(max_channels)
        } else {
            device
        };
        let out_ch = ring::out_channels(f.channels, device);

        let asbd = AudioStreamBasicDescription {
            sample_rate: f.sample_rate.max(1) as f64,
            format_id: kAudioFormatLinearPCM,
            format_flags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
            bytes_per_packet: 2 * out_ch as u32,
            frames_per_packet: 1,
            bytes_per_frame: 2 * out_ch as u32,
            channels_per_frame: out_ch as u32,
            bits_per_channel: 16,
            reserved: 0,
        };
        // SAFETY: one ASBD, read during the call.
        check(
            unsafe {
                AudioUnitSetProperty(
                    unit.0,
                    kAudioUnitProperty_StreamFormat,
                    kAudioUnitScope_Input,
                    0,
                    (&asbd as *const AudioStreamBasicDescription).cast(),
                    std::mem::size_of::<AudioStreamBasicDescription>() as u32,
                )
            },
            "setting the format",
        )?;
        // Surround keeps its speaker positions: WAVE order, as core-engine sends it.
        let bitmap = match out_ch {
            6 => Some(0x3f),  // L R C LFE Ls Rs
            8 => Some(0x63f), // L R C LFE Ls Rs Lsd Rsd
            _ => None,
        };
        if let Some(bitmap) = bitmap {
            let layout = AudioChannelLayout {
                tag: kAudioChannelLayoutTag_UseChannelBitmap,
                bitmap,
                number_descriptions: 0,
                descriptions: [AudioChannelDescription {
                    label: 0,
                    flags: 0,
                    coordinates: [0.0; 3],
                }],
            };
            // SAFETY: one layout, read during the call. A device that won't take it still
            // plays the channels in order.
            unsafe {
                AudioUnitSetProperty(
                    unit.0,
                    kAudioUnitProperty_AudioChannelLayout,
                    kAudioUnitScope_Input,
                    0,
                    (&layout as *const AudioChannelLayout).cast(),
                    std::mem::size_of::<AudioChannelLayout>() as u32,
                )
            };
        }

        let fallback_rate = f.sample_rate.max(1) as f64;
        let shared = Arc::new(Shared {
            ring: Mutex::new(Ring::new(f.sample_rate, f.channels, out_ch, RING)),
            cv: Condvar::new(),
            out_ch: out_ch as usize,
            latency_ns: AtomicI64::new(query_output_latency_ns(fallback_rate)),
            fallback_rate,
        });
        let cb = AURenderCallbackStruct {
            input_proc: render,
            input_proc_refcon: Arc::as_ptr(&shared) as *mut c_void,
        };
        // SAFETY: the struct is copied; the refcon outlives the unit (see Drop).
        check(
            unsafe {
                AudioUnitSetProperty(
                    unit.0,
                    kAudioUnitProperty_SetRenderCallback,
                    kAudioUnitScope_Input,
                    0,
                    (&cb as *const AURenderCallbackStruct).cast(),
                    std::mem::size_of::<AURenderCallbackStruct>() as u32,
                )
            },
            "setting the render callback",
        )?;
        // SAFETY: a configured unit.
        check(
            unsafe { AudioUnitInitialize(unit.0) },
            "starting the output",
        )?;
        std::mem::forget(disposer);
        // SAFETY: `shared` stays alive until after `AudioObjectRemovePropertyListener` in `Drop`.
        let listener_registered = unsafe {
            AudioObjectAddPropertyListener(
                kAudioObjectSystemObject,
                &DEFAULT_OUTPUT_ADDR,
                on_default_device_change,
                Arc::as_ptr(&shared) as *mut c_void,
            )
        } == 0;
        if listener_registered {
            shared
                .latency_ns
                .store(query_output_latency_ns(fallback_rate), Ordering::Relaxed);
        }
        Ok(AuOutput {
            unit,
            shared,
            playing: false,
            start_err: None,
            listener_registered,
        })
    }
}

/// Disposes a unit that failed to open.
struct Disposer(AudioUnit);
impl Drop for Disposer {
    fn drop(&mut self) {
        // SAFETY: a unit from AudioComponentInstanceNew, never initialized.
        unsafe { AudioComponentInstanceDispose(self.0) };
    }
}

impl AudioOutput for AuOutput {
    fn write(&mut self, data: &[u8], _pts: Us, _dur: Us, wait: Duration) -> Result<usize> {
        if let Some(st) = self.start_err.take() {
            return Err(Error::platform(format!(
                "CoreAudio: starting output failed ({st})"
            )));
        }
        let mut r = self.shared.lock();
        let n = r.push(data);
        if n > 0 || wait.is_zero() || data.is_empty() {
            return Ok(n);
        }
        let (mut r, _) = self
            .shared
            .cv
            .wait_timeout(r, wait)
            .unwrap_or_else(|p| p.into_inner());
        Ok(r.push(data))
    }

    fn play(&mut self) {
        if !self.playing {
            // SAFETY: an initialized unit.
            let st = unsafe { AudioOutputUnitStart(self.unit.0) };
            if st == 0 {
                self.playing = true;
                self.start_err = None;
            } else {
                self.start_err = Some(st);
            }
        }
    }

    fn pause(&mut self) {
        if self.playing {
            // SAFETY: an initialized unit; returns once the render callback has stopped.
            unsafe { AudioOutputUnitStop(self.unit.0) };
            self.playing = false;
        }
    }

    fn flush(&mut self) {
        self.shared.lock().flush();
    }

    fn played(&mut self) -> Option<(Us, i64)> {
        self.shared.lock().played()
    }

    fn buffered(&self) -> Us {
        self.shared.lock().buffered()
    }

    fn set_volume(&mut self, v: f32) {
        self.shared.lock().set_volume(v);
    }
}

impl Drop for AuOutput {
    fn drop(&mut self) {
        if self.listener_registered {
            // SAFETY: matches the exact registration in `open`; returns before `shared` drops.
            unsafe {
                AudioObjectRemovePropertyListener(
                    kAudioObjectSystemObject,
                    &DEFAULT_OUTPUT_ADDR,
                    on_default_device_change,
                    Arc::as_ptr(&self.shared) as *mut c_void,
                );
            }
        }
        // SAFETY: stopped, uninitialized and disposed once; no render call comes after, so
        // `shared` may go.
        unsafe {
            AudioOutputUnitStop(self.unit.0);
            AudioUnitUninitialize(self.unit.0);
            AudioComponentInstanceDispose(self.unit.0);
        }
    }
}
