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
//! The player (`player`) owns time: one media clock, a loader that keeps the buffer full,
//! and one lane per stream that feeds a decoder and paces its output. Nothing in this crate
//! knows about Android. The platform hands in decoders and outputs through `platform`,
//! and `sim` provides fake ones so the whole player runs and is tested on a desktop.
//!
//! Adding a container (MP4, TS, WebM) means one new `container::Format`; adding a codec means
//! one entry in `codec::options`. Nothing else changes.

pub mod platform;
pub mod player;
pub mod raw_pcm;
pub mod sim;
pub mod source;
pub mod subtitles;
pub mod telling;
