//! How the messages look in bytes. Nothing here may change for a message that exists: apps
//! and servers of different ages talk to each other. What is new comes last in its message,
//! and may be missing.

use super::*;
use crate::error::Result;
use crate::media::{AudioParams, Chapter, Codec, Color, Dovi, HdrStatic, Kind, Track, VideoParams};
use std::io::{IoSlice, Read, Write};

// What the client says.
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
const TAG_TELL_WEIGHT: u8 = 0x0e;
// What the server says.
const TAG_MANIFEST: u8 = 0x81;
const TAG_SEEK_OK: u8 = 0x82;
const TAG_PACKET: u8 = 0x83;
const TAG_EOF: u8 = 0x84;
const TAG_ERROR: u8 = 0x85;
const TAG_WAITING: u8 = 0x86;
const TAG_OUTAGE: u8 = 0x87;
const TAG_WEIGHT: u8 = 0x88;

/// gen u64, track u32, pts i64, dts i64, duration i64, pos u64, flags u8.
const PACKET_HEAD: usize = 8 + 4 + 8 + 8 + 8 + 8 + 1;

/// The codecs' numbers. PCM has its shape after its own, and any other its name.
const CODECS: [(u8, Codec); 19] = [
    (1, Codec::H264),
    (2, Codec::Hevc),
    (3, Codec::Av1),
    (4, Codec::Vp9),
    (5, Codec::Mpeg2),
    (10, Codec::Aac),
    (11, Codec::Ac3),
    (12, Codec::Eac3),
    (13, Codec::TrueHd),
    (14, Codec::Dts),
    (15, Codec::Flac),
    (16, Codec::Opus),
    (17, Codec::Vorbis),
    (18, Codec::Mp3),
    (30, Codec::Srt),
    (31, Codec::Ass),
    (32, Codec::WebVtt),
    (33, Codec::Pgs),
    (34, Codec::VobSub),
];
const CODEC_PCM: u8 = 19;
const CODEC_OTHER: u8 = 255;

/// Writes a message's payload.
#[derive(Default)]
struct Enc(Vec<u8>);

