//! The audio output: an AudioTrack owned by Kotlin (`AudioOut.kt`), fed from Rust.
//!
//! AudioTrack is a Java API, and the only one that can send DD+ and DTS straight to the TV, so
//! the output lives in Kotlin. Rust writes into the track's direct ByteBuffer (no copy across
//! JNI) and asks it what has been heard. Everything else, timing included, stays in Rust.

use coreplayer::platform::{mono_ns, AudioFormat, AudioOutput};
use coreplayer::{Error, Result, Us};
use jni::objects::{GlobalRef, JByteBuffer, JValue};
use jni::JavaVM;
use std::sync::Arc;
use std::time::Duration;

pub struct JavaAudioOut {
    vm: Arc<JavaVM>,
    out: GlobalRef,
    buf: *mut u8,
    cap: usize,
    format: AudioFormat,
    /// Exact PCM bytes written since the last flush (zero rounding drift for PCM).
    written_bytes: u64,
    /// Exact media nanoseconds written since the last flush (avoids µs truncation drift on
    /// short compressed units like TrueHD or partial writes).
    written_ns: i64,
    /// The last position heard (at `heard_at`, monotonic ns: the clock Kotlin's
    /// System.nanoTime reads).
    heard: Us,
    heard_at: i64,
    playing: bool,
    /// Time spent playing since the last flush (ns), and when the current run began (0: not
    /// running): what was heard, roughly, when the hardware never reports.
    ran_ns: i64,
    run_from: i64,
}

/// Room left for the output's latency when guessing what was heard from time alone.
const UNHEARD_ALLOWANCE_NS: i64 = 500_000_000;

// SAFETY: `buf` points into a direct ByteBuffer kept alive by `out` (a global ref); it is only
// touched by the audio lane thread that owns this value.
unsafe impl Send for JavaAudioOut {}

impl JavaAudioOut {
    /// Opens an AudioTrack for `f` through the Kotlin bridge.
    pub fn open(vm: Arc<JavaVM>, bridge: &GlobalRef, f: &AudioFormat) -> Result<JavaAudioOut> {
        let mut env = vm.attach_current_thread_permanently().map_err(jerr)?;
        // The thread stays attached: free the local references made here on the way out.
        env.with_local_frame(4, |env| {
            Ok::<_, jni::errors::Error>(Self::open_in(env, vm.clone(), bridge, f))
        })
        .map_err(jerr)?
    }

    fn open_in(
        env: &mut jni::JNIEnv,
        vm: Arc<JavaVM>,
        bridge: &GlobalRef,
        f: &AudioFormat,
    ) -> Result<JavaAudioOut> {
        let obj = env
            .call_method(
                bridge.as_obj(),
                "openAudio",
                "(III)Lapp/mediacore/player/AudioOut;",
                &[
                    JValue::Int(f.encoding),
                    JValue::Int(f.sample_rate as i32),
                    JValue::Int(f.channels as i32),
                ],
            )
            .and_then(|v| v.l())
            .map_err(jerr)?;
        if obj.is_null() {
            return Err(Error::platform(format!(
                "this TV can't open audio as encoding {} / {} Hz / {} ch",
                f.encoding, f.sample_rate, f.channels
            )));
        }
        let bb = env
            .call_method(&obj, "buffer", "()Ljava/nio/ByteBuffer;", &[])
            .and_then(|v| v.l())
            .map_err(jerr)?;
        let bb = JByteBuffer::from(bb);
        let buf = env.get_direct_buffer_address(&bb).map_err(jerr)?;
        let cap = env.get_direct_buffer_capacity(&bb).map_err(jerr)?;
        let out = env.new_global_ref(obj).map_err(jerr)?;
        Ok(JavaAudioOut {
            vm,
            out,
            buf,
            cap,
            format: *f,
            written_bytes: 0,
            written_ns: 0,
            heard: Us::ZERO,
            heard_at: 0,
            playing: false,
            ran_ns: 0,
            run_from: 0,
        })
    }

    /// Runs `f` with this thread's JNI environment and the AudioOut object.
    fn with<T>(
        &self,
        f: impl FnOnce(&mut jni::JNIEnv, &jni::objects::JObject) -> jni::errors::Result<T>,
    ) -> Result<T> {
        let mut env = self.vm.attach_current_thread_permanently().map_err(jerr)?;
        let r = f(&mut env, self.out.as_obj());
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
        r.map_err(jerr)
    }

