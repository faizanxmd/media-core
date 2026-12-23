//! Saying no to somebody who asked for something. What it is called in HTTP is for the doors
//! to say (`doors::ask`).

/// What kind of no it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// What was asked makes no sense.
    Senseless,
    /// It isn't to be touched, whoever asks.
    Protected,
    /// There is no such thing.
    Missing,
    /// It can't be done as things are now.
    NotNow,
    /// Something this server needs for it isn't there.
    Unavailable,
    /// Somebody else's server didn't help.
    OutOfReach,
    /// It went wrong here.
    Broken,
}

/// Why something wasn't done, in words for whoever asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub why: Why,
    pub words: String,
}

impl Why {
    pub fn because(self, words: impl Into<String>) -> Refused {
        let words = words.into();
        Refused { why: self, words }
    }

    pub fn say<T>(self, words: impl Into<String>) -> Result<T, Refused> {
        Err(self.because(words))
    }
}

/// For errors of our own making or the disk's.
pub fn broken(e: impl std::fmt::Display) -> Refused {
    Why::Broken.because(e.to_string())
}
