//! A film as big as a real one, made up as it is read: two hours at 45 Mbps is 40 GB, and
//! none of it is stored anywhere. The file is a real MKV with a real index at the end. Every
//! picture starts with real H.264 from the player's test clip, so thumbnails decode, and is
//! padded with filler (which decoders skip) to the size a film's picture has.

use shared::bytes::FileSource;
use shared::container;
use shared::media::Kind;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

/// Every picture that can be shown on its own starts a stretch this long.
pub const STRETCH: f64 = 2.0;
const FRAMES: usize = 48;
const SOUND_MS: u64 = 32;
/// The share of a stretch's bytes its first picture takes.
const KEY_SHARE: f64 = 0.12;

pub struct Film {
    pub seconds: f64,
    pub bytes: u64,
    head: Vec<u8>,
    /// Where each stretch starts, and where the last ends.
    starts: Vec<u64>,
    index: Vec<u8>,
    mbps: f64,
    /// The seconds of a scene that needs another rate, and that rate.
    battle: Option<(Range<f64>, f64)>,
    key: Vec<u8>,
    other: Vec<u8>,
    sound: Vec<u8>,
}

/// One block: its header, its real bytes, then `filler` bytes of padding.
struct Block<'a> {
    head: [u8; 13],
    real: &'a [u8],
    filler: usize,
}

impl Block<'_> {
    fn len(&self) -> usize {
        self.head.len() + self.real.len() + self.filler
    }
}

fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend(size8(body.len() as u64));
    out.extend(body);
    out
}

/// An element size, always 8 bytes long, so nothing moves when a number changes.
fn size8(n: u64) -> [u8; 8] {
    (n | 1 << 56).to_be_bytes()
}

fn number(id: &[u8], n: u64) -> Vec<u8> {
    element(id, &n.to_be_bytes())
}

impl Film {
    /// `clip` is the player's `clip.mkv`.
    pub fn new(clip: &Path, seconds: f64, mbps: f64) -> Film {
        Film::with_battle(clip, seconds, mbps, None)
    }

    /// `battle`: the seconds of a scene that needs another rate all through, and that rate.
    pub fn with_battle(
        clip: &Path,
        seconds: f64,
        mbps: f64,
        battle: Option<(Range<f64>, f64)>,
    ) -> Film {
        let src = Arc::new(FileSource::open(clip.to_str().unwrap()).unwrap());
        let mut d = container::open(src).unwrap();
        let info = d.info().clone();
        let video = info.of_kind(Kind::Video).next().unwrap().clone();
        let audio = info.of_kind(Kind::Audio).next().unwrap().id;
        let (mut key, mut other, mut sound) = (None, None, None);
        while key.is_none() || other.is_none() || sound.is_none() {
            let p = d.read().unwrap();
            if p.track == video.id {
                let slot = if p.key { &mut key } else { &mut other };
                slot.get_or_insert(p.data);
            } else if p.track == audio {
                sound.get_or_insert(p.data);
            }
        }
        let stretches = (seconds / STRETCH) as usize;
        let mut film = Film {
            seconds: stretches as f64 * STRETCH,
            bytes: 0,
            head: Vec::new(),
            starts: Vec::new(),
            index: Vec::new(),
            mbps,
            battle,
            key: key.unwrap(),
            other: other.unwrap(),
            sound: sound.unwrap(),
        };
        film.lay_out(stretches, &video.private);
        film
    }

