//! The C API (`include/coreplayer_macos.h`). Every entry point checks its pointers, catches
//! panics (none crosses into Swift), and treats a null handle as "nothing to do".

use crate::device::Device;
use crate::options::{self, Spec};
use crate::sink::{CoreCallbacks, Relay, Sink};
use playback::player::{HeadStart, Phase, Player, SeekMode};
use playback::telling;
use shared::Us;
use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, MutexGuard};

pub use crate::sink::CoreBitmap;

/// `CorePlayer`: the app's callbacks and the film open, if any.
pub struct CorePlayer {
    sink: Arc<Sink>,
    player: Mutex<Option<Player>>,
}

impl CorePlayer {
    fn lock(&self) -> MutexGuard<'_, Option<Player>> {
        self.player.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// `CoreHeadStart`: a film being made ready, and the headers to open it again with.
pub struct CoreHeadStart {
    head_start: HeadStart,
    headers: Vec<(String, String)>,
}

#[repr(C)]
pub struct CoreOpenOptions {
    pub url: *const c_char,
    pub authorization: *const c_char,
    pub headers: *const *const c_char,
    pub header_count: usize,
    pub start_us: i64,
    pub audio_languages: *const c_char,
    pub subtitle_languages: *const c_char,
    pub subtitles_on: bool,
    pub default_subtitles: bool,
    pub sdh: bool,
    pub sidecars: *const *const c_char,
    pub sidecar_count: usize,
    pub refresh_hz: f64,
    pub max_channels: u32,
    pub memory_bytes: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CoreSnapshot {
    pub phase: i32,
    pub playing: bool,
    pub scrubbing: bool,
    pub position_us: i64,
    pub duration_us: i64,
    pub buffered_us: i64,
    pub frames_shown: u64,
    pub frames_dropped: u64,
}

/// A borrowed C string as Rust's, "" for null or bad UTF-8.
///
/// # Safety
/// `p` is null or a NUL-terminated string valid for the call.
unsafe fn text(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the caller's promise.
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .unwrap_or("")
        .to_string()
}

/// # Safety
/// `p` is null or points at `n` pointers, each null or a NUL-terminated string.
unsafe fn texts(p: *const *const c_char, n: usize) -> Vec<String> {
    if p.is_null() || n == 0 {
        return Vec::new();
    }
    // SAFETY: the caller's promise.
    let ptrs = unsafe { std::slice::from_raw_parts(p, n.min(4096)) };
    ptrs.iter()
        .map(|&s| unsafe { text(s) })
        .filter(|s| !s.is_empty())
        .collect()
}

/// The options as Rust's, or None without a URL.
///
/// # Safety
/// `o` is null or a valid `CoreOpenOptions` whose pointers keep the header's promises.
unsafe fn spec(o: *const CoreOpenOptions) -> Option<Spec> {
    // SAFETY: the caller's promise.
    let o = unsafe { o.as_ref() }?;
    let url = unsafe { text(o.url) };
    if url.is_empty() {
        return None;
    }
    let mut headers = Vec::new();
    let auth = unsafe { text(o.authorization) };
    if let Some(h) = options::header(&format!("Authorization: {auth}")) {
        if !auth.trim().is_empty() {
            headers.push(h);
        }
    }
    headers.extend(
        unsafe { texts(o.headers, o.header_count) }
            .iter()
            .filter_map(|l| options::header(l)),
    );
    Some(Spec {
        url,
        headers,
        start_us: o.start_us,
        audio_languages: unsafe { text(o.audio_languages) },
        subtitle_languages: unsafe { text(o.subtitle_languages) },
        subtitles_on: o.subtitles_on,
        default_subtitles: o.default_subtitles,
        sdh: o.sdh,
        sidecars: unsafe { texts(o.sidecars, o.sidecar_count) },
        refresh_hz: o.refresh_hz,
        max_channels: o.max_channels,
        memory_bytes: o.memory_bytes,
    })
}

/// Runs `f` on the player behind `p`, if there is one and a film is open.
fn with(p: *const CorePlayer, f: impl FnOnce(&Player)) {
    // SAFETY: `p` is null or a pointer from `core_player_create`, valid until destroy.
    let Some(cp) = (unsafe { p.as_ref() }) else {
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(player) = cp.lock().as_ref() {
            f(player);
        }
    }));
}

fn seek_mode(exact: bool) -> SeekMode {
    if exact {
        SeekMode::Exact
    } else {
        SeekMode::Keyframe
    }
}

#[no_mangle]
pub extern "C" fn core_version() -> *const c_char {
    static V: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");
    V.as_ptr().cast()
}

