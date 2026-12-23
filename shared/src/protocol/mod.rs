//! The Protocol (`core://`, version 1): what the server and the player say to each other.
//!
//! The client opens a TCP connection and sends the 4-byte magic `COR1`; the server echoes it.
//! After that every message is one frame, `[tag: u8][len: u32 BE][payload: len bytes]`, never
//! longer than `MAX_FRAME_LEN`. Integers are big-endian, strings and byte blobs carry a `u32`
//! length, and an optional value is a `0`/`1` byte followed by the value.
//!
//! ```text
//!  client                                  server
//!  COR1  OPEN{path, auth}          ──▶
//!                                  ◀──     COR1  MANIFEST{info, keyframes}   (or ERROR{0, …})
//!  SELECT{tracks}  SEEK{gen, to}   ──▶
//!                                  ◀──     SEEK_OK{gen, keyframe}  PACKET{gen, …}…  EOF{gen}
//!  ACK{received}                   ──▶     (every `ACK_EVERY` bytes taken off the socket)
//!  SEEK{gen+1, to}                 ──▶     (stops between two packets, seeks, answers)
//! ```
//!
//! Every SEEK carries a generation number the server stamps on what it sends next, so the
//! client drops packets still in flight from before a seek without any further round trip.
//! A SEEK to `Us::MIN` means "from the very first packet" (reading a file through).
//!
//! SEEK_OK may end in a true byte when this seek waited on missing cached bytes.
//! Older clients skip the tail. An absent byte conveys no evidence of a miss.
//! FEATURE_HEAD_START_IDLE allows HeadStartIdle{true} after priming and {false} on
//! takeover. The sender retains its cursor while idle and resumes without a seek.
//!
//! A SCRUB is a seek for a preview while the player drags through the film: the server
//! answers SEEK_OK and then one PACKET, the main video track's keyframe at or before `to`
//! (no sound, no subtitles, no other pictures), and sends nothing more until the next SEEK
//! or SCRUB. Like SEEK_OK, that packet never waits for the window.
//!
//! ```text
//!  SCRUB{gen, to}                  ──▶
//!                                  ◀──     SEEK_OK{gen, keyframe}  PACKET{gen, keyframe}  (or EOF{gen})
//! ```
//!
//! A SCRUB_HINT says where a drag the player shows with its own thumbnails rests, so it
//! asks for no pictures. It moves nothing: no generation, no read position, no answer. A
//! server whose source is a cache of a remote file fetches, once the hints have settled, the
//! bytes its index says a landing there reads first, at low priority, in the background. A
//! SCRUB counts as a hint too. Only to a server whose MANIFEST lists `FEATURE_SCRUB_HINT`.
//!
//! ```text
//!  SCRUB_HINT{to}                  ──▶     (nothing back)
//! ```
//!
//! A TELL_WAITS asks to be told when the server itself is waiting for the film's bytes (from
//! TorBox, say): it then sends WAITING every couple of seconds until they come. So the player
//! can say what is slow, and knows that the server is still there. Only to a server whose
//! MANIFEST lists `FEATURE_WAITS`, once per connection.
//!
//! ```text
//!  TELL_WAITS                      ──▶
//!                                  ◀──     WAITING   WAITING …
//! ```
//!
//! A VIEWER_AT says which place of the film is on screen and whether it moves: once a second,
//! and whenever that changes. A server that fetches the film from elsewhere knows from it how
//! much its viewer still has, and so what is urgent. Only to a server whose MANIFEST lists
//! `FEATURE_VIEWER_AT`.
//!
//! ```text
//!  VIEWER_AT{at, moving}           ──▶     (nothing back)
//!                                  ◀──     OUTAGE{saved}   …   OUTAGE{none}
//! ```
//!
//! To a player that sends it, the server says when the film's own source stops answering, and
//! up to which place the film is saved there; and again, with none, once it answers.
//!
//! A TELL_WEIGHT asks how heavy the film is from place to place: the server answers once, with
//! how many bytes of the file lie between each of the MANIFEST's keyframes and the next (the
//! last: and the end). So the player knows when a scene is coming that needs more than the
//! network brings, and starts with enough of it. Only to a server whose MANIFEST lists
//! `FEATURE_WEIGHT`; the answer is empty when the film's index doesn't say.
//!
//! ```text
//!  TELL_WEIGHT                     ──▶
//!                                  ◀──     WEIGHT{bytes of each keyframe's stretch}
//! ```
//!
//! A SEEK_EXACT is a SEEK for a player that will show nothing before `to` (it decodes from
//! the keyframe only to reach `to`). The server answers as for SEEK, but leaves out the
//! pictures before `to` that no other picture refers to: they would be decoded and thrown
//! away. Keyframes, reference pictures, sound and subtitles all still come, so the picture at
//! `to` is the very same. Only a server whose MANIFEST lists `FEATURE_SEEK_EXACT` takes it;
//! the player sends a plain SEEK to any other.
//!
//! ```text
//!  SEEK_EXACT{gen, to}             ──▶
//!                                  ◀──     SEEK_OK{gen, keyframe}  PACKET{gen, …}…   (pictures before `to` thinned)
//! ```
//!
//! A TRANSFORM asks the server to change one track as it sends it, from its next packet on
//! and for the rest of the connection (seeks and track switches keep it): Dolby Vision 7 as
//! 8.1 (`FEATURE_DV_P81`), or sound decoded to 16-bit little-endian PCM
//! (`FEATURE_AUDIO_PCM`, in the shape `codec::pcm_params` gives). Only to a server that lists
//! the feature; the player describes the track to itself as `Transform::apply_to` says.
//!
//! ```text
//!  TRANSFORM{track, kind}          ──▶     (nothing back: the track's packets change)
//! ```
//!
//! A TRANSFORM to PCM may cap the channels (`FEATURE_PCM_CHANNELS`, kind 3 followed by a
//! channel count byte): a device whose output takes only stereo gets the sound mixed down to
//! stereo on the server, in a quarter of 7.1's bytes.
//!
//! A REREAD is a SEEK that sends, from the seek point up to file position `after`, only the
//! packets of the tracks in `only`; past `after` everything selected comes again. A player
//! switching sound asks for it: the pictures it already holds stay where they are, the new
//! sound comes from where the film is, and the stream carries on from the last packet it read
//! with every track. Packets at `after` itself were read already and are left out. Only to a
//! server whose MANIFEST lists `FEATURE_REREAD`.
//!
//! ```text
//!  SELECT{video, new sound, subtitles}
//!  REREAD{gen, to, only: [new sound], after}  ──▶
//!                                  ◀──     SEEK_OK{gen, keyframe}  PACKET{gen, new sound}…  (up to `after`)
//!                                  ◀──     PACKET{gen, …}…   (every selected track, past `after`)
//! ```
//!
//! The MANIFEST ends with a `u32` of feature bits. A client that predates it stops reading
//! before it, and a server that predates it sends none (no features).
//!
//! A PACKET's payload is a fixed 45-byte header followed by the packet's bytes, so a reader
//! can take the bytes straight off the socket into the packet's own buffer.
//!
//! # Pace control
//!
//! Whatever is in flight when the player seeks has to cross the network before the answer
//! to the seek can, so the server keeps only a small window of bytes in flight rather than
//! letting TCP's buffers fill with megabytes of packets that may soon be stale.
//!
//! The client counts the bytes of every frame it takes off the socket after the MANIFEST
//! (packets of an old seek and control messages included) and sends the running total in an
//! ACK each time `ACK_EVERY` more have come in. The server counts what it has written the
//! same way, and writes a PACKET only while `written - acked` is under its window (one packet
//! may take it over, so a frame bigger than the window still goes). SEEK_OK, EOF and ERROR
//! never wait for the window: the answer to a seek only ever queues behind the at most one
//! window of packets still in flight. The totals are per connection and start again at zero
//! on a new one.
//!
//! The window is the server's to choose (`WINDOW_FLOOR` at least, so the client's ACK step
//! can always open it again); the client needs to know nothing about it.