    fn lay_out(&mut self, stretches: usize, private: &[u8]) {
        let ebml = element(
            &[0x1A, 0x45, 0xDF, 0xA3],
            &element(&[0x42, 0x82], b"matroska"),
        );
        let mut info = number(&[0x2A, 0xD7, 0xB1], 1_000_000);
        info.extend(element(
            &[0x44, 0x89],
            &(self.seconds * 1000.0).to_be_bytes(),
        ));
        let info = element(&[0x15, 0x49, 0xA9, 0x66], &info);
        let mut picture = number(&[0xD7], 1);
        picture.extend(number(&[0x73, 0xC5], 1));
        picture.extend(number(&[0x83], 1));
        picture.extend(element(&[0x86], b"V_MPEG4/ISO/AVC"));
        picture.extend(element(&[0x63, 0xA2], private));
        picture.extend(number(&[0x23, 0xE3, 0x83], 41_666_667));
        let mut size = number(&[0xB0], 96);
        size.extend(number(&[0xBA], 64));
        picture.extend(element(&[0xE0], &size));
        let mut sound = number(&[0xD7], 2);
        sound.extend(number(&[0x73, 0xC5], 2));
        sound.extend(number(&[0x83], 2));
        sound.extend(element(&[0x22, 0xB5, 0x9C], b"eng"));
        sound.extend(element(&[0x86], b"A_AC3"));
        let mut shape = element(&[0xB5], &48_000f64.to_be_bytes());
        shape.extend(number(&[0x9F], 2));
        sound.extend(element(&[0xE1], &shape));
        let mut tracks = element(&[0xAE], &picture);
        tracks.extend(element(&[0xAE], &sound));
        let tracks = element(&[0x16, 0x54, 0xAE, 0x6B], &tracks);

        // The list of what is where comes first, so its own size has to be known: always this.
        let list = |info_at: u64, tracks_at: u64, index_at: u64| {
            let entry = |id: &[u8], at: u64| {
                let mut e = element(&[0x53, 0xAB], id);
                e.extend(number(&[0x53, 0xAC], at));
                element(&[0x4D, 0xBB], &e)
            };
            let mut l = entry(&[0x15, 0x49, 0xA9, 0x66], info_at);
            l.extend(entry(&[0x16, 0x54, 0xAE, 0x6B], tracks_at));
            l.extend(entry(&[0x1C, 0x53, 0xBB, 0x6B], index_at));
            element(&[0x11, 0x4D, 0x9B, 0x74], &l)
        };
        let list_len = list(0, 0, 0).len() as u64;
        let segment = ebml.len() as u64 + 12;
        let first = segment + list_len + info.len() as u64 + tracks.len() as u64;

        let mut at = first;
        let mut cues = Vec::new();
        for s in 0..stretches {
            self.starts.push(at);
            let mut place = number(&[0xF7], 1);
            place.extend(number(&[0xF1], at - segment));
            // The first picture's block comes right after the stretch's time.
            place.extend(number(&[0xF0], 17));
            let mut cue = number(&[0xB3], (s as f64 * STRETCH * 1000.0) as u64);
            cue.extend(element(&[0xB7], &place));
            cues.extend(element(&[0xBB], &cue));
            at += 12 + 17 + self.blocks(s).iter().map(|b| b.len() as u64).sum::<u64>();
        }
        self.starts.push(at);
        self.index = element(&[0x1C, 0x53, 0xBB, 0x6B], &cues);
        self.bytes = at + self.index.len() as u64;

        self.head = ebml;
        self.head.extend([0x18, 0x53, 0x80, 0x67]);
        self.head.extend(size8(self.bytes - segment));
        self.head
            .extend(list(list_len, list_len + info.len() as u64, at - segment));
        self.head.extend(info);
        self.head.extend(tracks);
        assert_eq!(self.head.len() as u64, first);
    }

    /// Quiet scenes take less, battles more: from about 0.6 to 1.4 times the usual.
    fn swing(stretch: usize) -> f64 {
        let s = stretch as f64;
        1.0 + 0.25 * (s / 23.0).sin() + 0.15 * (s / 5.3).sin()
    }

    fn blocks(&self, stretch: usize) -> Vec<Block<'_>> {
        let battle = self.battle.as_ref();
        let battle = battle.filter(|b| b.0.contains(&(stretch as f64 * STRETCH)));
        let mbps = battle.map_or(self.mbps * Film::swing(stretch), |b| b.1);
        let total = mbps * 1e6 / 8.0 * STRETCH;
        let key = (total * KEY_SHARE) as usize;
        let rest = (total * (1.0 - KEY_SHARE)) as usize / (FRAMES - 1);
        let from = (stretch as f64 * STRETCH * 1000.0) as u64;
        let mut next_sound = from.div_ceil(SOUND_MS) * SOUND_MS;
        let mut out = Vec::with_capacity(FRAMES * 3);
        for f in 0..FRAMES {
            let (real, size) = if f == 0 {
                (&self.key[..], key)
            } else {
                (&self.other[..], rest)
            };
            let filler = size.saturating_sub(real.len()).max(16);
            let ms = (f as u64 * 1000) / 24;
            out.push(block(1, ms as i16, f == 0, real, filler));
            let until = from + ((f as u64 + 1) * 1000) / 24;
            while next_sound < until {
                out.push(block(2, (next_sound - from) as i16, true, &self.sound, 0));
                next_sound += SOUND_MS;
            }
        }
        out
    }

    /// The film's bytes at `offset`. Everything past the end is left alone.
    pub fn fill(&self, offset: u64, buf: &mut [u8]) {
        let mut at = offset;
        let mut out = buf;
        while !out.is_empty() && at < self.bytes {
            let n = if at < self.head.len() as u64 {
                copy(&self.head, at, out)
            } else if at >= *self.starts.last().unwrap() {
                copy(&self.index, at - self.starts.last().unwrap(), out)
            } else {
                let s = self.starts.partition_point(|&x| x <= at) - 1;
                self.fill_stretch(s, at - self.starts[s], out)
            };
            at += n as u64;
            out = &mut out[n..];
        }
    }

    fn fill_stretch(&self, s: usize, mut at: u64, out: &mut [u8]) -> usize {
        let len = self.starts[s + 1] - self.starts[s];
        let mut head = vec![0x1F, 0x43, 0xB6, 0x75];
        head.extend(size8(len - 12));
        head.extend(number(&[0xE7], (s as f64 * STRETCH * 1000.0) as u64));
        assert_eq!(head.len(), 29);
        if at < 29 {
            return copy(&head, at, out);
        }
        at -= 29;
        let mut done = 0;
        for b in self.blocks(s) {
            if at >= b.len() as u64 {
                at -= b.len() as u64;
                continue;
            }
            let (h, r) = (b.head.len() as u64, b.real.len() as u64);
            while done < out.len() && at < b.len() as u64 {
                let to = &mut out[done..];
                let n = if at < h {
                    copy(&b.head, at, to)
                } else if at < h + r {
                    copy(b.real, at - h, to)
                } else {
                    filler(b.filler, (at - h - r) as usize, to)
                };
                at += n as u64;
                done += n;
            }
            if done == out.len() {
                break;
            }
            at = 0;
        }
        done
    }
}

