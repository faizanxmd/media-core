//! The engine's `AudioOutput` on CoreAudio: the default output unit (AUHAL) pulls 16-bit PCM
//! from a `Ring` in its render callback. The render's host time is when its first sample is
//! heard, which is what keeps the picture in step (`Ring::played`).

use super::sys::*;
use crate::ring::{self, Ring};
use coreplayer::platform::{mono_ns, AudioFormat, AudioOutput};
use coreplayer::{Error, Result, Us};
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// How much sound is queued ahead of the speakers.
const RING: Us = Us::from_ms(400);

struct Shared {
    ring: Mutex<Ring>,
    cv: Condvar,
    out_ch: usize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Ring> {
        self.ring.lock().unwrap_or_else(|p| p.into_inner())
    }
}

extern "C" fn render(
    refcon: *mut c_void,
    _flags: *mut u32,
    time: *const AudioTimeStamp,
    _bus: u32,
    _frames: u32,
    data: *mut AudioBufferList,
) -> OSStatus {
    // SAFETY: refcon is the Arc<Shared> the output holds until the unit is disposed; `data`
    // and `time` are valid for the call. The stream is interleaved: one buffer.
    let (shared, abl) = unsafe { (&*(refcon as *const Shared), &mut *data) };
    if abl.number_buffers == 0 || abl.buffers[0].data.is_null() {
        return 0;
    }
    let b = &mut abl.buffers[0];
    let max_samples = (_frames as usize)
        .saturating_mul(shared.out_ch)
        .min(b.data_byte_size as usize / 2);
    // SAFETY: the buffer holds at least max_samples 16-bit samples as we asked for.
    let out = unsafe { std::slice::from_raw_parts_mut(b.data.cast::<i16>(), max_samples) };
    // SAFETY: as above.
    let host = unsafe { time.as_ref() }
        .filter(|t| t.flags & kAudioTimeStampHostTimeValid != 0)
        .map_or_else(mono_ns, |t| host_ticks_to_ns(t.host_time));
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

        let shared = Arc::new(Shared {
            ring: Mutex::new(Ring::new(f.sample_rate, f.channels, out_ch, RING)),
            cv: Condvar::new(),
            out_ch: out_ch as usize,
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
        Ok(AuOutput {
            unit,
            shared,
            playing: false,
            start_err: None,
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
        // SAFETY: stopped, uninitialized and disposed once; no render call comes after, so
        // `shared` may go.
        unsafe {
            AudioOutputUnitStop(self.unit.0);
            AudioUnitUninitialize(self.unit.0);
            AudioComponentInstanceDispose(self.unit.0);
        }
    }
}
