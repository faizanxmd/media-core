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

    /// Adds every piece in the range.
    pub fn add_all(&mut self, pieces: Range<Piece>) {
        let pieces = pieces.start..pieces.end.min(self.len);
        for w in words(&pieces) {
            let new = part(w, &pieces) & !self.words[w];
            self.words[w] |= new;
            self.count += new.count_ones();
        }
    }

    /// The pieces we hold in this range, in order from either end.
    pub fn held_in(&self, pieces: Range<Piece>) -> impl DoubleEndedIterator<Item = Piece> + '_ {
        self.held_but(pieces, &[])
    }

    /// The same, without what any of `others` (of the same film) holds.
    pub fn held_but<'a>(
        &'a self,
        pieces: Range<Piece>,
        others: &'a [&'a Held],
    ) -> impl DoubleEndedIterator<Item = Piece> + 'a {
        let pieces = pieces.start..pieces.end.min(self.len);
        words(&pieces).flat_map(move |w| {
            let held = self.words[w] & part(w, &pieces);
            let left = others.iter().fold(held, |left, o| left & !o.words[w]);
            Ones(left).map(move |bit| w as Piece * 64 + bit)
        })
    }
}

/// The words that hold these pieces.
fn words(pieces: &Range<Piece>) -> Range<usize> {
    if pieces.is_empty() {
        return 0..0;
    }
    pieces.start as usize / 64..(pieces.end as usize).div_ceil(64)
}

/// The part of word `w` that these pieces (which it holds some of) are in.
fn part(w: usize, pieces: &Range<Piece>) -> u64 {
    let first = w as Piece * 64;
    let from = pieces.start.saturating_sub(first);
    let after = (first + 64).saturating_sub(pieces.end);
    (!0 << from) & (!0 >> after)
}

/// Which bits are set, from either end.
struct Ones(u64);

impl Iterator for Ones {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let bit = (self.0 != 0).then(|| self.0.trailing_zeros())?;
        self.0 &= self.0 - 1;
        Some(bit)
    }
}

impl DoubleEndedIterator for Ones {
    fn next_back(&mut self) -> Option<u32> {
        let bit = (self.0 != 0).then(|| 63 - self.0.leading_zeros())?;
        self.0 &= !(1 << bit);
        Some(bit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_pieces_at_once_are_the_same_as_one_by_one() {
        let len = 200;
        let (mut held, mut other) = (Held::none(len), Held::none(len));
        (0..len).filter(|p| p % 3 != 0).for_each(|p| held.add(p));
        (0..len).filter(|p| p % 7 == 0).for_each(|p| other.add(p));
        let edges = [0, 1, 63, 64, 65, 127, 128, 199, 200, 201, 300];
        for start in edges {
            for end in edges {
                let one_by_one: Vec<Piece> = (start..end.min(len))
                    .filter(|&p| held.has(p) && !other.has(p))
                    .collect();
                let others = [&other];
                let but = || held.held_but(start..end, &others);
                assert_eq!(but().collect::<Vec<_>>(), one_by_one, "{start}..{end}");
                let mut back: Vec<_> = but().rev().collect();
                back.reverse();
                assert_eq!(back, one_by_one, "{start}..{end} from the back");

                let (mut all, mut each) = (held.clone(), held.clone());
                all.add_all(start..end);
                (start..end).for_each(|p| each.add(p));
                assert_eq!((all.words, all.count), (each.words, each.count));
            }
        }
    }
}
