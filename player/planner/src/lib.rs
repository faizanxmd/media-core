//! What to download next, and why.
//!
//! An offline film is a film that has fully arrived. Everything here follows from that: the
//! only question is which pieces are still missing, and which of them matters most.
//!
//! - [`film_map`]: which bytes hold which second of a film.
//! - [`pieces`]: which pieces we hold.
//! - [`planner`]: the only part that decides, for every film open in the house at once.
//! - [`manners`]: how much of the home line we may use without getting in anyone's way.
//! - [`journal`]: what was decided and why, in plain words.
//!
//! Nothing here has a network, a disk or a clock: `coreplayer::io::house` has those.

pub mod film_map;
pub mod journal;
pub mod manners;
pub mod pieces;
pub mod planner;
