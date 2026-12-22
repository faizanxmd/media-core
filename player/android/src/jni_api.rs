//! `app.mediacore.player.NativePlayer`'s native methods.

use crate::caps::Caps;
use crate::device::{Device, Window};
use crate::ndk;
use jni::objects::{GlobalRef, JClass, JObject, JObjectArray, JString, JValue};
use jni::sys::{jboolean, jfloat, jint, jlong, jlongArray, jstring};
use jni::{JNIEnv, JavaVM};
use playback::player::{Event, HeadStart, Listener, Options, Phase, Player, Prefs, SeekMode};
use playback::subtitles::{Body, Sidecar};
use playback::telling;
use shared::Us;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

struct Handle {
    player: Player,
    device: Arc<Device>,
}

/// Events to Kotlin's `Bridge.onEvent` / `Bridge.onCues`, from any player thread.
struct Bridge {
    vm: Arc<JavaVM>,
    obj: GlobalRef,
}

impl Listener for Bridge {
    fn event(&self, e: Event) {
        let Ok(mut env) = self.vm.attach_current_thread_permanently() else {
            return;
        };
        // These threads stay attached for good, so a local reference made here would live as
        // long as the player: every one is made inside a frame that frees them on the way out.
        let r = env.with_local_frame(8, |env| match &e {
            Event::Cues(cues) => {
                let text = env.new_string(telling::cues(cues))?;
                let bitmaps: Vec<_> = cues
                    .iter()
                    .filter_map(|c| match &c.body {
                        Body::Bitmap(b) => Some(b.clone()),
                        _ => None,
                    })
                    .collect();
                let arr = if bitmaps.is_empty() {
                    JObjectArray::from(JObject::null())
                } else {
                    let int_arr = env.find_class("[I")?;
                    let arr =
                        env.new_object_array(bitmaps.len() as i32, int_arr, JObject::null())?;
                    for (i, b) in bitmaps.iter().enumerate() {
                        let px = env.new_int_array(b.argb.len() as i32)?;
                        // ARGB in u32 maps 1:1 onto Java ints.
                        let ints: &[i32] = bytemuck_u32_to_i32(&b.argb);
                        env.set_int_array_region(&px, 0, ints)?;
                        env.set_object_array_element(&arr, i as i32, &px)?;
                        env.delete_local_ref(px)?;
                    }
                    arr
                };
                env.call_method(
                    self.obj.as_obj(),
                    "onCues",
                    "(Ljava/lang/String;[[I)V",
                    &[JValue::Object(&text), JValue::Object(&arr)],
                )?;
                Ok::<(), jni::errors::Error>(())
            }
            other => match telling::event(other) {
                Some((kind, body)) => {
                    ndk::log(ndk::LOG_INFO, &format!("event {kind} {body}"));
                    let s = env.new_string(body)?;
                    env.call_method(
                        self.obj.as_obj(),
                        "onEvent",
                        "(ILjava/lang/String;)V",
                        &[JValue::Int(kind), JValue::Object(&s)],
                    )?;
                    Ok(())
                }
                None => Ok(()),
            },
        });
        if r.is_err() || env.exception_check().unwrap_or(false) {
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
    }
}

fn bytemuck_u32_to_i32(v: &[u32]) -> &[i32] {
    // SAFETY: u32 and i32 have the same size and alignment; every bit pattern is valid for both.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), v.len()) }
}

fn strings(env: &mut JNIEnv, arr: &JObjectArray) -> Vec<String> {
    if arr.is_null() {
        return Vec::new();
    }
    let n = env.get_array_length(arr).unwrap_or(0);
    (0..n)
        .filter_map(|i| {
            let o = env.get_object_array_element(arr, i).ok()?;
            let s = JString::from(o);
            env.get_string(&s).ok().map(|s| s.into())
        })
        .collect()
}

fn prefs(lines: &[String]) -> Prefs {
    let mut p = Prefs::default();
    for l in lines {
        let Some((k, v)) = l.split_once('=') else {
            continue;
        };
        let list = || {
            v.split(',')
                .filter(|x| !x.is_empty())
                .map(String::from)
                .collect::<Vec<_>>()
        };
        match k {
            "audio" => p.audio_languages = list(),
            "subs" => p.subtitle_languages = list(),
            "subson" => p.subtitles_on = v == "1",
            "subsdef" => p.default_subtitles = v == "1",
            "pass" => p.passthrough = v != "0",
            "sdh" => p.sdh = v == "1",
            _ => {}
        }
    }
    p
}

/// "uri|mime|language|label|forced|sdh" → a sidecar subtitle (forced and sdh are 0 or 1).
/// `uri|mime|language|name|forced|sdh`. Split from the right: only the address may hold a '|'.
fn sidecar(line: &str) -> Option<Sidecar> {
    let mut f: Vec<&str> = line.rsplitn(6, '|').collect();
    if f.len() != 6 {
        return None;
    }
    f.reverse();
    Some(Sidecar {
        uri: f[0].to_string(),
        codec: Sidecar::codec_for(f[1])?,
        language: f[2].to_string(),
        name: f[3].to_string(),
        forced: f[4] == "1",
        hearing_impaired: f[5] == "1",
    })
}

fn handle<'a>(h: jlong) -> Option<&'a Handle> {
    // SAFETY: h is 0 or a pointer from Box::into_raw in `open`, valid until `close`.
    unsafe { (h as *const Handle).as_ref() }
}

/// What `open`, `headStart` and `openPrepared` share: the options from Kotlin's arrays.
fn options(
    env: &mut JNIEnv,
    headers: &JObjectArray,
    caps: Caps,
    start_us: jlong,
    prefs_arr: &JObjectArray,
    sidecar_arr: &JObjectArray,
) -> (Options, Caps) {
    let hdr = strings(env, headers);
    let ram = caps.ram;
    let prefs = prefs(&strings(env, prefs_arr));
    let sidecars = strings(env, sidecar_arr)
        .iter()
        .filter_map(|l| sidecar(l))
        .collect();
    let mut opts = Options {
        prefs,
        sidecars,
        start_at: Us(start_us.max(0)),
        ..Default::default()
    };
    if let Some(r) = ram {
        opts.fit_memory(r);
    }
    for h in hdr {
        if let Some((k, v)) = h.split_once(':') {
            opts.http
                .headers
                .push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    (opts, caps)
}

/// The device a player draws to: `surface` (may be null) and the Kotlin `bridge`.
fn device(
    env: &mut JNIEnv,
    caps: Caps,
    surface: &JObject,
    bridge: &JObject,
) -> Option<(Arc<Device>, Arc<dyn Listener>)> {
    let vm = Arc::new(env.get_java_vm().ok()?);
    let bridge = env.new_global_ref(bridge).ok()?;
    let window = if surface.is_null() {
        Window(std::ptr::null_mut())
    } else {
        // SAFETY: env and surface are live JNI references for this call.
        Window(unsafe {
            ndk::ANativeWindow_fromSurface(env.get_raw().cast(), surface.as_raw().cast())
        })
    };
    let device = Arc::new(Device::new(caps, vm.clone(), Some(bridge.clone()), window));
    let listener: Arc<dyn Listener> = Arc::new(Bridge { vm, obj: bridge });
    Some((device, listener))
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_open<'l>(
    mut env: JNIEnv<'l>,
    _cls: JClass<'l>,
    uri: JString<'l>,
    headers: JObjectArray<'l>,
    surface: JObject<'l>,
    caps: JObjectArray<'l>,
    bridge: JObject<'l>,
    start_us: jlong,
    prefs_arr: JObjectArray<'l>,
    sidecar_arr: JObjectArray<'l>,
) -> jlong {
    let r = catch_unwind(AssertUnwindSafe(|| -> Option<jlong> {
        let uri: String = env.get_string(&uri).ok()?.into();
        let caps = Caps::parse(&strings(&mut env, &caps));
        let (opts, caps) = options(&mut env, &headers, caps, start_us, &prefs_arr, &sidecar_arr);
        let (device, listener) = device(&mut env, caps, &surface, &bridge)?;
        ndk::log(ndk::LOG_INFO, &format!("open at {}", Us(start_us)));
        let player = Player::open(&uri, device.clone(), listener, opts);
        Some(Box::into_raw(Box::new(Handle { player, device })) as jlong)
    }));
    match r {
        Ok(Some(h)) => h,
        _ => 0,
    }
}

/// A head start in flight, until `headStartClose` or `openPrepared` takes it.
struct Warm {
    head_start: HeadStart,
    /// Its request headers, for the player if it has to open the film afresh.
    headers: Vec<(String, String)>,
}

/// Starts making `uri` ready to play from `start_us`, with no Surface and no decoders. Returns a
/// handle for `openPrepared` or `headStartClose` (exactly one of them), or 0 if it couldn't start.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_headStart<'l>(
    mut env: JNIEnv<'l>,
    _cls: JClass<'l>,
    uri: JString<'l>,
    headers: JObjectArray<'l>,
    caps: JObjectArray<'l>,
    start_us: jlong,
    prefs_arr: JObjectArray<'l>,
    sidecar_arr: JObjectArray<'l>,
) -> jlong {
    let r = catch_unwind(AssertUnwindSafe(|| -> Option<jlong> {
        let uri: String = env.get_string(&uri).ok()?.into();
        let caps = Caps::parse(&strings(&mut env, &caps));
        let (opts, caps) = options(&mut env, &headers, caps, start_us, &prefs_arr, &sidecar_arr);
        let vm = Arc::new(env.get_java_vm().ok()?);
        // Track choice only: no screen, no sound.
        let device = Arc::new(Device::new(caps, vm, None, Window(std::ptr::null_mut())));
        ndk::log(ndk::LOG_INFO, &format!("prewarm at {}", Us(start_us)));
        let headers = opts.http.headers.clone();
        let head_start = HeadStart::begin(&uri, device, opts);
        Some(Box::into_raw(Box::new(Warm {
            head_start,
            headers,
        })) as jlong)
    }));
    match r {
        Ok(Some(h)) => h,
        _ => 0,
    }
}

/// Lets a head start go: its connection and thread stop at once.
#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_headStartClose(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
) {
    if h == 0 {
        return;
    }
    // SAFETY: h came from Box::into_raw in `headStart`; Kotlin hands it back exactly once.
    let b = unsafe { Box::from_raw(h as *mut Warm) };
    let _ = catch_unwind(AssertUnwindSafe(move || drop(b)));
}

/// Plays the session the head start `warm` made ready, consuming it (even when this returns 0).
/// The other arguments are `open`'s; pass the same start and prefs the head start had.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_openPrepared<'l>(
    mut env: JNIEnv<'l>,
    _cls: JClass<'l>,
    warm: jlong,
    surface: JObject<'l>,
    caps: JObjectArray<'l>,
    bridge: JObject<'l>,
    start_us: jlong,
    prefs_arr: JObjectArray<'l>,
    sidecar_arr: JObjectArray<'l>,
) -> jlong {
    if warm == 0 {
        return 0;
    }
    // SAFETY: warm came from Box::into_raw in `headStart`; Kotlin hands it back exactly once.
    let warm = unsafe { Box::from_raw(warm as *mut Warm) };
    let r = catch_unwind(AssertUnwindSafe(move || -> Option<jlong> {
        let caps = Caps::parse(&strings(&mut env, &caps));
        let none = JObjectArray::from(JObject::null());
        let (mut opts, caps) = options(&mut env, &none, caps, start_us, &prefs_arr, &sidecar_arr);
        opts.http.headers = warm.headers;
        let (device, listener) = device(&mut env, caps, &surface, &bridge)?;
        ndk::log(ndk::LOG_INFO, &format!("open prepared at {}", Us(start_us)));
        let player = Player::open_prepared(warm.head_start, device.clone(), listener, opts);
        Some(Box::into_raw(Box::new(Handle { player, device })) as jlong)
    }));
    match r {
        Ok(Some(h)) => h,
        _ => 0,
    }
}