impl Enc {
    fn raw<const N: usize>(&mut self, b: [u8; N]) {
        self.0.extend_from_slice(&b);
    }
    fn u8(&mut self, v: u8) {
        self.raw([v]);
    }
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
    fn u16(&mut self, v: u16) {
        self.raw(v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.raw(v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.raw(v.to_be_bytes());
    }
    fn us(&mut self, v: Us) {
        self.raw(v.0.to_be_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.raw(v.to_be_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.raw(v.to_be_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    /// Eight yes-or-nos at most in one byte, the first in its lowest bit.
    fn flags(&mut self, flags: &[bool]) {
        let bit = |(i, &f): (usize, &bool)| u8::from(f) << i;
        self.u8(flags.iter().enumerate().map(bit).sum());
    }
    fn opt<T>(&mut self, v: Option<T>, write: impl FnOnce(&mut Self, T)) {
        self.bool(v.is_some());
        if let Some(v) = v {
            write(self, v);
        }
    }
    fn list<T>(&mut self, items: &[T], write: impl Fn(&mut Self, &T)) {
        self.u32(items.len() as u32);
        for item in items {
            write(self, item);
        }
    }

    fn codec(&mut self, c: &Codec) {
        match c {
            Codec::Pcm {
                bits,
                big_endian,
                float,
                signed,
            } => {
                self.u8(CODEC_PCM);
                self.u8(*bits);
                self.bool(*big_endian);
                self.bool(*float);
                self.bool(*signed);
            }
            Codec::Other(name) => {
                self.u8(CODEC_OTHER);
                self.str(name);
            }
            c => {
                let known = CODECS.iter().find(|(_, x)| x == c);
                self.u8(known.expect("every codec has a number").0);
            }
        }
    }

    fn track(&mut self, t: &Track) {
        self.u32(t.id);
        self.u8(match t.kind {
            Kind::Video => 1,
            Kind::Audio => 2,
            Kind::Subtitle => 3,
        });
        self.codec(&t.codec);
        self.str(&t.codec_id);
        self.bytes(&t.private);
        self.str(&t.language);
        self.str(&t.name);
        self.flags(&[t.default, t.forced, t.hearing_impaired, t.commentary]);
        self.opt(t.video.as_ref(), Enc::video);
        self.opt(t.audio.as_ref(), |e, a| {
            e.u32(a.sample_rate);
            e.u16(a.channels);
            e.u16(a.bits);
        });
    }

    fn video(&mut self, v: &VideoParams) {
        self.u32(v.width);
        self.u32(v.height);
        self.opt(v.display, |e, (w, h)| {
            e.u32(w);
            e.u32(h);
        });
        self.opt(v.fps, Enc::f64);
        self.raw([
            v.color.primaries,
            v.color.transfer,
            v.color.matrix,
            v.color.range,
        ]);
        self.opt(v.hdr, |e, h| {
            for (x, y) in h.primaries.into_iter().chain([h.white]) {
                e.f32(x);
                e.f32(y);
            }
            e.f32(h.max_luminance);
            e.f32(h.min_luminance);
            e.u16(h.max_cll);
            e.u16(h.max_fall);
        });
        self.opt(v.dovi, |e, d| {
            e.raw([d.version_major, d.version_minor, d.profile, d.level]);
            e.flags(&[d.rpu, d.el, d.bl]);
            e.u8(d.bl_compat_id);
        });
    }
}

/// Reads what `Enc` writes.
struct Dec<'a>(&'a [u8]);

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| Error::malformed("truncated core-stream frame"))?;
        self.0 = rest;
        Ok(head)
    }
    fn raw<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().expect("as long as asked"))
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.raw::<1>()?[0])
    }
    fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }
    fn u16(&mut self) -> Result<u16> {
        self.raw().map(u16::from_be_bytes)
    }
    fn u32(&mut self) -> Result<u32> {
        self.raw().map(u32::from_be_bytes)
    }
    fn u64(&mut self) -> Result<u64> {
        self.raw().map(u64::from_be_bytes)
    }
    fn us(&mut self) -> Result<Us> {
        self.raw().map(|b| Us(i64::from_be_bytes(b)))
    }
    fn f32(&mut self) -> Result<f32> {
        self.raw().map(f32::from_be_bytes)
    }
    fn f64(&mut self) -> Result<f64> {
        self.raw().map(f64::from_be_bytes)
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }
    fn str(&mut self) -> Result<String> {
        String::from_utf8(self.bytes()?.to_vec())
            .map_err(|_| Error::malformed("invalid utf-8 in core-stream frame"))
    }
    fn flags<const N: usize>(&mut self) -> Result<[bool; N]> {
        let b = self.u8()?;
        Ok(std::array::from_fn(|i| b >> i & 1 == 1))
    }
    fn opt<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        Ok(if self.bool()? {
            Some(read(self)?)
        } else {
            None
        })
    }
    /// Grows as items come: a damaged count reserves nothing.
    fn list<T>(&mut self, read: impl Fn(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.u32()?;
        (0..n).map(|_| read(self)).collect()
    }

    fn codec(&mut self) -> Result<Codec> {
        Ok(match self.u8()? {
            CODEC_PCM => Codec::Pcm {
                bits: self.u8()?,
                big_endian: self.bool()?,
                float: self.bool()?,
                signed: self.bool()?,
            },
            CODEC_OTHER => Codec::Other(self.str()?),
            n => match CODECS.into_iter().find(|c| c.0 == n) {
                Some((_, codec)) => codec,
                None => return Err(Error::malformed(format!("unknown codec tag {n}"))),
            },
        })
    }

    fn track(&mut self) -> Result<Track> {
        let id = self.u32()?;
        let kind = match self.u8()? {
            1 => Kind::Video,
            2 => Kind::Audio,
            3 => Kind::Subtitle,
            x => return Err(Error::malformed(format!("unknown track kind {x}"))),
        };
        let codec = self.codec()?;
        let codec_id = self.str()?;
        let private = self.bytes()?.into();
        let language = self.str()?;
        let name = self.str()?;
        let [default, forced, hearing_impaired, commentary] = self.flags()?;
        Ok(Track {
            id,
            kind,
            codec,
            codec_id,
            private,
            language,
            name,
            default,
            forced,
            hearing_impaired,
            commentary,
            video: self.opt(Dec::video)?,
            audio: self.opt(|d| {
                Ok(AudioParams {
                    sample_rate: d.u32()?,
                    channels: d.u16()?,
                    bits: d.u16()?,
                })
            })?,
        })
    }

    // The fields are read in the order they are written here.
    fn video(&mut self) -> Result<VideoParams> {
        Ok(VideoParams {
            width: self.u32()?,
            height: self.u32()?,
            display: self.opt(|d| Ok((d.u32()?, d.u32()?)))?,
            fps: self.opt(Dec::f64)?,
            color: Color {
                primaries: self.u8()?,
                transfer: self.u8()?,
                matrix: self.u8()?,
                range: self.u8()?,
            },
            hdr: self.opt(|d| {
                let mut xy = || Ok::<_, Error>((d.f32()?, d.f32()?));
                Ok(HdrStatic {
                    primaries: [xy()?, xy()?, xy()?],
                    white: xy()?,
                    max_luminance: d.f32()?,
                    min_luminance: d.f32()?,
                    max_cll: d.u16()?,
                    max_fall: d.u16()?,
                })
            })?,
            dovi: self.opt(|d| {
                let [version_major, version_minor, profile, level] = d.raw()?;
                let [rpu, el, bl] = d.flags()?;
                Ok(Dovi {
                    version_major,
                    version_minor,
                    profile,
                    level,
                    rpu,
                    el,
                    bl,
                    bl_compat_id: d.u8()?,
                })
            })?,
        })
    }
}