#[no_mangle]
pub extern "C" fn core_player_create(callbacks: CoreCallbacks) -> *mut CorePlayer {
    if callbacks.on_event.is_none() {
        return std::ptr::null_mut();
    }
    Box::into_raw(Box::new(CorePlayer {
        sink: Arc::new(Sink::new(callbacks)),
        player: Mutex::new(None),
    }))
}

/// # Safety
/// `p` is null or from `core_player_create` and not destroyed; `o` as in the header.
#[no_mangle]
pub unsafe extern "C" fn core_player_open(p: *mut CorePlayer, o: *const CoreOpenOptions) -> bool {
    // SAFETY: the caller's promises.
    let (Some(cp), Some(spec)) = (unsafe { p.as_ref() }, unsafe { spec(o) }) else {
        return false;
    };
    catch_unwind(AssertUnwindSafe(|| {
        let mut slot = cp.lock();
        // The film before lets go of its decoders first.
        drop(slot.take());
        let device = Arc::new(Device {
            caps: spec.caps(),
            sink: Some(cp.sink.clone()),
        });
        let relay = Arc::new(Relay(cp.sink.clone()));
        *slot = Some(Player::open(&spec.url, device, relay, spec.options()));
    }))
    .is_ok()
}

/// # Safety
/// `p` as for `core_player_open`; `warm` is null or from `core_head_start_begin`, handed over
/// exactly once.
#[no_mangle]
pub unsafe extern "C" fn core_player_open_prepared(
    p: *mut CorePlayer,
    warm: *mut CoreHeadStart,
    o: *const CoreOpenOptions,
) -> bool {
    if warm.is_null() {
        return false;
    }
    // SAFETY: from Box::into_raw in `core_head_start_begin`, handed back once.
    let warm = unsafe { Box::from_raw(warm) };
    let (Some(cp), Some(spec)) = (unsafe { p.as_ref() }, unsafe { spec(o) }) else {
        let _ = catch_unwind(AssertUnwindSafe(move || drop(warm)));
        return false;
    };
    catch_unwind(AssertUnwindSafe(move || {
        let mut slot = cp.lock();
        drop(slot.take());
        let device = Arc::new(Device {
            caps: spec.caps(),
            sink: Some(cp.sink.clone()),
        });
        let relay = Arc::new(Relay(cp.sink.clone()));
        let mut opts = spec.options();
        opts.http.headers = warm.headers;
        *slot = Some(Player::open_prepared(warm.head_start, device, relay, opts));
    }))
    .is_ok()
}

/// # Safety
/// `p` is null or from `core_player_create` and not destroyed.
#[no_mangle]
pub unsafe extern "C" fn core_player_stop(p: *mut CorePlayer) {
    // SAFETY: the caller's promise.
    if let Some(cp) = unsafe { p.as_ref() } {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(cp.lock().take())));
    }
}

/// # Safety
/// `p` is null or from `core_player_create`, destroyed once, not from a callback.
#[no_mangle]
pub unsafe extern "C" fn core_player_destroy(p: *mut CorePlayer) {
    if p.is_null() {
        return;
    }
    // SAFETY: from Box::into_raw in `core_player_create`; the app destroys it once.
    let cp = unsafe { Box::from_raw(p) };
    let _ = catch_unwind(AssertUnwindSafe(move || {
        drop(cp.lock().take());
        // A thread still finishing a network read can't call into the app any more.
        cp.sink.close();
    }));
}

#[no_mangle]
pub extern "C" fn core_player_play(p: *mut CorePlayer) {
    with(p, |pl| pl.play());
}

#[no_mangle]
pub extern "C" fn core_player_pause(p: *mut CorePlayer) {
    with(p, |pl| pl.pause());
}

#[no_mangle]
pub extern "C" fn core_player_seek(p: *mut CorePlayer, us: i64, exact: bool) {
    with(p, |pl| pl.seek(Us(us.max(0)), seek_mode(exact)));
}

#[no_mangle]
pub extern "C" fn core_player_skip(p: *mut CorePlayer, delta_us: i64) {
    with(p, |pl| pl.skip(Us(delta_us)));
}

#[no_mangle]
pub extern "C" fn core_player_scrub_to(p: *mut CorePlayer, us: i64) {
    with(p, |pl| pl.scrub(Us(us.max(0))));
}

#[no_mangle]
pub extern "C" fn core_player_commit_scrub(p: *mut CorePlayer, us: i64, exact: bool) {
    with(p, |pl| pl.commit_scrub(Us(us.max(0)), seek_mode(exact)));
}

