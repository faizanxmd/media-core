//! Sending films to players over the Protocol (`shared::protocol`).
//!
//! A film is opened with the same demuxers whatever it is, on this disk or at TorBox
//! (`films`), and the player gets only the packets of the tracks it plays, in order, each
//! stamped with the seek it belongs to. `connection` lets the player in and opens the film,
//! `requests` reads what it wants, `sending` sends.
//!
//! Only a small window of packets is ever in flight (`pace`): the player acknowledges what it
//! receives, and the server sends ahead of that by about the path's bandwidth-delay product,
//! so a seek never queues behind megabytes of stale packets in TCP's buffers.
//!
//! Films as parsed stay on a small shelf (`shelf::Shelf`) to fork for each new connection, so
//! opening one again reads nothing, and `Handle::warm` parses a film ahead of the player
//! asking for it. A player may ask for a track changed as it is sent (`ClientMsg::Transform`):
//! Dolby Vision 7 as 8.1 (`shared::codec::dovi`, done here packet by packet), or sound it
//! can't play decoded to PCM by an `ffmpeg` child (`audio_decode`); `transforms` does both.
//! After an exact seek the pictures nobody would see are left out (`thinning`). Sound tracks
//! in files beside a film (`Film.mc.en.stereo.m4a`) are offered as more tracks of the film and
//! merged into its stream in time order.

pub mod activity;
pub mod audio_decode;
pub(crate) mod connection;
pub mod films;
pub mod landing;
pub mod media;
pub mod pace;
pub(crate) mod requests;
pub(crate) mod sending;
pub mod shelf;
pub(crate) mod thinning;
pub(crate) mod transforms;
