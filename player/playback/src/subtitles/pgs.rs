//! Blu-ray picture subtitles (PGS, "HDMV presentation graphics").
//!
//! A packet holds segments: a composition (PCS) saying which objects show where, palettes
//! (PDS), run-length coded objects (ODS, possibly split over several segments), windows (WDS),
//! and an END that makes the set take effect. Objects and palettes persist within an epoch, so
//! a later composition may reuse them.

use super::{Bitmap, Body, Cue, Decoder, Item};
use shared::media::Packet;
use shared::time::Us;
use std::collections::HashMap;
use std::sync::Arc;

const PDS: u8 = 0x14;
const ODS: u8 = 0x15;
const PCS: u8 = 0x16;
const WDS: u8 = 0x17;
const END: u8 = 0x80;

#[derive(Default)]
struct Object {
    width: u16,
    height: u16,
    /// Expected RLE length, from the first fragment.
    len: usize,
    rle: Vec<u8>,
}

struct Placement {
    object: u16,
    x: u16,
    y: u16,
    crop: Option<(u16, u16, u16, u16)>,
}

#[derive(Default)]
pub struct Pgs {
    canvas: (u16, u16),
    palette_id: u8,
    palettes: HashMap<u8, [u32; 256]>,
    objects: HashMap<u16, Object>,
    shown: Vec<Placement>,
}

impl Decoder for Pgs {
    fn decode(&mut self, p: &Packet) -> Vec<Item> {
        let mut out = Vec::new();
        let d = &p.data;
        let mut i = 0;
        while i + 3 <= d.len() {
            let kind = d[i];
            let len = u16::from_be_bytes([d[i + 1], d[i + 2]]) as usize;
            let Some(seg) = d.get(i + 3..i + 3 + len) else {
                break;
            };
            i += 3 + len;
            match kind {
                PCS => self.composition(seg),
                PDS => self.palette(seg),
                ODS => self.object(seg),
                WDS => {}
                END => out.extend(self.end(p.pts)),
                _ => {}
            }
        }
        out
    }
}

const MAX_RLE: usize = 16 << 20;

impl Pgs {
    fn composition(&mut self, s: &[u8]) {
        if s.len() < 11 {
            return;
        }
        self.canvas = (
            u16::from_be_bytes([s[0], s[1]]),
            u16::from_be_bytes([s[2], s[3]]),
        );
        let state = s[7];
        if state & 0x80 != 0 {
            // Epoch start: everything before is forgotten.
            self.objects.clear();
            self.palettes.clear();
        }
        self.palette_id = s[9];
        let count = s[10] as usize;
        let mut shown = Vec::with_capacity(count);
        let mut p = 11;
        for _ in 0..count {
            let Some(o) = s.get(p..p + 8) else { break };
            let cropped = o[3] & 0x80 != 0;
            let mut pl = Placement {
                object: u16::from_be_bytes([o[0], o[1]]),
                x: u16::from_be_bytes([o[4], o[5]]),
                y: u16::from_be_bytes([o[6], o[7]]),
                crop: None,
            };
            p += 8;
            if cropped {
                let Some(c) = s.get(p..p + 8) else { break };
                pl.crop = Some((
                    u16::from_be_bytes([c[0], c[1]]),
                    u16::from_be_bytes([c[2], c[3]]),
                    u16::from_be_bytes([c[4], c[5]]),
                    u16::from_be_bytes([c[6], c[7]]),
                ));
                p += 8;
            }
            shown.push(pl);
        }
        self.shown = shown;
    }

    fn palette(&mut self, s: &[u8]) {
        if s.len() < 2 {
            return;
        }
        let pal = self.palettes.entry(s[0]).or_insert([0u32; 256]);
        for e in s[2..].as_chunks::<5>().0 {
            pal[e[0] as usize] = ycbcra_to_argb(e[1], e[2], e[3], e[4]);
        }
    }

    fn object(&mut self, s: &[u8]) {
        if s.len() < 4 {
            return;
        }
        let id = u16::from_be_bytes([s[0], s[1]]);
        let seq = s[3];
        if seq & 0x80 != 0 {
            // First fragment: length (3 bytes, counts width and height too), width, height.
            if s.len() < 11 {
                return;
            }
            let len =
                ((s[4] as usize) << 16 | (s[5] as usize) << 8 | s[6] as usize).saturating_sub(4);
            let o = Object {
                width: u16::from_be_bytes([s[7], s[8]]),
                height: u16::from_be_bytes([s[9], s[10]]),
                len,
                rle: s[11..].to_vec(),
            };
            self.objects.insert(id, o);
        } else if let Some(o) = self.objects.get_mut(&id) {
            // A 4K picture's runs fit in 16 MB; a stream of fragments past that is corrupt.
            if o.rle.len() + s.len() <= MAX_RLE {
                o.rle.extend_from_slice(&s[4..]);
            }
        }
    }

