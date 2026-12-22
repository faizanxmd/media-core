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
//! FEATURE_HEAD_START_IDLE allows PREWARM_IDLE{true} after priming and {false} on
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
use crate::error::{Error, Result};
use crate::media::{
    AudioParams, Chapter, Codec, Color, Dovi, HdrStatic, Kind, MediaInfo, Packet, Track, TrackId,
    VideoParams,
};
use crate::time::Us;
use std::io::{IoSlice, Read, Write};
use std::sync::Arc;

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

const TAG_OPEN: u8 = 0x01;
const TAG_SELECT: u8 = 0x02;
const TAG_SEEK: u8 = 0x03;
const TAG_CLOSE: u8 = 0x04;
const TAG_ACK: u8 = 0x05;
const TAG_SCRUB: u8 = 0x06;
const TAG_SEEK_EXACT: u8 = 0x07;
const TAG_TRANSFORM: u8 = 0x08;
const TAG_REREAD: u8 = 0x09;
const TAG_HEAD_START_IDLE: u8 = 0x0a;
const TAG_SCRUB_HINT: u8 = 0x0b;
const TAG_TELL_WAITS: u8 = 0x0c;
const TAG_VIEWER_AT: u8 = 0x0d;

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

const TAG_MANIFEST: u8 = 0x81;
const TAG_SEEK_OK: u8 = 0x82;
const TAG_PACKET: u8 = 0x83;
const TAG_EOF: u8 = 0x84;
const TAG_ERROR: u8 = 0x85;
const TAG_WAITING: u8 = 0x86;
const TAG_OUTAGE: u8 = 0x87;

/// gen u64, track u32, pts i64, dts i64, duration i64, pos u64, flags u8.
const PACKET_HEAD: usize = 8 + 4 + 8 + 8 + 8 + 8 + 1;
const P_KEY: u8 = 1;
const P_DTS: u8 = 2;
const P_DURATION: u8 = 4;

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
}

// ---------- low-level buffer writer / reader ----------

struct Enc(Vec<u8>);

