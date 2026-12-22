//! One error type for the whole player. Each variant says which stage failed, so the app
//! can tell "the network dropped" (retry quietly) from "this file is broken" (say so).

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// Reading bytes failed: network or disk. Usually worth a retry.
    Io(std::io::Error),
    /// The server answered, but not with what we asked for (status code, missing range support).
    Http(String),
    /// The server said no for good: the file is gone, or this device isn't allowed.
    Refused(String),
    /// The file's structure is broken or not what its header promised.
    Malformed(String),
    /// Valid, but something we don't handle (container, codec or feature).
    Unsupported(String),
    /// The platform's decoder or audio output refused or failed.
    Platform(String),
    /// The operation was cancelled because a newer one (a seek, a stop) replaced it.
    Cancelled,
    /// The end of the stream.
    Eof,
    /// A mistake in the player itself (a thread panicked). Never the file's fault.
    Bug(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn malformed(m: impl Into<String>) -> Error {
        Error::Malformed(m.into())
    }
    pub fn unsupported(m: impl Into<String>) -> Error {
        Error::Unsupported(m.into())
    }
    pub fn platform(m: impl Into<String>) -> Error {
        Error::Platform(m.into())
    }
    /// True when trying again later may work (network trouble), false when it never will.
    pub fn is_transient(&self) -> bool {
        matches!(self, Error::Io(_) | Error::Http(_))
    }
    /// The same error once more, for someone else who has to hear it.
    pub(crate) fn again(&self) -> Error {
        match self {
            Error::Io(e) => Error::Io(std::io::Error::new(e.kind(), e.to_string())),
            Error::Http(m) => Error::Http(m.clone()),
            Error::Refused(m) => Error::Refused(m.clone()),
            Error::Malformed(m) => Error::Malformed(m.clone()),
            Error::Unsupported(m) => Error::Unsupported(m.clone()),
            Error::Platform(m) => Error::Platform(m.clone()),
            Error::Cancelled => Error::Cancelled,
            Error::Eof => Error::Eof,
            Error::Bug(m) => Error::Bug(m.clone()),
        }
    }
    /// Stable short name, used in logs and sent to the app.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Io(_) => "io",
            Error::Http(_) | Error::Refused(_) => "http",
            Error::Malformed(_) => "malformed",
            Error::Unsupported(_) => "unsupported",
            Error::Platform(_) => "platform",
            Error::Cancelled => "cancelled",
            Error::Eof => "eof",
            Error::Bug(_) => "bug",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "read failed: {e}"),
            Error::Http(m) | Error::Refused(m) => write!(f, "server: {m}"),
            Error::Malformed(m) => write!(f, "broken file: {m}"),
            Error::Unsupported(m) => write!(f, "not supported: {m}"),
            Error::Platform(m) => write!(f, "device: {m}"),
            Error::Cancelled => f.write_str("cancelled"),
            Error::Eof => f.write_str("end of stream"),
            Error::Bug(m) => write!(f, "player bug: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The message of a caught panic.
    pub fn from_panic(p: &(dyn std::any::Any + Send)) -> Error {
        let m = p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".into());
        Error::Bug(m)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            Error::Eof
        } else {
            Error::Io(e)
        }
    }
}