#[no_mangle]
pub extern "C" fn core_player_select_audio(p: *mut CorePlayer, id: i32) {
    if id >= 0 {
        with(p, |pl| pl.select_audio(id as u32));
    }
}

#[no_mangle]
pub extern "C" fn core_player_select_subtitle(p: *mut CorePlayer, id: i32) {
    with(p, |pl| pl.select_subtitle((id >= 0).then_some(id as u32)));
}

#[no_mangle]
pub extern "C" fn core_player_set_volume(p: *mut CorePlayer, volume: f32) {
    let v = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        1.0
    };
    with(p, |pl| pl.set_volume(v));
}

/// # Safety
/// `p` as for `core_player_stop`; `out` is null or points at a `CoreSnapshot`.
#[no_mangle]
pub unsafe extern "C" fn core_player_snapshot(
    p: *const CorePlayer,
    out: *mut CoreSnapshot,
) -> bool {
    if out.is_null() {
        return false;
    }
    let mut snap = None;
    with(p, |pl| snap = Some(pl.snapshot()));
    let Some(s) = snap else { return false };
    let v = CoreSnapshot {
        phase: phase_code(s.phase),
        playing: s.playing,
        scrubbing: s.scrubbing,
        position_us: s.position.0,
        duration_us: s.duration.map_or(-1, |d| d.0),
        buffered_us: s.buffered.0,
        frames_shown: s.stats.frames_shown,
        frames_dropped: s.stats.frames_dropped,
    };
    // SAFETY: checked non-null; the caller's promise that it is a CoreSnapshot.
    unsafe { out.write(v) };
    true
}

#[no_mangle]
pub extern "C" fn core_player_stats(p: *const CorePlayer) -> *mut c_char {
    let mut json = None;
    with(p, |pl| json = Some(telling::stats(&pl.snapshot())));
    json.and_then(|j| CString::new(j).ok())
        .map_or(std::ptr::null_mut(), CString::into_raw)
}

/// This attempt's diagnostics as JSON; free with `core_string_free`. `mark_closed`: the app
/// is about to close the player, so the report says how the attempt ended.
#[no_mangle]
pub extern "C" fn core_player_diagnostics(p: *const CorePlayer, mark_closed: bool) -> *mut c_char {
    let mut json = None;
    with(p, |pl| {
        if mark_closed {
            pl.mark_closed();
        }
        json = Some(pl.report());
    });
    json.and_then(|j| CString::new(j).ok())
        .map_or(std::ptr::null_mut(), CString::into_raw)
}