fn with(h: jlong, f: impl FnOnce(&Player)) {
    if let Some(h) = handle(h) {
        let _ = catch_unwind(AssertUnwindSafe(|| f(&h.player)));
    }
}

#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_play(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
) {
    with(h, |p| p.play());
}

#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_pause(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
) {
    with(h, |p| p.pause());
}

#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_seek(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
    us: jlong,
    exact: jboolean,
) {
    with(h, |p| {
        p.seek(
            Us(us),
            if exact != 0 {
                SeekMode::Exact
            } else {
                SeekMode::Keyframe
            },
        )
    });
}

/// Skips `delta_us` (±) from where the film is: onto a keyframe near the target when there is
/// one, else exactly (`Player::skip`).
#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_skip(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
    delta_us: jlong,
) {
    with(h, |p| p.skip(Us(delta_us)));
}

/// Shows the keyframe at or before `us` while the viewer drags; end with `commitScrub`.
#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_scrub(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
    us: jlong,
) {
    with(h, |p| p.scrub(Us(us.max(0))));
}

/// Where a drag shown with thumbnails rests: a hint for the source, which moves nothing.
#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_scrubHint(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
    us: jlong,
) {
    with(h, |p| p.scrub_hint(Us(us.max(0))));
}

/// Ends a drag at `us`, at the keyframe before it or (`exact`) the very frame.
#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_commitScrub(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
    us: jlong,
    exact: jboolean,
) {
    with(h, |p| {
        p.commit_scrub(
            Us(us.max(0)),
            if exact != 0 {
                SeekMode::Exact
            } else {
                SeekMode::Keyframe
            },
        )
    });
}

