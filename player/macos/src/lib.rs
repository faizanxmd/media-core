//! Core Player on macOS: the C API behind `include/coreplayer_macos.h`, which the SwiftUI app
//! (`macos/`) links as `libcoreplayer_macos.a`.
//!
//! The app makes a player with callbacks, then opens films with a URL, the device key and its
//! language choices. Pictures are decoded by VideoToolbox and handed back as CVPixelBuffers
//! with the host time to show them at; sound plays through CoreAudio here. The Mac decodes
//! H.264, HEVC (HDR10) and Dolby Vision 8.1 (profile 7 is sent as 8.1 by core-engine, or
//! converted here); every sound format but PCM is decoded to 16-bit PCM by core-engine.
//!
//! Everything but the Apple framework calls (`mac`) is plain Rust and tested on any machine;
//! off macOS the player opens films but finds no decoder, which is how the C API is tested.

// Off macOS some of the plumbing for pictures and sound has no caller but the tests.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod annexb;
mod caps;
mod device;
mod ffi;
mod options;
mod ring;
mod sink;
mod slots;

#[cfg(target_os = "macos")]
mod mac;

pub use coreplayer::engine::json as events;
pub use ffi::*;