impl Enc {
    fn new() -> Self {
        Self(Vec::with_capacity(256))
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn bool(&mut self, v: bool) {
        self.0.push(u8::from(v));
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn opt_us(&mut self, v: Option<Us>) {
        match v {
            Some(u) => {
                self.u8(1);
                self.i64(u.0);
            }
            None => self.u8(0),
        }
    }
}

struct Dec<'a>(&'a [u8]);

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(Error::malformed("truncated core-stream frame"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn f64(&mut self) -> Result<f64> {
        Ok(f64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }
    fn str(&mut self) -> Result<String> {
        let b = self.bytes()?;
        std::str::from_utf8(b)
            .map(|s| s.to_string())
            .map_err(|_| Error::malformed("invalid utf-8 in core-stream frame"))
    }
    fn opt_us(&mut self) -> Result<Option<Us>> {
        if self.bool()? {
            Ok(Some(Us(self.i64()?)))
        } else {
            Ok(None)
        }
    }
}

// ---------- domain encoders / decoders ----------

fn enc_codec(e: &mut Enc, c: &Codec) {
    match c {
        Codec::H264 => e.u8(1),
        Codec::Hevc => e.u8(2),
        Codec::Av1 => e.u8(3),
        Codec::Vp9 => e.u8(4),
        Codec::Mpeg2 => e.u8(5),
        Codec::Aac => e.u8(10),
        Codec::Ac3 => e.u8(11),
        Codec::Eac3 => e.u8(12),
        Codec::TrueHd => e.u8(13),
        Codec::Dts => e.u8(14),
        Codec::Flac => e.u8(15),
        Codec::Opus => e.u8(16),
        Codec::Vorbis => e.u8(17),
        Codec::Mp3 => e.u8(18),
        Codec::Pcm {
            bits,
            big_endian,
            float,
            signed,
        } => {
            e.u8(19);
            e.u8(*bits);
            e.bool(*big_endian);
            e.bool(*float);
            e.bool(*signed);
        }
        Codec::Srt => e.u8(30),
        Codec::Ass => e.u8(31),
        Codec::WebVtt => e.u8(32),
        Codec::Pgs => e.u8(33),
        Codec::VobSub => e.u8(34),
        Codec::Other(s) => {
            e.u8(255);
            e.str(s);
        }
    }
}

fn dec_codec(d: &mut Dec<'_>) -> Result<Codec> {
    Ok(match d.u8()? {
        1 => Codec::H264,
        2 => Codec::Hevc,
        3 => Codec::Av1,
        4 => Codec::Vp9,
        5 => Codec::Mpeg2,
        10 => Codec::Aac,
        11 => Codec::Ac3,
        12 => Codec::Eac3,
        13 => Codec::TrueHd,
        14 => Codec::Dts,
        15 => Codec::Flac,
        16 => Codec::Opus,
        17 => Codec::Vorbis,
        18 => Codec::Mp3,
        19 => Codec::Pcm {
            bits: d.u8()?,
            big_endian: d.bool()?,
            float: d.bool()?,
            signed: d.bool()?,
        },
        30 => Codec::Srt,
        31 => Codec::Ass,
        32 => Codec::WebVtt,
        33 => Codec::Pgs,
        34 => Codec::VobSub,
        255 => Codec::Other(d.str()?),
        x => return Err(Error::malformed(format!("unknown codec tag {x}"))),
    })
}

fn enc_track(e: &mut Enc, t: &Track) {
    e.u32(t.id);
    e.u8(match t.kind {
        Kind::Video => 1,
        Kind::Audio => 2,
        Kind::Subtitle => 3,
    });
    enc_codec(e, &t.codec);
    e.str(&t.codec_id);
    e.bytes(&t.private);
    e.str(&t.language);
    e.str(&t.name);
    let flags = u8::from(t.default)
        | (u8::from(t.forced) << 1)
        | (u8::from(t.hearing_impaired) << 2)
        | (u8::from(t.commentary) << 3);
    e.u8(flags);
    match &t.video {
        Some(v) => {
            e.u8(1);
            e.u32(v.width);
            e.u32(v.height);
            match v.display {
                Some((w, h)) => {
                    e.u8(1);
                    e.u32(w);
                    e.u32(h);
                }
                None => e.u8(0),
            }
            match v.fps {
                Some(f) => {
                    e.u8(1);
                    e.f64(f);
                }
                None => e.u8(0),
            }
            e.u8(v.color.primaries);
            e.u8(v.color.transfer);
            e.u8(v.color.matrix);
            e.u8(v.color.range);
            match &v.hdr {
                Some(h) => {
                    e.u8(1);
                    for (x, y) in h.primaries {
                        e.f32(x);
                        e.f32(y);
                    }
                    e.f32(h.white.0);
                    e.f32(h.white.1);
                    e.f32(h.max_luminance);
                    e.f32(h.min_luminance);
                    e.u16(h.max_cll);
                    e.u16(h.max_fall);
                }
                None => e.u8(0),
            }
            match &v.dovi {
                Some(dv) => {
                    e.u8(1);
                    e.u8(dv.version_major);
                    e.u8(dv.version_minor);
                    e.u8(dv.profile);
                    e.u8(dv.level);
                    let df = u8::from(dv.rpu) | (u8::from(dv.el) << 1) | (u8::from(dv.bl) << 2);
                    e.u8(df);
                    e.u8(dv.bl_compat_id);
                }
                None => e.u8(0),
            }
        }
        None => e.u8(0),
    }
    match &t.audio {
        Some(a) => {
            e.u8(1);
            e.u32(a.sample_rate);
            e.u16(a.channels);
            e.u16(a.bits);
        }
        None => e.u8(0),
    }
}

fn dec_track(d: &mut Dec<'_>) -> Result<Track> {
    let id = d.u32()?;
    let kind = match d.u8()? {
        1 => Kind::Video,
        2 => Kind::Audio,
        3 => Kind::Subtitle,
        x => return Err(Error::malformed(format!("unknown track kind {x}"))),
    };
    let codec = dec_codec(d)?;
    let codec_id = d.str()?;
    let private: Arc<[u8]> = Arc::from(d.bytes()?);
    let language = d.str()?;
    let name = d.str()?;
    let flags = d.u8()?;
    let video = if d.bool()? {
        let width = d.u32()?;
        let height = d.u32()?;
        let display = if d.bool()? {
            Some((d.u32()?, d.u32()?))
        } else {
            None
        };
        let fps = if d.bool()? { Some(d.f64()?) } else { None };
        let color = Color {
            primaries: d.u8()?,
            transfer: d.u8()?,
            matrix: d.u8()?,
            range: d.u8()?,
        };
        let hdr = if d.bool()? {
            Some(HdrStatic {
                primaries: [
                    (d.f32()?, d.f32()?),
                    (d.f32()?, d.f32()?),
                    (d.f32()?, d.f32()?),
                ],
                white: (d.f32()?, d.f32()?),
                max_luminance: d.f32()?,
                min_luminance: d.f32()?,
                max_cll: d.u16()?,
                max_fall: d.u16()?,
            })
        } else {
            None
        };
        let dovi = if d.bool()? {
            let version_major = d.u8()?;
            let version_minor = d.u8()?;
            let profile = d.u8()?;
            let level = d.u8()?;
            let df = d.u8()?;
            let bl_compat_id = d.u8()?;
            Some(Dovi {
                version_major,
                version_minor,
                profile,
                level,
                rpu: df & 1 != 0,
                el: df & 2 != 0,
                bl: df & 4 != 0,
                bl_compat_id,
            })
        } else {
            None
        };
        Some(VideoParams {
            width,
            height,
            display,
            fps,
            color,
            hdr,
            dovi,
        })
    } else {
        None
    };
    let audio = if d.bool()? {
        Some(AudioParams {
            sample_rate: d.u32()?,
            channels: d.u16()?,
            bits: d.u16()?,
        })
    } else {
        None
    };
    Ok(Track {
        id,
        kind,
        codec,
        codec_id,
        private,
        language,
        name,
        default: flags & 1 != 0,
        forced: flags & 2 != 0,
        hearing_impaired: flags & 4 != 0,
        commentary: flags & 8 != 0,
        video,
        audio,
    })
}

fn static_container(s: &str) -> &'static str {
    match s {
        "matroska" => "matroska",
        "mp4" => "mp4",
        "core" => "core",
        _ => "unknown",
    }
}

// ---------- frame I/O ----------

fn frame_head(tag: u8, len: usize) -> Result<[u8; 5]> {
    if len > MAX_FRAME_LEN {
        return Err(Error::malformed(format!(
            "core-stream frame of {len} bytes is over the limit"
        )));
    }
    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(hdr)
}

fn write_frame(w: &mut impl Write, tag: u8, payload: &[u8]) -> Result<usize> {
    w.write_all(&frame_head(tag, payload.len())?)?;
    w.write_all(payload)?;
    Ok(5 + payload.len())
}

fn read_head(r: &mut impl Read) -> Result<(u8, usize)> {
    let mut hdr = [0u8; 5];
    r.read_exact(&mut hdr)?;
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(Error::malformed(format!(
            "core-stream frame of {len} bytes is over the limit"
        )));
    }
    Ok((hdr[0], len))
}

fn read_body(r: &mut impl Read, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Writes one client message; returns the bytes it took on the wire. Doesn't flush.
pub fn write_client(w: &mut impl Write, msg: &ClientMsg) -> Result<usize> {
    let mut e = Enc::new();
    let tag = match msg {
        ClientMsg::Open {
            path,
            auth,
            attempt,
        } => {
            e.str(path);
            e.str(auth);
            if !attempt.is_empty() {
                e.str(attempt);
            }
            TAG_OPEN
        }
        ClientMsg::Select { tracks } => {
            e.u32(tracks.len() as u32);
            for &id in tracks {
                e.u32(id);
            }
            TAG_SELECT
        }
        ClientMsg::Seek { gen, to } => {
            e.u64(*gen);
            e.i64(to.0);
            TAG_SEEK
        }
        ClientMsg::Scrub { gen, to } => {
            e.u64(*gen);
            e.i64(to.0);
            TAG_SCRUB
        }
        ClientMsg::SeekExact { gen, to } => {
            e.u64(*gen);
            e.i64(to.0);
            TAG_SEEK_EXACT
        }
        ClientMsg::HeadStartIdle(idle) => {
            e.bool(*idle);
            TAG_HEAD_START_IDLE
        }
        ClientMsg::ScrubHint { to } => {
            e.i64(to.0);
            TAG_SCRUB_HINT
        }
        ClientMsg::TellWaits => TAG_TELL_WAITS,
        ClientMsg::ViewerAt { at, moving } => {
            e.i64(at.0);
            e.bool(*moving);
            TAG_VIEWER_AT
        }
        ClientMsg::Close => TAG_CLOSE,
        ClientMsg::Transform { track, kind } => {
            e.u32(*track);
            e.u8(kind.code());
            if let Transform::AudioPcmMax(n) = kind {
                e.u8((*n).min(255) as u8);
            }
            TAG_TRANSFORM
        }
        ClientMsg::Reread {
            gen,
            to,
            only,
            after,
        } => {
            e.u64(*gen);
            e.i64(to.0);
            e.u32(only.len() as u32);
            for &id in only {
                e.u32(id);
            }
            e.u64(*after);
            TAG_REREAD
        }
        ClientMsg::Ack { received } => {
            e.u64(*received);
            TAG_ACK
        }
    };
    write_frame(w, tag, &e.0)
}

pub fn read_client(r: &mut impl Read) -> Result<ClientMsg> {
    let (tag, len) = read_head(r)?;
    let buf = read_body(r, len)?;
    let mut d = Dec(&buf);
    let msg = match tag {
        TAG_OPEN => {
            let path = d.str()?;
            let auth = d.str()?;
            let attempt = if !d.0.is_empty() {
                d.str()?
            } else {
                String::new()
            };
            ClientMsg::Open {
                path,
                auth,
                attempt,
            }
        }
        TAG_SELECT => {
            let n = d.u32()? as usize;
            let mut tracks = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                tracks.push(d.u32()?);
            }
            ClientMsg::Select { tracks }
        }
        TAG_SEEK => ClientMsg::Seek {
            gen: d.u64()?,
            to: Us(d.i64()?),
        },
        TAG_SCRUB => ClientMsg::Scrub {
            gen: d.u64()?,
            to: Us(d.i64()?),
        },
        TAG_SEEK_EXACT => ClientMsg::SeekExact {
            gen: d.u64()?,
            to: Us(d.i64()?),
        },
        TAG_HEAD_START_IDLE => ClientMsg::HeadStartIdle(d.bool()?),
        TAG_SCRUB_HINT => ClientMsg::ScrubHint { to: Us(d.i64()?) },
        TAG_TELL_WAITS => ClientMsg::TellWaits,
        TAG_VIEWER_AT => ClientMsg::ViewerAt {
            at: Us(d.i64()?),
            moving: d.bool()?,
        },
        TAG_CLOSE => ClientMsg::Close,
        TAG_TRANSFORM => {
            let track = d.u32()?;
            let code = d.u8()?;
            let arg = if code == 3 { Some(d.u8()?) } else { None };
            let kind = Transform::from_code(code, arg)
                .ok_or_else(|| Error::malformed(format!("unknown transform {code}")))?;
            ClientMsg::Transform { track, kind }
        }
        TAG_REREAD => {
            let gen = d.u64()?;
            let to = Us(d.i64()?);
            let n = d.u32()? as usize;
            let mut only = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                only.push(d.u32()?);
            }
            ClientMsg::Reread {
                gen,
                to,
                only,
                after: d.u64()?,
            }
        }
        TAG_ACK => ClientMsg::Ack { received: d.u64()? },
        x => {
            return Err(Error::malformed(format!(
                "unknown core-stream request {x:#x}"
            )))
        }
    };
    Ok(msg)
}