#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_selectAudio(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
    id: jint,
) {
    with(h, |p| p.select_audio(id.max(0) as u32));
}

#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_selectSubtitle(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
    id: jint,
) {
    with(h, |p| {
        p.select_subtitle(if id < 0 { None } else { Some(id as u32) })
    });
}

#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_setVolume(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
    v: jfloat,
) {
    with(h, |p| p.set_volume(v));
}

#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_nativeSetVsync(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
    period_ns: jlong,
    phase_ns: jlong,
) {
    if let Some(hd) = handle(h) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            hd.device.set_vsync(period_ns, phase_ns);
        }));
    }
}

/// Fills `out` with: phase, playing, position µs, duration µs (-1 unknown), buffered µs,
/// frames shown, frames dropped.
#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_snapshot(
    env: JNIEnv,
    _c: JClass,
    h: jlong,
    out: jlongArray,
) {
    let Some(hd) = handle(h) else { return };
    let Ok(s) = catch_unwind(AssertUnwindSafe(|| hd.player.snapshot())) else {
        return;
    };
    let phase = match s.phase {
        Some(Phase::Opening) | None => 0,
        Some(Phase::Buffering) => 1,
        Some(Phase::Ready) => 2,
        Some(Phase::Ended) => 3,
        Some(Phase::Failed) => 4,
    };
    let v = [
        phase,
        s.playing as i64,
        s.position.0,
        s.duration.map_or(-1, |d| d.0),
        s.buffered.0,
        s.stats.frames_shown as i64,
        s.stats.frames_dropped as i64,
    ];
    // SAFETY: `out` is a live long[] passed by Kotlin for this call.
    let arr = unsafe { jni::objects::JLongArray::from_raw(out) };
    let n = env.get_array_length(&arr).unwrap_or(0).min(v.len() as i32) as usize;
    let _ = env.set_long_array_region(&arr, 0, &v[..n]);
}