    fn end(&mut self, pts: Us) -> Vec<Item> {
        let mut out = vec![Item::Clear(pts)];
        let Some(pal) = self.palettes.get(&self.palette_id) else {
            return out;
        };
        for pl in &self.shown {
            let Some(o) = self.objects.get(&pl.object) else {
                continue;
            };
            // Real subtitle pictures fit a 4K frame; anything bigger is corrupt (and up to 17 GB).
            if o.width == 0
                || o.height == 0
                || o.width > 4096
                || o.height > 2304
                || o.rle.len() < o.len.min(1)
            {
                continue;
            }
            let mut argb = decode_rle(&o.rle, o.width as usize, o.height as usize, pal);
            let (x, y, mut w, mut h) = (pl.x as u32, pl.y as u32, o.width as u32, o.height as u32);
            if let Some((cx, cy, cw, ch)) = pl.crop {
                let (cx, cy) = (cx.min(o.width) as usize, cy.min(o.height) as usize);
                let cw = (cw as usize).min(o.width as usize - cx);
                let ch = (ch as usize).min(o.height as usize - cy);
                let mut c = Vec::with_capacity(cw * ch);
                for row in cy..cy + ch {
                    let at = row * o.width as usize + cx;
                    c.extend_from_slice(&argb[at..at + cw]);
                }
                argb = c;
                w = cw as u32;
                h = ch as u32;
            }
            out.push(Item::Cue(Cue {
                start: pts,
                end: Us::MAX,
                body: Body::Bitmap(Arc::new(Bitmap {
                    x,
                    y,
                    width: w,
                    height: h,
                    canvas_width: self.canvas.0 as u32,
                    canvas_height: self.canvas.1 as u32,
                    argb,
                })),
            }));
        }
        out
    }
}

/// BT.709 limited-range YCbCr + alpha to ARGB (not premultiplied, as Android's Color ints are).
fn ycbcra_to_argb(y: u8, cr: u8, cb: u8, a: u8) -> u32 {
    let y = (y as f32 - 16.0) * 255.0 / 219.0;
    let cb = (cb as f32 - 128.0) * 255.0 / 224.0;
    let cr = (cr as f32 - 128.0) * 255.0 / 224.0;
    let r = y + 1.5748 * cr;
    let g = y - 0.1873 * cb - 0.4681 * cr;
    let b = y + 1.8556 * cb;
    let c = |v: f32| (v.clamp(0.0, 255.0).round() as u32) & 0xFF;
    (a as u32) << 24 | c(r) << 16 | c(g) << 8 | c(b)
}

fn decode_rle(rle: &[u8], w: usize, h: usize, pal: &[u32; 256]) -> Vec<u32> {
    let mut px = vec![0u32; w * h];
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    let mut put = |x: &mut usize, y: usize, n: usize, c: u8| {
        if y >= h {
            return;
        }
        let end = (*x + n).min(w);
        let color = pal[c as usize];
        if *x < end {
            px[y * w + *x..y * w + end].fill(color);
        }
        *x += n;
    };
    while i < rle.len() && y < h {
        let b = rle[i];
        i += 1;
        if b != 0 {
            put(&mut x, y, 1, b);
            continue;
        }
        let Some(&f) = rle.get(i) else { break };
        i += 1;
        match f & 0xC0 {
            _ if f == 0 => {
                x = 0;
                y += 1;
            }
            0x00 => put(&mut x, y, (f & 0x3F) as usize, 0),
            0x40 => {
                let n = ((f & 0x3F) as usize) << 8 | *rle.get(i).unwrap_or(&0) as usize;
                i += 1;
                put(&mut x, y, n, 0);
            }
            0x80 => {
                let c = *rle.get(i).unwrap_or(&0);
                i += 1;
                put(&mut x, y, (f & 0x3F) as usize, c);
            }
            _ => {
                let n = ((f & 0x3F) as usize) << 8 | *rle.get(i).unwrap_or(&0) as usize;
                let c = *rle.get(i + 1).unwrap_or(&0);
                i += 2;
                put(&mut x, y, n, c);
            }
        }
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rle_runs_and_lines() {
        let mut pal = [0u32; 256];
        pal[1] = 0xFF00_0001;
        pal[2] = 0xFF00_0002;
        // Row 0: 1 pixel of 1, 3 of colour 0 (short run), 2 of colour 2; row 1: 4 of colour 1.
        let rle = [1, 0, 3, 0, 0x82, 2, 0, 0, 0, 0x84, 1, 0, 0];
        let px = decode_rle(&rle, 6, 2, &pal);
        assert_eq!(&px[..6], &[pal[1], 0, 0, 0, pal[2], pal[2]]);
        assert_eq!(&px[6..10], &[pal[1]; 4]);
    }

    #[test]
    fn white_is_white() {
        assert_eq!(ycbcra_to_argb(235, 128, 128, 255), 0xFFFF_FFFF);
        assert_eq!(ycbcra_to_argb(16, 128, 128, 0) >> 24, 0);
    }
}