/// Writes one server message; returns the bytes it took on the wire. Doesn't flush.
pub fn write_server(w: &mut impl Write, msg: &ServerMsg) -> Result<usize> {
    let mut e = Enc::new();
    let tag = match msg {
        ServerMsg::Manifest {
            info,
            keyframes,
            features,
        } => {
            e.str(info.container);
            e.opt_us(info.duration);
            e.bool(info.seekable);
            match &info.title {
                Some(t) => {
                    e.u8(1);
                    e.str(t);
                }
                None => e.u8(0),
            }
            e.u32(info.tracks.len() as u32);
            for t in &info.tracks {
                enc_track(&mut e, t);
            }
            e.u32(info.chapters.len() as u32);
            for ch in &info.chapters {
                e.i64(ch.start.0);
                e.str(&ch.title);
            }
            e.u32(keyframes.len() as u32);
            for kf in keyframes {
                e.i64(kf.0);
            }
            e.u32(*features);
            TAG_MANIFEST
        }
        ServerMsg::SeekOk {
            gen,
            keyframe,
            cache_miss,
        } => {
            e.u64(*gen);
            e.i64(keyframe.0);
            if *cache_miss {
                e.bool(true);
            }
            TAG_SEEK_OK
        }
        ServerMsg::Packet { gen, packet } => return write_packet(w, *gen, packet),
        ServerMsg::Waiting => TAG_WAITING,
        ServerMsg::Outage { saved } => {
            e.opt_us(*saved);
            TAG_OUTAGE
        }
        ServerMsg::Eof { gen } => {
            e.u64(*gen);
            TAG_EOF
        }
        ServerMsg::Error { gen, code, message } => {
            e.u64(*gen);
            e.u8(*code as u8);
            e.str(message);
            TAG_ERROR
        }
    };
    write_frame(w, tag, &e.0)
}

