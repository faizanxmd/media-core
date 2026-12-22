//! The Journal: what was decided for a film, why, and what went wrong, in words anyone can read.

use crate::planner::Why;
use std::collections::VecDeque;

/// Fetching for the same reason after a pause this long is a new line, not the same one.
const NEW_LINE_AFTER: f64 = 15.0;
const KEEP: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Something the viewer did.
    Viewer,
    /// Something the Planner decided.
    Decision,
    /// Something that happened to us.
    Trouble,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub number: u64,
    /// Seconds since the house opened.
    pub clock: f64,
    pub kind: Kind,
    pub text: String,
}

#[derive(Default)]
pub struct Journal {
    entries: VecDeque<Entry>,
    written: u64,
    last_fetched_for: [Option<f64>; Why::ALL.len()],
}

impl Journal {
    pub fn note(&mut self, clock: f64, kind: Kind, text: impl Into<String>) {
        if self.entries.len() == KEEP {
            self.entries.pop_front();
        }
        self.written += 1;
        self.entries.push_back(Entry {
            number: self.written,
            clock,
            kind,
            text: text.into(),
        });
    }

    /// Notes why fetching started, once per reason rather than once per order.
    pub fn fetching(&mut self, clock: f64, why: Why, in_hand: f64) {
        let last = &mut self.last_fetched_for[why as usize];
        let is_new = last.is_none_or(|t| clock - t > NEW_LINE_AFTER);
        *last = Some(clock);
        if !is_new {
            return;
        }
        let have = match in_hand {
            s if s.is_infinite() => "nobody watching".into(),
            s => format!("{} in hand", seconds(s)),
        };
        let what = match why {
            Why::Waiting => "someone is waiting for this",
            Why::OnScreen => "the next 10 s first",
            Why::Landing => "where the finger rests, so letting go is quick",
            Why::Soon => "the next 30 s",
            Why::Ready => "the page is open, so getting the start ready",
            Why::RoughPictures => "a scrub picture every 2 min",
            Why::CopyALittle => "keeping a copy going",
            Why::Reserve => "building the reserve, up to 2 min",
            Why::Pictures => "the scrub pictures in between",
            Why::Copy => "a copy",
            Why::Rest => "nothing urgent left, so the rest of the film",
        };
        self.note(clock, Kind::Decision, format!("{what} ({have})"));
    }

    /// The viewer moved: from here on, say again why we fetch.
    pub fn turn_page(&mut self) {
        self.last_fetched_for = Default::default();
    }

    /// The entries after number `after`, and how many of them are no longer kept.
    pub fn since(&self, after: u64) -> (impl Iterator<Item = &Entry>, u64) {
        let oldest = self.entries.front().map_or(self.written + 1, |e| e.number);
        let lost = oldest.saturating_sub(after.saturating_add(1));
        (self.entries.iter().filter(move |e| e.number > after), lost)
    }

    /// The number of the last entry written.
    pub fn written(&self) -> u64 {
        self.written
    }
}

/// "4.2 s", "48 s" or "12 min".
pub fn seconds(s: f64) -> String {
    match s {
        s if s < 10.0 => format!("{s:.1} s"),
        s if s < 120.0 => format!("{s:.0} s"),
        s => format!("{:.0} min", s / 60.0),
    }
}

/// A place in the film, like "1:04:30".
pub fn place(s: f64) -> String {
    let s = s as u64;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}
