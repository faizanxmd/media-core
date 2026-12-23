//! What the server and the player both need.
//!
//! - [`media`]: what a film is made of: tracks, their codecs, and packets.
//! - [`container`]: reading film files (MKV, MP4) into those.
//! - [`codec`]: what picture and sound streams say about themselves, and changing them.
//! - [`bytes`]: where a film's bytes come from.
//! - [`protocol`]: the language the server and the player talk in.
//! - [`json`]: what the server keeps and says, and the player tells its app, as text.
//! - [`time`], [`error`]: one clock unit and one error type for all of it.
//!
//! The server and the player never use each other. What only one of them needs isn't here.

pub mod bytes;
pub mod codec;
pub mod container;
pub mod error;
pub mod json;
pub mod media;
pub mod protocol;
pub mod time;

pub use error::{Error, Result};
pub use time::Us;
