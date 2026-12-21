//! Core Player on Android: the JNI entry points behind `app.mediacore.player.NativePlayer`.
//!
//! Kotlin opens a player with a URL, the device's capabilities, a Surface and a bridge object;
//! it gets back a handle (a pointer, as a long) for every later call. Events come back through
//! the bridge on the player's own threads; Kotlin moves them to the main thread.

// Off Android only the tests use these.
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

// Plain Rust, tested on any machine: what the device has, the decoders' handling of
// MediaCodec (over a fake in tests), the formats they configure, the JSON for Kotlin.
mod caps;
mod codec;
mod decoders;
mod format;
pub use coreplayer::engine::json;

// The Android side: NDK, JNI and the Java audio output.
#[cfg(target_os = "android")]
mod audio_out;
#[cfg(target_os = "android")]
mod device;
#[cfg(target_os = "android")]
mod jni_api;
#[cfg(target_os = "android")]
mod mediacodec;
#[cfg(target_os = "android")]
mod ndk;