use crate::codec::Transform;
use crate::error::Error;
use crate::media::{MediaInfo, Packet, TrackId};
use crate::time::Us;

mod wire;

pub use wire::{read_client, read_server, write_client, write_packet, write_server};

pub const MAGIC: &[u8; 4] = b"COR1";
/// No frame is longer than this (32 MiB: far more than any 4K frame or Blu-ray subtitle).
pub const MAX_FRAME_LEN: usize = 32 << 20;
/// The port a `core://host/path` without one goes to.
pub const DEFAULT_PORT: u16 = 8781;
/// The client acknowledges what it has received each time this much more has come in.
pub const ACK_EVERY: u64 = 32 << 10;
/// No server window is smaller than this: with less in flight than the client's ACK step,
/// an ACK could never be due and the stream would stop.
pub const WINDOW_FLOOR: u64 = 4 * ACK_EVERY;

/// The server thins the pictures before an exact seek's target (`ClientMsg::SeekExact`).
pub const FEATURE_SEEK_EXACT: u32 = 1;
/// The server sends a Dolby Vision profile 7 track as 8.1 (`Transform::DoviP81`).
pub const FEATURE_DV_P81: u32 = 2;
/// The server decodes a sound track to 16-bit PCM (`Transform::AudioPcm`).
pub const FEATURE_AUDIO_PCM: u32 = 4;
/// The server mixes decoded sound down to fewer channels (`Transform::AudioPcmMax`).
pub const FEATURE_PCM_CHANNELS: u32 = 8;
/// The server takes a REREAD (`ClientMsg::Reread`).
pub const FEATURE_REREAD: u32 = 16;
/// A prepared session may stop the sender until Play, without losing its cursor.
pub const FEATURE_HEAD_START_IDLE: u32 = 32;
/// The server takes a SCRUB_HINT (`ClientMsg::ScrubHint`) and warms its cache from it.
pub const FEATURE_SCRUB_HINT: u32 = 64;
/// The server says when it is waiting for the film itself (`ClientMsg::TellWaits`).
pub const FEATURE_WAITS: u32 = 128;
/// The server takes a VIEWER_AT (`ClientMsg::ViewerAt`).
pub const FEATURE_VIEWER_AT: u32 = 256;
/// The server says how heavy the film is from place to place (`ClientMsg::TellWeight`).
pub const FEATURE_WEIGHT: u32 = 512;

