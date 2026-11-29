//! Core Player on Android: the JNI entry points behind `app.mediacore.player.NativePlayer`.
//!
//! Kotlin opens a player with a URL, the device's capabilities, a Surface and a bridge object;
//! it gets back a handle (a pointer, as a long) for every later call. Events come back through
//! the bridge on the player's own threads; Kotlin moves them to the main thread.

#[cfg(target_os = "android")]
mod audio_out;
#[cfg(target_os = "android")]
mod decoders;
#[cfg(target_os = "android")]
mod device;
pub mod json;
#[cfg(target_os = "android")]
mod mediacodec;
#[cfg(target_os = "android")]
mod ndk;

#[cfg(target_os = "android")]
mod jni_api;
