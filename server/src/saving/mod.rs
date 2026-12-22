//! Films from TorBox that stay on this server, and films that go from it.
//!
//! `jobs` is the list of what is being saved. It asks `keeping` how each film's arriving
//! goes, and `placing` where the film belongs once it's here. `deleting` takes films off
//! the disk again.

pub mod deleting;
pub mod jobs;
pub mod keeping;
mod placing;

/// Why something wasn't done: the HTTP status and the words.
pub type Refused = (u16, String);

fn no<T>(status: u16, why: impl Into<String>) -> Result<T, Refused> {
    Err((status, why.into()))
}

fn broken(e: impl std::fmt::Display) -> Refused {
    (500, e.to_string())
}

#[cfg(test)]
mod tests;