fn block(track: u8, ms: i16, key: bool, real: &[u8], filler: usize) -> Block<'_> {
    let mut head = [0u8; 13];
    head[0] = 0xA3;
    head[1..9].copy_from_slice(&size8((4 + real.len() + filler) as u64));
    head[9] = 0x80 | track;
    head[10..12].copy_from_slice(&ms.to_be_bytes());
    head[12] = if key { 0x80 } else { 0 };
    Block { head, real, filler }
}

/// A filler unit of `len` bytes in all: its length, its type, padding, and the closing bit.
fn filler(len: usize, at: usize, out: &mut [u8]) -> usize {
    let n = out.len().min(len - at);
    out[..n].fill(0xFF);
    let mut head = [0u8; 5];
    head[..4].copy_from_slice(&(len as u32 - 4).to_be_bytes());
    head[4] = 12;
    for (i, b) in head.iter().enumerate().skip(at) {
        if i - at < n {
            out[i - at] = *b;
        }
    }
    if at + n == len {
        out[n - 1] = 0x80;
    }
    n
}

fn copy(from: &[u8], at: u64, to: &mut [u8]) -> usize {
    let from = &from[at as usize..];
    let n = from.len().min(to.len());
    to[..n].copy_from_slice(&from[..n]);
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::bytes::ByteSource;
    use shared::error::{Error, Result};
    use shared::time::Us;

    struct Made(Film);

    impl ByteSource for Made {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            let n = (self.0.bytes.saturating_sub(offset)).min(buf.len() as u64) as usize;
            self.0.fill(offset, &mut buf[..n]);
            Ok(n)
        }
        fn len(&self) -> Option<u64> {
            Some(self.0.bytes)
        }
    }

    fn film(seconds: f64) -> Film {
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/tests/data/clip.mkv");
        Film::new(&clip, seconds, 45.0)
    }

    #[test]
    fn any_part_reads_the_same_as_the_whole() {
        let f = film(6.0);
        let mut whole = vec![0u8; f.bytes as usize];
        f.fill(0, &mut whole);
        let mut at = 0usize;
        for n in 1..4000usize {
            let len = (n * 7919) % 70_000 + 1;
            let len = len.min(whole.len() - at);
            let mut part = vec![0u8; len];
            f.fill(at as u64, &mut part);
            assert!(part == whole[at..at + len], "{at}+{len}");
            at = (at + n * 104_729) % whole.len();
        }
    }

    #[test]
    fn the_player_reads_it_as_a_two_hour_film() {
        let f = film(7200.0);
        assert!((38..43).contains(&(f.bytes / 1_000_000_000)), "{}", f.bytes);
        let mut d = container::open(Arc::new(Made(f))).unwrap();
        assert_eq!(d.info().duration, Some(Us(7_200_000_000)));
        assert_eq!(d.keyframes().len(), 3600);
        let video = d.info().of_kind(Kind::Video).next().unwrap().id;
        for to in [0i64, 1_999, 3_600_500, 7_198_000] {
            let at = d.seek(Us(to * 1000)).unwrap();
            assert_eq!(at.0, to / 2000 * 2_000_000);
            // Every picture and sound from there on comes, in order and on time.
            let (mut pictures, mut sounds) = (Vec::new(), Vec::new());
            while pictures.len() < 100 {
                match d.read() {
                    Ok(p) if p.track == video => pictures.push((p.pts.0, p.key)),
                    Ok(p) => sounds.push(p.pts.0),
                    Err(Error::Eof) => break,
                    Err(e) => panic!("{e:?}"),
                }
            }
            assert_eq!(pictures[0], (at.0, true));
            assert!(pictures.len() >= 48);
            let steps = |t: &[i64]| t.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>();
            let p: Vec<i64> = pictures.iter().map(|p| p.0).collect();
            assert!(
                steps(&p).iter().all(|s| (41_000..=42_000).contains(s)),
                "{:?}",
                steps(&p)
            );
            assert!(
                steps(&sounds).iter().all(|s| *s == 32_000),
                "{:?}",
                steps(&sounds)
            );
        }
    }
}