/// # Safety
/// `o` as in the header.
#[no_mangle]
pub unsafe extern "C" fn core_head_start_begin(o: *const CoreOpenOptions) -> *mut CoreHeadStart {
    // SAFETY: the caller's promise.
    let Some(spec) = (unsafe { spec(o) }) else {
        return std::ptr::null_mut();
    };
    catch_unwind(AssertUnwindSafe(|| {
        // Track choice only: no picture, no sound.
        let device = Arc::new(Device {
            caps: spec.caps(),
            sink: None,
        });
        let opts = spec.options();
        let headers = opts.http.headers.clone();
        let head_start = HeadStart::begin(&spec.url, device, opts);
        Box::into_raw(Box::new(CoreHeadStart {
            head_start,
            headers,
        }))
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// `w` is null or from `core_head_start_begin`, not yet handed back.
#[no_mangle]
pub unsafe extern "C" fn core_head_start_cancel(w: *mut CoreHeadStart) {
    if w.is_null() {
        return;
    }
    // SAFETY: from Box::into_raw in `core_head_start_begin`, handed back once.
    let b = unsafe { Box::from_raw(w) };
    let _ = catch_unwind(AssertUnwindSafe(move || drop(b)));
}

/// # Safety
/// `s` is null or a string this library returned, freed once.
#[no_mangle]
pub unsafe extern "C" fn core_string_free(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: from CString::into_raw here.
        drop(unsafe { CString::from_raw(s) });
    }
}

/// `CORE_PHASE_*`.
fn phase_code(p: Option<Phase>) -> i32 {
    match p {
        Some(Phase::Opening) | None => 0,
        Some(Phase::Buffering) => 1,
        Some(Phase::Ready) => 2,
        Some(Phase::Ended) => 3,
        Some(Phase::Failed) => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::tests::{callbacks, Seen};
    use std::time::{Duration, Instant};

    fn cstr(s: &str) -> CString {
        CString::new(s).unwrap()
    }

    /// Waits up to 10 s for `f` to hold.
    fn eventually(f: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn opts(url: &CString, langs: &CString) -> CoreOpenOptions {
        CoreOpenOptions {
            url: url.as_ptr(),
            authorization: std::ptr::null(),
            headers: std::ptr::null(),
            header_count: 0,
            start_us: 0,
            audio_languages: langs.as_ptr(),
            subtitle_languages: std::ptr::null(),
            subtitles_on: false,
            default_subtitles: true,
            sdh: false,
            sidecars: std::ptr::null(),
            sidecar_count: 0,
            refresh_hz: 60.0,
            max_channels: 0,
            memory_bytes: 0,
        }
    }

    #[test]
    fn version_is_a_c_string() {
        // SAFETY: a static NUL-terminated string.
        let v = unsafe { CStr::from_ptr(core_version()) };
        assert_eq!(v.to_str().unwrap(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn null_handles_and_options_do_nothing() {
        let null = std::ptr::null_mut();
        core_player_play(null);
        core_player_seek(null, 5, true);
        core_player_select_subtitle(null, -1);
        assert!(core_player_stats(null).is_null());
        let mut snap = CoreSnapshot::default();
        // SAFETY: null handles and a valid out pointer.
        unsafe {
            assert!(!core_player_snapshot(null, &mut snap));
            assert!(!core_player_open(null, std::ptr::null()));
            assert!(core_head_start_begin(std::ptr::null()).is_null());
            core_head_start_cancel(std::ptr::null_mut());
            core_player_stop(null);
            core_player_destroy(null);
            core_string_free(std::ptr::null_mut());
        }
        let no_events = CoreCallbacks {
            on_event: None,
            ..callbacks(&Arc::new(Seen::default()))
        };
        assert!(core_player_create(no_events).is_null());
    }

    #[test]
    fn a_missing_film_fails_through_the_callbacks() {
        let dir = std::env::temp_dir().join(format!("coreplayer-macos-{}", std::process::id()));
        let url = cstr(&dir.join("missing.mkv").to_string_lossy());
        let langs = cstr("en");
        let seen = Arc::new(Seen::default());
        let p = core_player_create(callbacks(&seen));
        assert!(!p.is_null());
        let o = opts(&url, &langs);
        // SAFETY: a live player and options whose strings outlive the call.
        assert!(unsafe { core_player_open(p, &o) });
        core_player_play(p);
        let failed = || {
            seen.events
                .lock()
                .unwrap()
                .iter()
                .any(|(k, j)| *k == 2 && j.contains("failed"))
        };
        assert!(eventually(failed), "events: {:?}", seen.events.lock());
        let mut snap = CoreSnapshot::default();
        // SAFETY: as above.
        unsafe {
            assert!(core_player_snapshot(p, &mut snap));
            assert_eq!(snap.phase, 4);
            let stats = core_player_stats(p);
            assert!(!stats.is_null());
            assert!(CStr::from_ptr(stats).to_str().unwrap().starts_with('{'));
            core_string_free(stats);
            core_player_stop(p);
            assert!(!core_player_snapshot(p, &mut snap));
            core_player_destroy(p);
        }
    }

    #[test]
    fn a_head_start_is_handed_over_once() {
        let url = cstr("core://127.0.0.1:9/nothing-listens-here");
        let langs = cstr("");
        let o = opts(&url, &langs);
        let seen = Arc::new(Seen::default());
        let p = core_player_create(callbacks(&seen));
        // SAFETY: valid options; the head start is handed to the player once.
        unsafe {
            let w = core_head_start_begin(&o);
            assert!(!w.is_null());
            core_head_start_cancel(w);
            let w = core_head_start_begin(&o);
            assert!(core_player_open_prepared(p, w, &o));
            assert!(!core_player_open_prepared(p, std::ptr::null_mut(), &o));
            core_player_destroy(p);
        }
    }

    #[test]
    fn the_device_key_becomes_a_header() {
        let url = cstr("core://10.0.0.2:8791/abc");
        let langs = cstr("en");
        let auth = cstr("Bearer mc_test");
        let extra = [cstr("X-Client: macos"), cstr("broken")];
        let ptrs: Vec<*const c_char> = extra.iter().map(|c| c.as_ptr()).collect();
        let mut o = opts(&url, &langs);
        o.authorization = auth.as_ptr();
        o.headers = ptrs.as_ptr();
        o.header_count = ptrs.len();
        // SAFETY: valid options.
        let s = unsafe { spec(&o) }.unwrap();
        assert_eq!(
            s.headers,
            [
                ("Authorization".to_string(), "Bearer mc_test".to_string()),
                ("X-Client".to_string(), "macos".to_string())
            ]
        );
        o.url = std::ptr::null();
        // SAFETY: valid options without a URL.
        assert!(unsafe { spec(&o) }.is_none());
    }
}
