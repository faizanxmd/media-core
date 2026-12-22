//! Brings films over the network, for everyone at home at once.
//!
//! An offline film is a film that has fully arrived. Everything here follows from that: the
//! only question is which pieces are still missing, and which of them matters most.
//!
//! Deciding, with no network, no disk and no clock of their own:
//! - [`planner`]: the only part that decides what to fetch and what to drop, for every film.
//! - [`film_map`]: which bytes hold which second of a film.
//! - [`pieces`]: which pieces we hold.
//! - [`manners`]: how much of the home line we may use without getting in anyone's way.
//! - [`journal`]: what was decided and why, in plain words.
//!
//! Doing:
//! - [`streamer`]: runs it all; readers get their film from it as if it were on this disk.
//! - `fetcher`: the hands that bring what the Planner asks for.
//! - `film_store`: the pieces that are here, and the room there is for more.
//! - `film_file`: one film's pieces on disk.
//! - `link`, `http`: where a film is on the network, and asking for a part of it.
//! - [`router`]: asks the home's router how much the others use.

mod fetcher;
mod film_file;
pub mod film_map;
mod film_store;
mod http;
pub mod journal;
mod link;
pub mod manners;
pub mod pieces;
pub mod planner;
pub mod router;
pub mod streamer;
mod web_link;

pub use film_file::{free_space, probe_punch_hole, CacheKey, ChunkState, ChunkTier, SparseFile};
pub use film_map::{rough_first, KeyPicture};
pub use http::Url;
pub use router::Router;
pub use streamer::{Coverage, FilmReader, OpenFilm, Streamer, StreamerConfig};
pub use web_link::open;
