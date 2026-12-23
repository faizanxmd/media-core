//! Films from TorBox that stay on this server, and films that go from it.
//!
//! `jobs` is the list of what is being saved. It asks `keeping` how each film's arriving
//! goes, and `placing` where the film belongs once it's here. `deleting` takes films off
//! the disk again.

pub mod deleting;
pub mod jobs;
pub mod keeping;
mod placing;

#[cfg(test)]
mod tests;