/// A packet: the fixed header, then its bytes as they are (no copy into a frame buffer).
pub fn write_packet(w: &mut impl Write, gen: u64, p: &Packet) -> Result<usize> {
    let len = PACKET_HEAD + p.data.len();
    let mut head = [0u8; 5 + PACKET_HEAD];
    head[..5].copy_from_slice(&frame_head(TAG_PACKET, len)?);
    let flags = (if p.key { P_KEY } else { 0 })
        | (if p.dts.is_some() { P_DTS } else { 0 })
        | (if p.duration.is_some() { P_DURATION } else { 0 });
    let mut at = 5;
    let mut put = |b: &[u8]| {
        head[at..at + b.len()].copy_from_slice(b);
        at += b.len();
    };
    put(&gen.to_be_bytes());
    put(&p.track.to_be_bytes());
    put(&p.pts.0.to_be_bytes());
    put(&p.dts.unwrap_or(Us::ZERO).0.to_be_bytes());
    put(&p.duration.unwrap_or(Us::ZERO).0.to_be_bytes());
    put(&p.pos.to_be_bytes());
    put(&[flags]);
    let mut a: &[u8] = &head;
    let mut b: &[u8] = &p.data;
    while !a.is_empty() || !b.is_empty() {
        let n = if a.is_empty() {
            w.write(b)?
        } else if b.is_empty() {
            w.write(a)?
        } else {
            w.write_vectored(&[IoSlice::new(a), IoSlice::new(b)])?
        };
        if n == 0 {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write core-stream packet",
            )));
        }
        if n <= a.len() {
            a = &a[n..];
        } else {
            let rem = n - a.len();
            a = &[];
            b = &b[rem..];
        }
    }
    Ok(5 + len)
}

