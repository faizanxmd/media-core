//! A film cut into equal pieces, and which of them we hold.

use std::ops::Range;

/// One piece is 256 KiB: about a twentieth of a second of a 4K film.
pub const PIECE: u64 = 256 << 10;

pub type Piece = u32;

/// A yes/no for every piece of a film.
#[derive(Clone, Default)]
pub struct Held {
    words: Vec<u64>,
    len: Piece,
    count: Piece,
}

impl Held {
    pub fn none(len: Piece) -> Self {
        Held {
            words: vec![0; (len as usize).div_ceil(64)],
            len,
            count: 0,
        }
    }

    pub fn len(&self) -> Piece {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// How many pieces we hold.
    pub fn count(&self) -> Piece {
        self.count
    }

    pub fn has(&self, piece: Piece) -> bool {
        piece < self.len && self.words[piece as usize / 64] >> (piece % 64) & 1 == 1
    }

    /// The first piece we hold.
    pub fn first(&self) -> Option<Piece> {
        let w = self.words.iter().position(|w| *w != 0)?;
        Some(w as Piece * 64 + self.words[w].trailing_zeros())
    }

    pub fn has_all(&self, pieces: Range<Piece>) -> bool {
        self.next_missing(pieces).is_none()
    }

    pub fn add(&mut self, piece: Piece) {
        if piece < self.len && !self.has(piece) {
            self.words[piece as usize / 64] |= 1 << (piece % 64);
            self.count += 1;
        }
    }

    pub fn remove(&mut self, piece: Piece) {
        if self.has(piece) {
            self.words[piece as usize / 64] &= !(1 << (piece % 64));
            self.count -= 1;
        }
    }

    /// The first piece in the range that we do not hold.
    pub fn next_missing(&self, pieces: Range<Piece>) -> Option<Piece> {
        let end = pieces.end.min(self.len);
        let mut piece = pieces.start;
        while piece < end {
            // Skip 64 at a time over the parts we hold.
            let missing = !self.words[piece as usize / 64] >> (piece % 64);
            if missing != 0 {
                let found = piece + missing.trailing_zeros();
                return (found < end).then_some(found);
            }
            piece = (piece / 64 + 1) * 64;
        }
        None
    }

    /// The pieces we hold in this range, in order from either end.
    pub fn held_in(&self, pieces: Range<Piece>) -> impl DoubleEndedIterator<Item = Piece> + '_ {
        let (start, end) = (pieces.start, pieces.end.min(self.len));
        let words = start as usize / 64..(end as usize).div_ceil(64).max(start as usize / 64);
        words
            .filter(|&w| self.words[w] != 0)
            .flat_map(|w| (w as Piece * 64)..(w as Piece * 64 + 64))
            .filter(move |&p| p >= start && p < end && self.has(p))
    }
}
