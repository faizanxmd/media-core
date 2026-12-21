//! Core Player: Media Core's own video player.
//!
//! The crate is built as a pipeline of small, replaceable stages, each behind a trait:
//!
//! ```text
//!  ByteSource ──▶ Demuxer ──▶ PacketFilter* ──▶ Decoder ──▶ Output
//!  (io)           (container)  (codec)            (platform)  (platform)
//!                                   └──▶ subtitle decoders ──▶ cues for the UI
//! ```
//!
//! The engine (`engine`) owns time: one media clock, a loader that keeps the buffer full,
//! and one lane per stream that feeds a decoder and paces its output. Nothing in this crate
//! knows about Android. The platform hands in decoders and outputs through `platform`,
//! and `sim` provides fake ones so the whole engine runs and is tested on a desktop.
//!
//! Adding a container (MP4, TS, WebM) means one new `container::Format`; adding a codec means
//! one entry in `codec::options`. Nothing else changes.

pub mod codec;
pub mod container;
pub mod engine;
pub mod error;
pub mod io;
pub mod media;
pub mod platform;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
pub mod stream;
pub mod subtitle;
pub mod time;

pub use error::{Error, Result};
pub use time::Us;
