//! The Film Map: which bytes hold which second of the film.
//!
//! Films are uneven. A quiet scene may need 35 Mbps and a battle 95, so "two minutes ahead" is a
//! different number of bytes at every point. The map is what lets the Planner think in time.

use crate::pieces::{Held, Piece, PIECE};
use std::ops::Range;

/// A frame that can be shown on its own, as the film's own index knows it.
#[derive(Clone, Copy, Debug)]
pub struct KeyPicture {
    pub at: f64,
    /// Where playing from here starts to read.
    pub head: u64,
    /// Where the picture itself starts. How big it is, no index says.
    pub byte: u64,
}

pub struct FilmMap {
    pictures: Vec<KeyPicture>,
    bytes: u64,
    seconds: f64,
    /// Worked out once: the Planner asks for these all the time.
    previews: Vec<Range<Piece>>,
    /// Their numbers in the order they are fetched.
    in_turn: Vec<usize>,
    preview_pieces: Held,
    rough_pieces: Held,
}

/// The scrub bar gets one preview picture every ten seconds.
const PREVIEW_EVERY: f64 = 10.0;
/// Rough pictures are every twelfth preview: one every two minutes.
const ROUGH: usize = 12;
/// The order the previews are made in: across the whole film first, then the ones in between.
const STEPS: [usize; 4] = [ROUGH, ROUGH / 2, ROUGH / 4, 1];
/// A key picture is about as big as this much ordinary film. Whoever reads one that is bigger
/// asks for the rest.
const PICTURE: f64 = 0.25;
/// What a film without an index is taken to need, in megabits a second.
const UNKNOWN_MBPS: f64 = 60.0;

impl FilmMap {
    /// `scrub_pictures`: the ones on the scrub bar are still to be made.
    pub fn new(
        mut pictures: Vec<KeyPicture>,
        bytes: u64,
        seconds: f64,
        scrub_pictures: bool,
    ) -> Self {
        let mut furthest = 0;
        pictures.retain(|p| {
            let in_order = p.head >= furthest && p.byte < bytes && p.at < seconds;
            furthest = furthest.max(p.head);
            in_order
        });
        let mut map = FilmMap::without_index(bytes);
        if pictures.is_empty() {
            return map;
        }
        map.seconds = seconds;
        let size = map.picture() as u64 * PIECE;
        let mut last = None;
        let wanted = if scrub_pictures { seconds } else { 0.0 };
        for n in 0..(wanted / PREVIEW_EVERY).ceil() as usize {
            let i = nearest(&pictures, n as f64 * PREVIEW_EVERY);
            if last.replace(i) != Some(i) {
                let next = pictures.get(i + 1).map_or(bytes, |p| p.byte);
                let p = pictures[i];
                let end = (p.byte + size).min(next).max(p.byte + 1);
                // Finding a picture starts at `head`; one far from it is read by itself.
                let near = p.head <= p.byte && p.byte - p.head <= 4 * PIECE;
                map.previews
                    .push(pieces(if near { p.head } else { p.byte }..end));
            }
        }
        for (n, pieces) in map.previews.iter().enumerate() {
            for piece in pieces.clone() {
                map.preview_pieces.add(piece);
                if n % ROUGH == 0 {
                    map.rough_pieces.add(piece);
                }
            }
        }
        map.in_turn = rough_first(map.previews.len());
        map.pictures = pictures;
        map
    }

    /// For a film that doesn't say where its pictures are: it is read in order, at a guess.
    pub fn without_index(bytes: u64) -> Self {
        let len = bytes.div_ceil(PIECE) as Piece;
        FilmMap {
            pictures: vec![KeyPicture {
                at: 0.0,
                head: 0,
                byte: 0,
            }],
            bytes,
            seconds: bytes as f64 * 8.0 / 1e6 / UNKNOWN_MBPS,
            previews: Vec::new(),
            in_turn: Vec::new(),
            preview_pieces: Held::none(len),
            rough_pieces: Held::none(len),
        }
    }

    /// The film said where its pictures are.
    pub fn has_index(&self) -> bool {
        self.pictures.len() > 1
    }

    pub fn seconds(&self) -> f64 {
        self.seconds
    }

    pub fn pieces(&self) -> Piece {
        self.preview_pieces.len()
    }

