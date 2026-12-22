//! How the apps and the web page come in: who may, what they can ask, and the answers.
//!
//! [`entrance`] has the list of every door; the files beside it answer, by subject. The work
//! itself is done in the room it belongs to (`library`, `torbox`, `saving`, …).

pub mod ask;
pub mod auth;
pub mod coming_in;
pub mod discovery;
pub mod entrance;
pub mod health;
pub mod http;
pub mod managing;
pub mod pairing;
pub mod torbox;
pub mod watching;
pub mod web_page;