/// The feature bits a server lists when it can make `t` (all of them are needed).
pub fn feature_of(t: Transform) -> u32 {
    match t {
        Transform::DoviP81 => FEATURE_DV_P81,
        Transform::AudioPcm => FEATURE_AUDIO_PCM,
        Transform::AudioPcmMax(_) => FEATURE_AUDIO_PCM | FEATURE_PCM_CHANNELS,
    }
}

/// Whether a server listing `features` can make `t`.
pub fn can_make(features: u32, t: Transform) -> bool {
    let need = feature_of(t);
    features & need == need
}

/// Why the server said no, so the client can turn it back into the right `Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ErrCode {
    /// Reading the file failed (may be worth a retry).
    Io = 0,
    /// Not allowed, or no such file: retrying won't help.
    Refused = 1,
    Malformed = 2,
    Unsupported = 3,
}

impl ErrCode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => ErrCode::Refused,
            2 => ErrCode::Malformed,
            3 => ErrCode::Unsupported,
            _ => ErrCode::Io,
        }
    }

    pub fn from_error(e: &Error) -> Self {
        match e {
            Error::Refused(_) => ErrCode::Refused,
            Error::Malformed(_) => ErrCode::Malformed,
            Error::Unsupported(_) => ErrCode::Unsupported,
            _ => ErrCode::Io,
        }
    }

    pub fn into_error(self, msg: String) -> Error {
        match self {
            ErrCode::Io => Error::Io(std::io::Error::other(msg)),
            ErrCode::Refused => Error::Refused(msg),
            ErrCode::Malformed => Error::Malformed(msg),
            ErrCode::Unsupported => Error::Unsupported(msg),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientMsg {
    /// `path` is relative to the server's library root; `auth` is the `Authorization` value
    /// (`Bearer …`), or empty; `attempt` is the client's playback attempt id for explicit
    /// server-side correlation (empty for legacy clients).
    Open {
        path: String,
        auth: String,
        attempt: String,
    },
    /// Only these tracks are sent from the next packet on.
    Select {
        tracks: Vec<TrackId>,
    },
    Seek {
        gen: u64,
        to: Us,
    },
    /// A preview: only the main picture's keyframe at or before `to`, then nothing.
    Scrub {
        gen: u64,
        to: Us,
    },
    /// A seek for a player that shows nothing before `to`: the server may leave out the
    /// pictures before `to` nothing refers to. Only to a server with `FEATURE_SEEK_EXACT`.
    SeekExact {
        gen: u64,
        to: Us,
    },
    Close,
    /// Send `track` changed as `kind` says, from now on. Only to a server with the feature.
    Transform {
        track: TrackId,
        kind: Transform,
    },
    /// Bytes of server frames taken off the socket since the manifest, in all.
    Ack {
        received: u64,
    },
    /// Only with FEATURE_HEAD_START_IDLE. This is not a pause during playback.
    HeadStartIdle(bool),
    /// Where a thumbnail drag rests. Only with `FEATURE_SCRUB_HINT`; nothing answers it.
    ScrubHint {
        to: Us,
    },
    /// Send `ServerMsg::Waiting` from now on. Only with `FEATURE_WAITS`.
    TellWaits,
    /// What is on screen, and whether it moves. Only with `FEATURE_VIEWER_AT`.
    ViewerAt {
        at: Us,
        moving: bool,
    },
    /// Send `ServerMsg::Weight`, once. Only with `FEATURE_WEIGHT`.
    TellWeight,
    /// A seek that sends only `only`'s packets up to file position `after` (read already, the
    /// rest), then every selected track. Only to a server with `FEATURE_REREAD`.
    Reread {
        gen: u64,
        to: Us,
        only: Vec<TrackId>,
        after: u64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ServerMsg {
    Manifest {
        info: MediaInfo,
        keyframes: Vec<Us>,
        /// `FEATURE_*` bits: what the server takes beyond the first version of the protocol.
        features: u32,
    },
    SeekOk {
        gen: u64,
        keyframe: Us,
        cache_miss: bool,
    },
    Packet {
        gen: u64,
        packet: Packet,
    },
    Eof {
        gen: u64,
    },
    /// What went wrong for seek generation `gen` (0: opening the file).
    Error {
        gen: u64,
        code: ErrCode,
        message: String,
    },
    /// The server is waiting for the film's own bytes. Only after `ClientMsg::TellWaits`.
    Waiting,
    /// The film's own source doesn't answer, but up to `saved` the film is here. None: it answers
    /// again. Only after a `ClientMsg::ViewerAt`.
    Outage {
        saved: Option<Us>,
    },
    /// How many bytes of the file lie between each keyframe and the next. Only after a
    /// `ClientMsg::TellWeight`.
    Weight {
        bytes: Vec<u32>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_map_back_to_errors() {
        for code in [
            ErrCode::Io,
            ErrCode::Refused,
            ErrCode::Malformed,
            ErrCode::Unsupported,
        ] {
            let e = code.into_error("m".into());
            assert_eq!(ErrCode::from_error(&e), code);
            assert_eq!(ErrCode::from_u8(code as u8), code);
        }
        assert!(ErrCode::Io.into_error(String::new()).is_transient());
        assert!(!ErrCode::Refused.into_error(String::new()).is_transient());
    }
}