    /// The pieces that hold the next `seconds` of film for someone reading at `byte`.
    pub fn ahead(&self, byte: u64, seconds: f64) -> Range<Piece> {
        let end = self.byte_at(self.time_at(byte) + seconds);
        pieces(byte.min(self.bytes)..end.max(byte.min(self.bytes)))
    }

    /// The pieces that hold the `seconds` of film before `byte`.
    pub fn behind(&self, byte: u64, seconds: f64) -> Range<Piece> {
        pieces(self.byte_at(self.time_at(byte) - seconds).min(byte)..byte.min(self.bytes))
    }

    /// How many seconds of film lie between a byte and a piece further on.
    pub fn seconds_between(&self, byte: u64, piece: Piece) -> f64 {
        (self.time_at(piece as u64 * PIECE) - self.time_at(byte)).max(0.0)
    }

    /// How fast the film must arrive from here on to keep up, in megabits a second.
    pub fn mbps(&self, byte: u64, seconds: f64) -> f64 {
        let from = self.time_at(byte);
        let to = (from + seconds).min(self.seconds);
        self.byte_at(to).saturating_sub(byte) as f64 * 8.0 / 1e6 / (to - from).max(1.0)
    }

    /// How many pieces a key picture takes, wherever it starts in the first one.
    pub fn picture(&self) -> Piece {
        let bytes = (self.bytes as f64 / self.seconds * PICTURE) as u64;
        (bytes.div_ceil(PIECE) + 1) as Piece
    }

    /// The pieces of every preview picture of the scrub bar, in order.
    pub fn previews(&self) -> &[Range<Piece>] {
        &self.previews
    }

    /// The previews in the order they are fetched, rough ones (true) across the whole film
    /// first. Each comes once.
    pub fn previews_in_turn(&self) -> impl Iterator<Item = (bool, &Range<Piece>)> {
        let turns = self.in_turn.iter();
        turns.map(|&n| (n % ROUGH == 0, &self.previews[n]))
    }

    /// Every piece a preview picture is in.
    pub fn preview_pieces(&self) -> &Held {
        &self.preview_pieces
    }

    pub fn is_preview(&self, piece: Piece) -> bool {
        self.preview_pieces.has(piece)
    }

    pub fn is_rough(&self, piece: Piece) -> bool {
        self.rough_pieces.has(piece)
    }

    /// The moment the film is at when its bytes have been read up to here.
    pub fn time_at(&self, byte: u64) -> f64 {
        if byte >= self.bytes {
            return self.seconds;
        }
        let i = self.pictures.partition_point(|p| p.head <= byte).max(1) - 1;
        let (here, (next_at, next_byte)) = (self.pictures[i], self.after(i));
        let share = byte.saturating_sub(here.head) as f64 / (next_byte - here.head).max(1) as f64;
        here.at + share * (next_at - here.at)
    }

    fn byte_at(&self, at: f64) -> u64 {
        if at >= self.seconds {
            return self.bytes;
        }
        let i = self.pictures.partition_point(|p| p.at <= at).max(1) - 1;
        let (here, (next_at, next_byte)) = (self.pictures[i], self.after(i));
        let share = ((at - here.at) / (next_at - here.at).max(0.001)).clamp(0.0, 1.0);
        here.head + (share * (next_byte - here.head) as f64) as u64
    }

    fn after(&self, i: usize) -> (f64, u64) {
        self.pictures
            .get(i + 1)
            .map_or((self.seconds, self.bytes), |p| (p.at, p.head))
    }
}

/// The numbers of `many` previews in the order they are made: a rough picture everywhere first.
pub fn rough_first(many: usize) -> Vec<usize> {
    let mut order = Vec::with_capacity(many);
    let mut taken = vec![false; many];
    for step in STEPS {
        for i in (0..many).step_by(step) {
            if !std::mem::replace(&mut taken[i], true) {
                order.push(i);
            }
        }
    }
    order
}

/// The pieces these bytes are in.
pub fn pieces(bytes: Range<u64>) -> Range<Piece> {
    (bytes.start / PIECE) as Piece..bytes.end.div_ceil(PIECE) as Piece
}

/// The key picture nearest a moment, the earlier of two as near: the one the strip shows there.
fn nearest(pictures: &[KeyPicture], at: f64) -> usize {
    let next = pictures.partition_point(|p| p.at < at);
    if next == 0 {
        return 0;
    }
    match pictures.get(next) {
        Some(p) if p.at - at < at - pictures[next - 1].at => next,
        _ => next - 1,
    }
}
