//! Scrub pictures, and where intros and credits are.
//!
//! `worker` decides which film gets its pictures next and `making` makes them; `capture`
//! takes them along while a film plays. `showing` gives the apps what there is.

pub mod capture;
mod decoding;
pub mod ffmpeg;
pub mod making;
pub mod markers;
pub mod showing;
pub mod strip;
pub mod unfinished;
pub mod worker;
