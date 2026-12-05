//! The app's callbacks (`CoreCallbacks`), called from the player's threads.

use crate::events;
use coreplayer::engine::{Event, Listener};
use coreplayer::subtitle::Body;
use std::ffi::{c_char, c_void, CString};
use std::sync::RwLock;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CoreBitmap {
    pub argb: *const u32,
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CoreCallbacks {
    pub context: *mut c_void,
    pub on_event: Option<extern "C" fn(*mut c_void, i32, *const c_char)>,
    pub on_cues: Option<extern "C" fn(*mut c_void, *const c_char, *const CoreBitmap, usize)>,
    pub on_frame: Option<extern "C" fn(*mut c_void, *mut c_void, i64, i64)>,
    pub on_video_flush: Option<extern "C" fn(*mut c_void)>,
}

/// The callbacks, and whether they may still be called: `close` shuts the gate once the
/// player is gone, waiting for a callback in progress, so none runs after
/// `core_player_destroy` returns.
pub struct Sink {
    cb: CoreCallbacks,
    open: RwLock<bool>,
}

// SAFETY: the header requires the callbacks to be callable from any thread, and `context` to
// stay valid until `core_player_destroy`; `open` keeps every call inside that window.
unsafe impl Send for Sink {}
unsafe impl Sync for Sink {}

/// A string for C: interior NULs (which no JSON we make has) end it early instead of failing.
fn cstring(s: String) -> CString {
    CString::new(s).unwrap_or_else(|e| {
        let n = e.nul_position();
        let mut v = e.into_vec();
        v.truncate(n);
        CString::new(v).unwrap_or_default()
    })
}

impl Sink {
    pub fn new(cb: CoreCallbacks) -> Sink {
        Sink {
            cb,
            open: RwLock::new(true),
        }
    }

    /// Runs `f` with the callbacks while the gate is open.
    fn with(&self, f: impl FnOnce(&CoreCallbacks)) {
        let open = self.open.read().unwrap_or_else(|p| p.into_inner());
        if *open {
            f(&self.cb);
        }
    }

    /// No callback runs after this returns.
    pub fn close(&self) {
        *self.open.write().unwrap_or_else(|p| p.into_inner()) = false;
    }

    pub fn event(&self, kind: i32, json: String) {
        let s = cstring(json);
        self.with(|cb| {
            if let Some(f) = cb.on_event {
                f(cb.context, kind, s.as_ptr());
            }
        });
    }

    pub fn cues(&self, cues: &[coreplayer::subtitle::Cue]) {
        let json = cstring(events::cues(cues));
        let bitmaps: Vec<CoreBitmap> = cues
            .iter()
            .filter_map(|c| match &c.body {
                Body::Bitmap(b) => Some(CoreBitmap {
                    argb: b.argb.as_ptr(),
                    width: b.width,
                    height: b.height,
                }),
                _ => None,
            })
            .collect();
        self.with(|cb| {
            if let Some(f) = cb.on_cues {
                f(cb.context, json.as_ptr(), bitmaps.as_ptr(), bitmaps.len());
            }
        });
    }

    /// Hands a picture (a CVPixelBufferRef, still owned by the caller) to the app.
    pub fn frame(&self, pixel_buffer: *mut c_void, pts_us: i64, at_ns: i64) {
        self.with(|cb| {
            if let Some(f) = cb.on_frame {
                f(cb.context, pixel_buffer, pts_us, at_ns);
            }
        });
    }

    pub fn video_flush(&self) {
        self.with(|cb| {
            if let Some(f) = cb.on_video_flush {
                f(cb.context);
            }
        });
    }
}

/// The engine's listener for one film: its events go to the sink.
pub struct Relay(pub std::sync::Arc<Sink>);

impl Listener for Relay {
    fn event(&self, e: Event) {
        match &e {
            Event::Cues(c) => self.0.cues(c),
            other => {
                if let Some((kind, json)) = events::event(other) {
                    self.0.event(kind, json);
                }
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use coreplayer::engine::Phase;
    use coreplayer::subtitle::{Bitmap, Cue};
    use coreplayer::Us;
    use std::ffi::CStr;
    use std::sync::{Arc, Mutex};

    /// What the callbacks saw, for tests.
    #[derive(Default)]
    pub struct Seen {
        pub events: Mutex<Vec<(i32, String)>>,
        pub cues: Mutex<Vec<(String, Vec<Vec<u32>>)>>,
        pub flushes: Mutex<u32>,
    }

    extern "C" fn on_event(ctx: *mut c_void, kind: i32, json: *const c_char) {
        // SAFETY: ctx is the `Seen` the test keeps alive; json is a valid C string for the call.
        let seen = unsafe { &*(ctx as *const Seen) };
        let s = unsafe { CStr::from_ptr(json) }
            .to_string_lossy()
            .into_owned();
        seen.events.lock().unwrap().push((kind, s));
    }

    extern "C" fn on_cues(ctx: *mut c_void, json: *const c_char, b: *const CoreBitmap, n: usize) {
        // SAFETY: as above; `b` points at `n` bitmaps, each with width x height pixels.
        let seen = unsafe { &*(ctx as *const Seen) };
        let s = unsafe { CStr::from_ptr(json) }
            .to_string_lossy()
            .into_owned();
        let bitmaps = (0..n)
            .map(|i| {
                let bm = unsafe { &*b.add(i) };
                let px = (bm.width * bm.height) as usize;
                unsafe { std::slice::from_raw_parts(bm.argb, px) }.to_vec()
            })
            .collect();
        seen.cues.lock().unwrap().push((s, bitmaps));
    }

    extern "C" fn on_flush(ctx: *mut c_void) {
        // SAFETY: as above.
        let seen = unsafe { &*(ctx as *const Seen) };
        *seen.flushes.lock().unwrap() += 1;
    }

    pub fn callbacks(seen: &Arc<Seen>) -> CoreCallbacks {
        CoreCallbacks {
            context: Arc::as_ptr(seen) as *mut c_void,
            on_event: Some(on_event),
            on_cues: Some(on_cues),
            on_frame: None,
            on_video_flush: Some(on_flush),
        }
    }

    #[test]
    fn events_and_cues_reach_the_app_until_closed() {
        let seen = Arc::new(Seen::default());
        let sink = Arc::new(Sink::new(callbacks(&seen)));
        let relay = Relay(sink.clone());
        relay.event(Event::Phase(Phase::Buffering));
        relay.event(Event::Cues(vec![Cue {
            start: Us::ZERO,
            end: Us::from_secs(2),
            body: Body::Bitmap(
                Bitmap {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 1,
                    canvas_width: 1920,
                    canvas_height: 1080,
                    argb: vec![1, 2],
                }
                .into(),
            ),
        }]));
        sink.video_flush();
        // Not an event the app hears about.
        sink.frame(std::ptr::null_mut(), 0, 0);
        sink.close();
        relay.event(Event::FirstFrame);
        sink.video_flush();
        assert_eq!(
            *seen.events.lock().unwrap(),
            [(2, "{\"phase\":\"buffering\"}".to_string())]
        );
        let cues = seen.cues.lock().unwrap();
        assert_eq!(cues.len(), 1);
        assert!(cues[0].0.starts_with("[{\"bitmap\":0"));
        assert_eq!(cues[0].1, [vec![1, 2]]);
        assert_eq!(*seen.flushes.lock().unwrap(), 1);
    }

    #[test]
    fn nul_bytes_end_the_string() {
        assert_eq!(cstring("ab\0cd".into()).as_bytes(), b"ab");
    }
}