#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_stats(
    env: JNIEnv,
    _c: JClass,
    h: jlong,
) -> jstring {
    let s = handle(h).and_then(|hd| {
        catch_unwind(AssertUnwindSafe(|| telling::stats(&hd.player.snapshot()))).ok()
    });
    env.new_string(s.unwrap_or_else(|| "{}".into()))
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// This attempt's diagnostics as JSON (`playback::player::report`); `markClosed` first for
/// the last report before `close`.
#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_diagnostics(
    env: JNIEnv,
    _c: JClass,
    h: jlong,
    mark_closed: jboolean,
) -> jstring {
    let s = handle(h).and_then(|hd| {
        catch_unwind(AssertUnwindSafe(|| {
            if mark_closed != 0 {
                hd.player.mark_closed();
            }
            hd.player.report()
        }))
        .ok()
    });
    env.new_string(s.unwrap_or_else(|| "{}".into()))
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// Records a UI diagnostic transition (`ui_spinner`, `ui_warning`, `ui_freeze`, `ui_telemetry`).
#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_uiEvent<'l>(
    mut env: JNIEnv<'l>,
    _c: JClass<'l>,
    h: jlong,
    kind: JString<'l>,
    detail: JString<'l>,
) {
    let Some(hd) = handle(h) else { return };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Ok(kind) = env.get_string(&kind) else {
            return;
        };
        let Ok(detail) = env.get_string(&detail) else {
            return;
        };
        let kind: String = kind.into();
        let detail: String = detail.into();
        hd.player.on_screen(&kind, &detail);
    }));
}

#[no_mangle]
pub extern "system" fn Java_app_mediacore_player_NativePlayer_close(
    _e: JNIEnv,
    _c: JClass,
    h: jlong,
) {
    if h == 0 {
        return;
    }
    // SAFETY: h came from Box::into_raw in `open`; Kotlin calls close exactly once.
    let b = unsafe { Box::from_raw(h as *mut Handle) };
    let _ = catch_unwind(AssertUnwindSafe(move || drop(b)));
}