    fn void(&self, name: &str) {
        let _ = self.with(|env, o| env.call_method(o, name, "()V", &[]).map(|_| ()));
    }
}

pub fn jerr(e: jni::errors::Error) -> Error {
    Error::platform(format!("jni: {e}"))
}

impl AudioOutput for JavaAudioOut {
    fn write(&mut self, data: &[u8], pts: Us, dur: Us, wait: Duration) -> Result<usize> {
        let n = data.len().min(self.cap);
        // SAFETY: buf has `cap` bytes; n <= cap; the buffer is not shared with any other writer.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.buf, n) };
        let took = self.with(|env, o| {
            env.call_method(
                o,
                "write",
                "(IJ)I",
                &[JValue::Int(n as i32), JValue::Long(pts.0)],
            )?
            .i()
        })?;
        if took < 0 {
            return Err(Error::platform(format!("AudioTrack.write failed ({took})")));
        }
        let took = took as usize;
        if took == 0 {
            std::thread::sleep(wait);
            return Ok(0);
        }
        self.written_bytes += took as u64;
        self.written_ns +=
            (dur.0 as i128 * 1_000 * took as i128 / data.len().max(1) as i128) as i64;
        Ok(took)
    }
    fn play(&mut self) {
        self.void("play");
        self.playing = true;
        if self.run_from == 0 {
            self.run_from = mono_ns();
        }
        // The last report is from before the pause: carry it forward from now.
        if self.heard_at > 0 {
            self.heard_at = mono_ns();
        }
    }
    fn pause(&mut self) {
        self.void("pause");
        self.playing = false;
        if self.run_from > 0 {
            self.ran_ns += (mono_ns() - self.run_from).max(0);
            self.run_from = 0;
        }
    }
    fn flush(&mut self) {
        self.void("flush");
        self.written_bytes = 0;
        self.written_ns = 0;
        self.heard = Us::ZERO;
        self.heard_at = 0;
        // Flushing pauses the track too: the next run starts with the next play.
        self.ran_ns = 0;
        self.run_from = 0;
    }
    fn played(&mut self) -> Option<(Us, i64)> {
        // Kotlin answers with one long holding microseconds heard, and stores the nanoTime
        // of that report for the second call; two calls keep the JNI signature trivial.
        let us = self
            .with(|env, o| env.call_method(o, "playedUs", "()J", &[])?.j())
            .ok()?;
        if us < 0 {
            return None;
        }
        let at = self
            .with(|env, o| env.call_method(o, "playedAtNs", "()J", &[])?.j())
            .ok()?;
        self.heard = Us(us);
        self.heard_at = at;
        Some((Us(us), at))
    }
    fn buffered(&self) -> Us {
        // Reports come every few tens of ms and stop short of the end of the sound: while
        // playing, the last one is carried forward to now.
        let heard = if self.playing && self.heard_at > 0 {
            self.heard + Us((mono_ns() - self.heard_at).max(0) / 1000)
        } else if self.heard_at == 0 {
            // No report yet (or ever, on some outputs): the time spent playing, less room for
            // latency, so the end of the film can't wait on a word that never comes.
            let mut ran = self.ran_ns;
            if self.run_from > 0 {
                ran += (mono_ns() - self.run_from).max(0);
            }
            Us((ran - UNHEARD_ALLOWANCE_NS).max(0) / 1000)
        } else {
            self.heard
        };
        (self.written() - heard).max(Us::ZERO)
    }
    fn written(&self) -> Us {
        if self.format.is_pcm() && self.format.sample_rate > 0 {
            let fb = self.format.frame_bytes();
            if fb > 0 {
                let frames = self.written_bytes / fb as u64;
                return Us((frames as u128 * 1_000_000 / self.format.sample_rate as u128) as i64);
            }
        }
        Us(self.written_ns / 1000)
    }
    fn set_volume(&mut self, v: f32) {
        let _ = self.with(|env, o| {
            env.call_method(o, "setVolume", "(F)V", &[JValue::Float(v)])
                .map(|_| ())
        });
    }
}

impl Drop for JavaAudioOut {
    fn drop(&mut self) {
        self.void("release");
    }
}