/// A frame's length, unless it is over the limit.
fn frame_len(len: usize) -> Result<usize> {
    if len > MAX_FRAME_LEN {
        return Err(Error::malformed(format!(
            "core-stream frame of {len} bytes is over the limit"
        )));
    }
    Ok(len)
}

fn frame_head(tag: u8, len: usize) -> Result<[u8; 5]> {
    let [a, b, c, d] = (frame_len(len)? as u32).to_be_bytes();
    Ok([tag, a, b, c, d])
}

fn write_frame(w: &mut impl Write, tag: u8, payload: &[u8]) -> Result<usize> {
    w.write_all(&frame_head(tag, payload.len())?)?;
    w.write_all(payload)?;
    Ok(5 + payload.len())
}

fn read_head(r: &mut impl Read) -> Result<(u8, usize)> {
    let mut head = [0; 5];
    r.read_exact(&mut head)?;
    let [tag, len @ ..] = head;
    Ok((tag, frame_len(u32::from_be_bytes(len) as usize)?))
}

fn read_body(r: &mut impl Read, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Writes one client message; returns the bytes it took on the wire. Doesn't flush.
pub fn write_client(w: &mut impl Write, msg: &ClientMsg) -> Result<usize> {
    let mut e = Enc::default();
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
            e.list(tracks, |e, id| e.u32(*id));
            TAG_SELECT
        }
        ClientMsg::Seek { gen, to } => {
            e.u64(*gen);
            e.us(*to);
            TAG_SEEK
        }
        ClientMsg::Scrub { gen, to } => {
            e.u64(*gen);
            e.us(*to);
            TAG_SCRUB
        }
        ClientMsg::SeekExact { gen, to } => {
            e.u64(*gen);
            e.us(*to);
            TAG_SEEK_EXACT
        }
        ClientMsg::HeadStartIdle(idle) => {
            e.bool(*idle);
            TAG_HEAD_START_IDLE
        }
        ClientMsg::ScrubHint { to } => {
            e.us(*to);
            TAG_SCRUB_HINT
        }
        ClientMsg::TellWaits => TAG_TELL_WAITS,
        ClientMsg::TellWeight => TAG_TELL_WEIGHT,
        ClientMsg::ViewerAt { at, moving } => {
            e.us(*at);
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
            e.us(*to);
            e.list(only, |e, id| e.u32(*id));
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
        TAG_OPEN => ClientMsg::Open {
            path: d.str()?,
            auth: d.str()?,
            attempt: match d.0 {
                [] => String::new(),
                _ => d.str()?,
            },
        },
        TAG_SELECT => ClientMsg::Select {
            tracks: d.list(Dec::u32)?,
        },
        TAG_SEEK => ClientMsg::Seek {
            gen: d.u64()?,
            to: d.us()?,
        },
        TAG_SCRUB => ClientMsg::Scrub {
            gen: d.u64()?,
            to: d.us()?,
        },
        TAG_SEEK_EXACT => ClientMsg::SeekExact {
            gen: d.u64()?,
            to: d.us()?,
        },
        TAG_HEAD_START_IDLE => ClientMsg::HeadStartIdle(d.bool()?),
        TAG_SCRUB_HINT => ClientMsg::ScrubHint { to: d.us()? },
        TAG_TELL_WAITS => ClientMsg::TellWaits,
        TAG_TELL_WEIGHT => ClientMsg::TellWeight,
        TAG_VIEWER_AT => ClientMsg::ViewerAt {
            at: d.us()?,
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
        TAG_REREAD => ClientMsg::Reread {
            gen: d.u64()?,
            to: d.us()?,
            only: d.list(Dec::u32)?,
            after: d.u64()?,
        },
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
    let mut e = Enc::default();
    let tag = match msg {
        ServerMsg::Manifest {
            info,
            keyframes,
            features,
        } => {
            e.str(info.container);
            e.opt(info.duration, Enc::us);
            e.bool(info.seekable);
            e.opt(info.title.as_deref(), Enc::str);
            e.list(&info.tracks, Enc::track);
            e.list(&info.chapters, |e, c| {
                e.us(c.start);
                e.str(&c.title);
            });
            e.list(keyframes, |e, k| e.us(*k));
            e.u32(*features);
            TAG_MANIFEST
        }
        ServerMsg::SeekOk {
            gen,
            keyframe,
            cache_miss,
        } => {
            e.u64(*gen);
            e.us(*keyframe);
            if *cache_miss {
                e.bool(true);
            }
            TAG_SEEK_OK
        }
        ServerMsg::Packet { gen, packet } => return write_packet(w, *gen, packet),
        ServerMsg::Waiting => TAG_WAITING,
        ServerMsg::Outage { saved } => {
            e.opt(*saved, Enc::us);
            TAG_OUTAGE
        }
        ServerMsg::Weight { bytes } => {
            e.list(bytes, |e, n| e.u32(*n));
            TAG_WEIGHT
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
    let mut e = Enc(Vec::with_capacity(5 + PACKET_HEAD));
    e.raw(frame_head(TAG_PACKET, len)?);
    e.u64(gen);
    e.u32(p.track);
    e.us(p.pts);
    e.us(p.dts.unwrap_or(Us::ZERO));
    e.us(p.duration.unwrap_or(Us::ZERO));
    e.u64(p.pos);
    e.flags(&[p.key, p.dts.is_some(), p.duration.is_some()]);
    let mut a: &[u8] = &e.0;
    let mut b: &[u8] = &p.data;
    while !a.is_empty() || !b.is_empty() {
        let wrote = if a.is_empty() {
            w.write(b)
        } else if b.is_empty() {
            w.write(a)
        } else {
            w.write_vectored(&[IoSlice::new(a), IoSlice::new(b)])
        };
        let n = match wrote {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            wrote => wrote?,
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
        let pts = d.us()?;
        let dts = d.us()?;
        let duration = d.us()?;
        let pos = d.u64()?;
        let [key, has_dts, has_duration] = d.flags()?;
        let packet = Packet {
            track,
            pts,
            dts: has_dts.then_some(dts),
            duration: has_duration.then_some(duration),
            key,
            data,
            pos,
        };
        return Ok((ServerMsg::Packet { gen, packet }, wire));
    }
    let buf = read_body(r, len)?;
    let mut d = Dec(&buf);
    let msg = match tag {
        TAG_MANIFEST => {
            let container = match d.str()?.as_str() {
                "matroska" => "matroska",
                "mp4" => "mp4",
                "core" => "core",
                _ => "unknown",
            };
            let duration = d.opt(Dec::us)?;
            let seekable = d.bool()?;
            let title = d.opt(Dec::str)?;
            let tracks = d.list(Dec::track)?;
            let chapters = d.list(|d| {
                Ok(Chapter {
                    start: d.us()?,
                    title: d.str()?,
                })
            })?;
            ServerMsg::Manifest {
                info: MediaInfo {
                    container,
                    duration,
                    tracks,
                    chapters,
                    title,
                    seekable,
                },
                keyframes: d.list(Dec::us)?,
                // Absent from a server that predates it.
                features: if d.0.len() >= 4 { d.u32()? } else { 0 },
            }
        }
        TAG_SEEK_OK => ServerMsg::SeekOk {
            gen: d.u64()?,
            keyframe: d.us()?,
            cache_miss: !d.0.is_empty() && d.bool()?,
        },
        TAG_WAITING => ServerMsg::Waiting,
        TAG_OUTAGE => ServerMsg::Outage {
            saved: d.opt(Dec::us)?,
        },
        TAG_WEIGHT => ServerMsg::Weight {
            bytes: d.list(Dec::u32)?,
        },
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
    use std::sync::Arc;

    /// Every other write is interrupted by a signal.
    struct Interrupted(Vec<u8>, bool);

    impl Write for Interrupted {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            self.0.write(&buf[..buf.len().min(7)])
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_packet_survives_interrupted_writes() {
        let p = Packet {
            track: 0,
            pts: Us::ZERO,
            dts: None,
            duration: None,
            key: true,
            data: (0..100).collect(),
            pos: 0,
        };
        let (mut plain, mut out) = (Vec::new(), Interrupted(Vec::new(), false));
        let n = write_packet(&mut plain, 1, &p).unwrap();
        assert_eq!(write_packet(&mut out, 1, &p).unwrap(), n);
        assert_eq!(out.0, plain);
    }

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
            ClientMsg::TellWeight,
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
            ServerMsg::Weight {
                bytes: vec![0, 12_000_000, u32::MAX],
            },
            ServerMsg::Weight { bytes: vec![] },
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