/// Reads one server message and says how many bytes it took on the wire.
pub fn read_server(r: &mut impl Read) -> Result<(ServerMsg, usize)> {
    let (tag, len) = read_head(r)?;
    let wire = 5 + len;
    if tag == TAG_PACKET {
        if len < PACKET_HEAD {
            return Err(Error::malformed("core-stream packet too short"));
        }
        let mut h = [0u8; PACKET_HEAD];
        r.read_exact(&mut h)?;
        let data = read_body(r, len - PACKET_HEAD)?;
        let mut d = Dec(&h);
        let gen = d.u64()?;
        let track = d.u32()?;
        let pts = Us(d.i64()?);
        let dts = Us(d.i64()?);
        let duration = Us(d.i64()?);
        let pos = d.u64()?;
        let flags = d.u8()?;
        let packet = Packet {
            track,
            pts,
            dts: (flags & P_DTS != 0).then_some(dts),
            duration: (flags & P_DURATION != 0).then_some(duration),
            key: flags & P_KEY != 0,
            data,
            pos,
        };
        return Ok((ServerMsg::Packet { gen, packet }, wire));
    }
    let buf = read_body(r, len)?;
    let mut d = Dec(&buf);
    let msg = match tag {
        TAG_MANIFEST => {
            let container = static_container(&d.str()?);
            let duration = d.opt_us()?;
            let seekable = d.bool()?;
            let title = if d.bool()? { Some(d.str()?) } else { None };
            let n = d.u32()? as usize;
            let mut tracks = Vec::with_capacity(n.min(256));
            for _ in 0..n {
                tracks.push(dec_track(&mut d)?);
            }
            let n = d.u32()? as usize;
            let mut chapters = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                chapters.push(Chapter {
                    start: Us(d.i64()?),
                    title: d.str()?,
                });
            }
            let n = d.u32()? as usize;
            let mut keyframes = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                keyframes.push(Us(d.i64()?));
            }
            // Absent from a server that predates it.
            let features = if d.0.len() >= 4 { d.u32()? } else { 0 };
            ServerMsg::Manifest {
                info: MediaInfo {
                    container,
                    duration,
                    tracks,
                    chapters,
                    title,
                    seekable,
                },
                keyframes,
                features,
            }
        }
        TAG_SEEK_OK => ServerMsg::SeekOk {
            gen: d.u64()?,
            keyframe: Us(d.i64()?),
            cache_miss: !d.0.is_empty() && d.bool()?,
        },
        TAG_WAITING => ServerMsg::Waiting,
        TAG_OUTAGE => ServerMsg::Outage { saved: d.opt_us()? },
        TAG_EOF => ServerMsg::Eof { gen: d.u64()? },
        TAG_ERROR => ServerMsg::Error {
            gen: d.u64()?,
            code: ErrCode::from_u8(d.u8()?),
            message: d.str()?,
        },
        x => {
            return Err(Error::malformed(format!(
                "unknown core-stream message {x:#x}"
            )))
        }
    };
    Ok((msg, wire))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn every_codec() -> Vec<Codec> {
        use Codec::*;
        let mut v = vec![
            H264, Hevc, Av1, Vp9, Mpeg2, Aac, Ac3, Eac3, TrueHd, Dts, Flac, Opus, Vorbis, Mp3, Srt,
            Ass, WebVtt, Pgs, VobSub,
        ];
        for bits in [8, 16, 24, 32] {
            for (big_endian, float, signed) in [
                (false, false, true),
                (true, false, true),
                (false, true, true),
                (false, false, false),
            ] {
                v.push(Pcm {
                    bits,
                    big_endian,
                    float,
                    signed,
                });
            }
        }
        v.push(Other("V_MS/VFW/FOURCC".into()));
        v.push(Other(String::new()));
        v
    }

    fn track(id: TrackId, codec: Codec) -> Track {
        let kind = codec.kind().unwrap_or(Kind::Subtitle);
        Track {
            id,
            kind,
            codec,
            codec_id: format!("C{id}"),
            private: Arc::from(vec![id as u8; id as usize % 7]),
            language: if id.is_multiple_of(2) {
                "en".into()
            } else {
                String::new()
            },
            name: format!("Track {id} — ünïcode"),
            default: id.is_multiple_of(2),
            forced: id.is_multiple_of(3),
            hearing_impaired: id.is_multiple_of(5),
            commentary: id % 4 == 1,
            video: None,
            audio: None,
        }
    }

    fn video_variants() -> Vec<VideoParams> {
        let hdr = HdrStatic {
            primaries: [(0.708, 0.292), (0.17, 0.797), (0.131, 0.046)],
            white: (0.3127, 0.329),
            max_luminance: 1000.0,
            min_luminance: 0.0001,
            max_cll: 950,
            max_fall: 400,
        };
        let dovi = |profile, bl_compat_id, rpu, el, bl| Dovi {
            version_major: 1,
            version_minor: 0,
            profile,
            level: 6,
            rpu,
            el,
            bl,
            bl_compat_id,
        };
        vec![
            VideoParams::default(),
            VideoParams {
                width: 1920,
                height: 1080,
                display: None,
                fps: Some(24000.0 / 1001.0),
                color: Color {
                    primaries: 1,
                    transfer: 1,
                    matrix: 1,
                    range: 1,
                },
                hdr: None,
                dovi: None,
            },
            VideoParams {
                width: 3840,
                height: 2160,
                display: Some((64, 27)),
                fps: Some(23.976),
                color: Color {
                    primaries: 9,
                    transfer: Color::TRANSFER_PQ,
                    matrix: 9,
                    range: 2,
                },
                hdr: Some(hdr),
                dovi: Some(dovi(8, 1, true, false, true)),
            },
            VideoParams {
                width: 3840,
                height: 2160,
                display: None,
                fps: None,
                color: Color {
                    primaries: 9,
                    transfer: Color::TRANSFER_HLG,
                    matrix: 9,
                    range: 1,
                },
                hdr: None,
                dovi: Some(dovi(7, 6, true, true, true)),
            },
            VideoParams {
                dovi: Some(dovi(5, 0, true, false, false)),
                ..VideoParams::default()
            },
        ]
    }

    fn sample_info() -> MediaInfo {
        let mut tracks = Vec::new();
        for (i, c) in every_codec().into_iter().enumerate() {
            tracks.push(track(i as TrackId, c));
        }
        let n = tracks.len() as TrackId;
        for (i, v) in video_variants().into_iter().enumerate() {
            let mut t = track(n + i as TrackId, Codec::Hevc);
            t.video = Some(v);
            tracks.push(t);
        }
        for (i, a) in [
            AudioParams::default(),
            AudioParams {
                sample_rate: 48_000,
                channels: 8,
                bits: 24,
            },
            AudioParams {
                sample_rate: 44_100,
                channels: 2,
                bits: 16,
            },
        ]
        .into_iter()
        .enumerate()
        {
            let mut t = track(n + 100 + i as TrackId, Codec::Eac3);
            t.audio = Some(a);
            tracks.push(t);
        }
        MediaInfo {
            container: "matroska",
            duration: Some(Us::from_secs(7200)),
            tracks,
            chapters: vec![
                Chapter {
                    start: Us::ZERO,
                    title: "Opening".into(),
                },
                Chapter {
                    start: Us::from_secs(3600),
                    title: String::new(),
                },
            ],
            title: Some("A Film".into()),
            seekable: true,
        }
    }

    fn round_trip(msg: &ServerMsg) -> ServerMsg {
        let mut wire = Vec::new();
        let n = write_server(&mut wire, msg).unwrap();
        assert_eq!(n, wire.len());
        let mut cur = Cursor::new(wire);
        let (got, used) = read_server(&mut cur).unwrap();
        assert_eq!(used, n);
        assert_eq!(cur.position() as usize, n, "read the whole frame");
        got
    }

    #[test]
    fn client_messages_round_trip() {
        let msgs = vec![
            ClientMsg::Open {
                path: "Movies/A Film (2024)/A Film (2024).mkv".into(),
                auth: "Bearer made-up-key".into(),
                attempt: "0123456789abcdef".into(),
            },
            ClientMsg::Open {
                path: String::new(),
                auth: String::new(),
                attempt: String::new(),
            },
            ClientMsg::Select { tracks: vec![] },
            ClientMsg::Select {
                tracks: vec![0, 2, 5, u32::MAX],
            },
            ClientMsg::Seek {
                gen: 42,
                to: Us::from_secs(1234),
            },
            ClientMsg::Seek {
                gen: u64::MAX,
                to: Us::MIN,
            },
            ClientMsg::Scrub {
                gen: 43,
                to: Us::from_ms(4321),
            },
            ClientMsg::Scrub {
                gen: 0,
                to: Us::MAX,
            },
            ClientMsg::SeekExact {
                gen: 44,
                to: Us::from_ms(98_765),
            },
            ClientMsg::Close,
            ClientMsg::Transform {
                track: 0,
                kind: Transform::DoviP81,
            },
            ClientMsg::Transform {
                track: u32::MAX,
                kind: Transform::AudioPcm,
            },
            ClientMsg::Transform {
                track: 3,
                kind: Transform::AudioPcmMax(2),
            },
            ClientMsg::Reread {
                gen: 45,
                to: Us::from_ms(61_234),
                only: vec![2],
                after: 123_456_789,
            },
            ClientMsg::Reread {
                gen: 0,
                to: Us::MIN,
                only: vec![],
                after: u64::MAX,
            },
            ClientMsg::TellWaits,
            ClientMsg::ViewerAt {
                at: Us::from_secs(1234),
                moving: true,
            },
            ClientMsg::HeadStartIdle(true),
            ClientMsg::HeadStartIdle(false),
            ClientMsg::ScrubHint {
                to: Us::from_secs(1234),
            },
            ClientMsg::ScrubHint { to: Us::ZERO },
            ClientMsg::Ack { received: 0 },
            ClientMsg::Ack { received: u64::MAX },
        ];
        let mut wire = Vec::new();
        for m in &msgs {
            write_client(&mut wire, m).unwrap();
        }
        let mut cur = Cursor::new(wire);
        for expected in msgs {
            assert_eq!(read_client(&mut cur).unwrap(), expected);
        }
        assert!(matches!(read_client(&mut cur), Err(Error::Eof)));
    }

    #[test]
    fn a_manifest_keeps_every_codec_and_parameter() {
        let info = sample_info();
        let keyframes = vec![Us::ZERO, Us::from_ms(2002), Us::from_secs(7198)];
        let msg = ServerMsg::Manifest {
            info: info.clone(),
            keyframes: keyframes.clone(),
            features: FEATURE_SEEK_EXACT,
        };
        assert_eq!(round_trip(&msg), msg);
        // An empty file, and a container name the client doesn't know.
        let bare = MediaInfo {
            container: "matroska",
            ..MediaInfo::default()
        };
        let msg = ServerMsg::Manifest {
            info: bare,
            keyframes: vec![],
            features: 0,
        };
        assert_eq!(round_trip(&msg), msg);
    }

    #[test]
    fn a_manifest_without_features_reads_as_none() {
        // What a server from before feature bits sends: the manifest without its last u32.
        let msg = ServerMsg::Manifest {
            info: sample_info(),
            keyframes: vec![Us::ZERO, Us::from_secs(2)],
            features: FEATURE_SEEK_EXACT,
        };
        let mut wire = Vec::new();
        write_server(&mut wire, &msg).unwrap();
        wire.truncate(wire.len() - 4);
        let len = (wire.len() - 5) as u32;
        wire[1..5].copy_from_slice(&len.to_be_bytes());
        let (back, _) = read_server(&mut Cursor::new(wire)).unwrap();
        match back {
            ServerMsg::Manifest {
                features,
                keyframes,
                ..
            } => {
                assert_eq!(features, 0);
                assert_eq!(keyframes.len(), 2);
            }
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn packets_round_trip() {
        let packets = [
            Packet {
                track: 0,
                pts: Us::from_ms(1250),
                dts: Some(Us::from_ms(1200)),
                duration: Some(Us::from_ms(41)),
                key: true,
                data: vec![0xDE, 0xAD, 0xBE, 0xEF],
                pos: 987_654,
            },
            Packet {
                track: 7,
                pts: Us(-40_000),
                dts: None,
                duration: None,
                key: false,
                data: vec![],
                pos: 0,
            },
            Packet {
                track: u32::MAX,
                pts: Us::MAX,
                dts: Some(Us::ZERO),
                duration: Some(Us::ZERO),
                key: false,
                data: (0..100_000).map(|i| i as u8).collect(),
                pos: u64::MAX,
            },
        ];
        for (i, p) in packets.into_iter().enumerate() {
            let msg = ServerMsg::Packet {
                gen: i as u64 * 1000,
                packet: p,
            };
            assert_eq!(round_trip(&msg), msg);
        }
    }

    #[test]
    fn small_messages_round_trip() {
        for msg in [
            ServerMsg::SeekOk {
                gen: 7,
                keyframe: Us::from_secs(2),
                cache_miss: false,
            },
            ServerMsg::SeekOk {
                gen: 8,
                keyframe: Us::from_secs(3),
                cache_miss: true,
            },
            ServerMsg::Waiting,
            ServerMsg::Outage {
                saved: Some(Us::from_secs(90)),
            },
            ServerMsg::Outage { saved: None },
            ServerMsg::Eof { gen: 9 },
            ServerMsg::Error {
                gen: 3,
                code: ErrCode::Refused,
                message: "not allowed".into(),
            },
            ServerMsg::Error {
                gen: 3,
                code: ErrCode::Io,
                message: String::new(),
            },
            ServerMsg::Error {
                gen: 3,
                code: ErrCode::Malformed,
                message: "x".into(),
            },
            ServerMsg::Error {
                gen: 3,
                code: ErrCode::Unsupported,
                message: "y".into(),
            },
        ] {
            assert_eq!(round_trip(&msg), msg);
        }
    }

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

    #[test]
    fn transforms_have_fixed_wire_values() {
        // Wire values are public: TRANSFORM is tag 8, then the track and the kind.
        let mut wire = Vec::new();
        write_client(
            &mut wire,
            &ClientMsg::Transform {
                track: 7,
                kind: Transform::AudioPcm,
            },
        )
        .unwrap();
        assert_eq!(wire, [0x08, 0, 0, 0, 5, 0, 0, 0, 7, 2]);
        wire[9] = 1;
        assert_eq!(
            read_client(&mut Cursor::new(wire.clone())).unwrap(),
            ClientMsg::Transform {
                track: 7,
                kind: Transform::DoviP81
            }
        );
        // A kind this side doesn't know is refused, not guessed at.
        wire[9] = 9;
        assert!(matches!(
            read_client(&mut Cursor::new(wire)),
            Err(Error::Malformed(_))
        ));
        assert_eq!(
            (FEATURE_SEEK_EXACT, FEATURE_DV_P81, FEATURE_AUDIO_PCM),
            (1, 2, 4)
        );
        assert_eq!(feature_of(Transform::DoviP81), FEATURE_DV_P81);
        assert_eq!(feature_of(Transform::AudioPcm), FEATURE_AUDIO_PCM);
        assert_eq!((FEATURE_PCM_CHANNELS, FEATURE_REREAD), (8, 16));
    }

    #[test]
    fn a_channel_cap_rides_after_its_kind() {
        let mut wire = Vec::new();
        write_client(
            &mut wire,
            &ClientMsg::Transform {
                track: 7,
                kind: Transform::AudioPcmMax(2),
            },
        )
        .unwrap();
        assert_eq!(wire, [0x08, 0, 0, 0, 6, 0, 0, 0, 7, 3, 2]);
        // Without its count, or with none, it is refused.
        let short = [0x08, 0, 0, 0, 5, 0, 0, 0, 7, 3];
        assert!(read_client(&mut Cursor::new(short.to_vec())).is_err());
        let zero = [0x08, 0, 0, 0, 6, 0, 0, 0, 7, 3, 0];
        assert!(matches!(
            read_client(&mut Cursor::new(zero.to_vec())),
            Err(Error::Malformed(_))
        ));
        // Both bits are needed: a server that decodes but can't mix down can't make it.
        let pcm = FEATURE_AUDIO_PCM;
        assert!(can_make(pcm, Transform::AudioPcm));
        assert!(!can_make(pcm, Transform::AudioPcmMax(2)));
        assert!(can_make(
            pcm | FEATURE_PCM_CHANNELS,
            Transform::AudioPcmMax(2)
        ));
        assert!(!can_make(FEATURE_PCM_CHANNELS, Transform::AudioPcmMax(2)));
    }

    #[test]
    fn oversized_and_broken_frames_are_refused() {
        // A length over the cap is refused before anything is allocated.
        let mut wire = vec![TAG_PACKET];
        wire.extend_from_slice(&(MAX_FRAME_LEN as u32 + 1).to_be_bytes());
        assert!(matches!(
            read_server(&mut Cursor::new(wire)),
            Err(Error::Malformed(_))
        ));
        // A packet shorter than its fixed header.
        let mut wire = vec![TAG_PACKET];
        wire.extend_from_slice(&3u32.to_be_bytes());
        wire.extend_from_slice(&[0, 0, 0]);
        assert!(matches!(
            read_server(&mut Cursor::new(wire)),
            Err(Error::Malformed(_))
        ));
        // An unknown message, and a manifest cut short.
        let mut wire = Vec::new();
        write_frame(&mut wire, 0x99, &[1, 2, 3]).unwrap();
        assert!(matches!(
            read_server(&mut Cursor::new(wire)),
            Err(Error::Malformed(_))
        ));
        let mut wire = Vec::new();
        write_frame(&mut wire, TAG_MANIFEST, &[0, 0, 0, 9, b'm']).unwrap();
        assert!(matches!(
            read_server(&mut Cursor::new(wire)),
            Err(Error::Malformed(_))
        ));
        // A frame that ends mid-way is the end of the stream (the connection dropped).
        let mut wire = Vec::new();
        write_server(&mut wire, &ServerMsg::Eof { gen: 1 }).unwrap();
        wire.pop();
        assert!(matches!(
            read_server(&mut Cursor::new(wire)),
            Err(Error::Eof)
        ));
        let big = Packet {
            track: 0,
            pts: Us::ZERO,
            dts: None,
            duration: None,
            key: true,
            data: vec![0; MAX_FRAME_LEN],
            pos: 0,
        };
        assert!(write_packet(&mut Vec::new(), 1, &big).is_err());
    }
}
