//! One opened film: its demuxer, the sidecar sound files beside it, and the merge of their
//! packets into one stream.

use shared::bytes::Source;
use shared::container::{self, Demuxer, IndexedKeyframe};
use shared::media::{normalise_language, Kind, MediaInfo, Packet, Track, TrackId};
use shared::{Error, Result, Us};
use std::sync::Arc;

/// What every connection to a film is told first.
pub struct Manifest {
    pub info: MediaInfo,
    pub keyframes: Vec<Us>,
    /// The main track's keyframes with where their bytes are, from the film's index: for
    /// warming a cache ahead of a likely landing. Never sent; empty when the index can't say.
    pub index: Vec<IndexedKeyframe>,
}

impl Manifest {
    /// How many bytes of the file (`size` long) lie between each keyframe and the next. Empty
    /// when the index doesn't say.
    pub fn weight(&self, size: u64) -> Vec<u32> {
        if self.index.len() != self.keyframes.len() {
            return Vec::new();
        }
        let ends = self.index.iter().skip(1).map(|k| k.head).chain([size]);
        let stretches = self.index.iter().zip(ends);
        stretches
            .map(|(k, end)| u32::try_from(end.saturating_sub(k.head)).unwrap_or(u32::MAX))
            .collect()
    }
}

/// A sound track in a separate file beside the film (`Film.mc.en.stereo.m4a`), offered as
/// one more track of the film so a compatibility track needs no rewrite of the whole file.
struct Side {
    demux: Box<dyn Demuxer>,
    /// Its file's label (`SideFile::label`).
    file: String,
    /// The track's id inside its own file, and the id it has in the film's manifest.
    inner: TrackId,
    id: TrackId,
    on: bool,
    next: Option<Packet>,
    done: bool,
}

/// An opened film, ready to stream from wherever it is sought to.
pub struct Media {
    pub manifest: Arc<Manifest>,
    main: Box<dyn Demuxer>,
    main_ids: Vec<TrackId>,
    /// The film's own tracks selected now.
    main_sel: Vec<TrackId>,
    main_next: Option<Packet>,
    main_done: bool,
    sides: Vec<Side>,
    /// File position of the last packet from the film: sidecar packets share it, so the
    /// player's "skip what was already read" after a reconnect counts them in the same place.
    last_pos: u64,
    /// Never sought: reading starts at the very first packet.
    fresh: bool,
}

/// A sidecar's file, open.
pub struct SideFile {
    pub label: String,
    pub src: Source,
}

// 256 KiB read chunks: 4x fewer pread syscalls on 4K remuxes.
fn parse(src: Source) -> Result<Box<dyn Demuxer>> {
    container::open_with_chunk(src, 256 * 1024)
}

impl Media {
    /// Reads what a film is from `main`, and from the sidecars beside it.
    pub fn open(main: Source, side_files: &[SideFile]) -> Result<Media> {
        let main = parse(main)?;
        let mut info = main.info().clone();
        let keyframes = main.keyframes().to_vec();
        let index = main.keyframe_index();
        let main_ids: Vec<TrackId> = info.tracks.iter().map(|t| t.id).collect();
        let mut next_id = main_ids.iter().max().map_or(0, |m| m + 1);
        let mut sides = Vec::new();
        for f in side_files {
            // A broken sidecar never stops the film from playing.
            let Ok(first) = parse(f.src.clone()) else {
                continue;
            };
            let lang = f.label.split('.').next().unwrap_or("");
            let lang_ok =
                (2..=3).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_lowercase());
            let sounds: Vec<Track> = first.info().of_kind(Kind::Audio).cloned().collect();
            // Each sound track has a demuxer of its own, as each has its own read position.
            // The one that listed them serves the first, so most files are parsed once.
            let mut unused = Some(first);
            for t in sounds {
                let Some(mut demux) = unused.take().or_else(|| parse(f.src.clone()).ok()) else {
                    continue;
                };
                demux.select(&[t.id]);
                let mut track: Track = t.clone();
                track.id = next_id;
                track.default = false;
                if track.language.is_empty() && lang_ok {
                    track.language = normalise_language(lang);
                }
                if track.name.is_empty() {
                    track.name = f.label.clone();
                }
                info.tracks.push(track);
                sides.push(Side {
                    demux,
                    file: f.label.clone(),
                    inner: t.id,
                    id: next_id,
                    on: true,
                    next: None,
                    done: false,
                });
                next_id += 1;
            }
        }
        let manifest = Arc::new(Manifest {
            info,
            keyframes,
            index,
        });
        Ok(Media::at_start(manifest, main, main_ids, sides))
    }

    /// Every track on, at the very first packet.
    fn at_start(
        manifest: Arc<Manifest>,
        main: Box<dyn Demuxer>,
        main_ids: Vec<TrackId>,
        sides: Vec<Side>,
    ) -> Media {
        Media {
            manifest,
            main,
            main_sel: main_ids.clone(),
            main_ids,
            main_next: None,
            main_done: false,
            sides,
            last_pos: 0,
            fresh: true,
        }
    }

    /// A copy reading the same files opened again, sharing everything parsed, so it reads
    /// nothing to start. None when a container can't fork (a fragmented file).
    pub fn fork_onto(
        &self,
        main: Source,
        side_file: impl Fn(&str) -> Option<Source>,
    ) -> Option<Media> {
        let main = self.main.fork_onto(main)?;
        let mut sides = Vec::with_capacity(self.sides.len());
        for s in &self.sides {
            let mut demux = s.demux.fork_onto(side_file(&s.file)?)?;
            demux.select(&[s.inner]);
            sides.push(Side {
                demux,
                file: s.file.clone(),
                inner: s.inner,
                id: s.id,
                on: true,
                next: None,
                done: false,
            });
        }
        Some(Media::at_start(
            self.manifest.clone(),
            main,
            self.main_ids.clone(),
            sides,
        ))
    }

    /// Only these tracks are sent from now on.
    pub fn select(&mut self, tracks: &[TrackId]) {
        let main: Vec<TrackId> = tracks
            .iter()
            .copied()
            .filter(|t| self.main_ids.contains(t))
            .collect();
        self.main.select(&main);
        self.main_sel = main.clone();
        if let Some(p) = &self.main_next {
            if !main.contains(&p.track) {
                self.main_next = None;
            }
        }
        for s in &mut self.sides {
            s.on = tracks.contains(&s.id);
            if !s.on {
                s.next = None;
            }
        }
    }

    /// Moves to the keyframe at or before `to` (`Us::MIN`: the very start) and returns it.
    pub fn seek(&mut self, to: Us) -> Result<Us> {
        self.main_next = None;
        self.main_done = false;
        self.last_pos = 0;
        let kf = if self.fresh && to == Us::MIN {
            self.keyframe_at_start()
        } else if self.main_on() || self.sides.iter().all(|s| !s.on) {
            self.main.seek(to)?
        } else {
            to.max(Us::ZERO)
        };
        self.fresh = false;
        for s in &mut self.sides {
            s.next = None;
            s.done = false;
            if s.on {
                // Sound from where the picture starts (every sound packet is a keyframe).
                s.demux.seek(kf.max(Us::ZERO))?;
            }
        }
        Ok(kf)
    }

    /// A scrub's preview: the selected picture's keyframe at or before `to`, alone. The
    /// stream is left nowhere in particular: the next request is a seek or another scrub.
    pub fn scrub(&mut self, to: Us) -> Result<(Us, Option<Packet>)> {
        self.main_next = None;
        self.main_done = false;
        self.fresh = false;
        for s in &mut self.sides {
            s.next = None;
            s.done = false;
        }
        match self.video_track() {
            Some(v) => self.main.scrub_frame(to, v),
            None => Ok((to.max(Us::ZERO), None)),
        }
    }

    fn main_on(&self) -> bool {
        !self.main_sel.is_empty()
    }

    /// The film's picture track, when it is selected.
    pub fn video_track(&self) -> Option<TrackId> {
        if !self.main_on() {
            return None;
        }
        self.manifest
            .info
            .of_kind(Kind::Video)
            .map(|t| t.id)
            .find(|id| self.main_sel.contains(id))
    }

    fn keyframe_at_start(&self) -> Us {
        self.manifest
            .keyframes
            .first()
            .copied()
            .unwrap_or(Us::ZERO)
            .min(Us::ZERO)
    }

    /// The next packet, film and sidecars merged in time order, or `Error::Eof`.
    pub fn read(&mut self) -> Result<Packet> {
        loop {
            if self.main_on() && !self.main_done && self.main_next.is_none() {
                match self.main.read() {
                    Ok(p) => self.main_next = Some(p),
                    Err(Error::Eof) => self.main_done = true,
                    Err(e) => return Err(e),
                }
            }
            for s in &mut self.sides {
                if s.on && !s.done && s.next.is_none() {
                    match s.demux.read() {
                        Ok(mut p) if p.track == s.inner => {
                            p.track = s.id;
                            s.next = Some(p);
                        }
                        Ok(_) => {} // not ours: read again next time round
                        // A sidecar that breaks mid-way just ends; the film goes on.
                        Err(_) => s.done = true,
                    }
                }
            }
            let main_at = self.main_next.as_ref().map(|p| p.dts.unwrap_or(p.pts));
            let side = self
                .sides
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.next.as_ref().map(|p| (p.dts.unwrap_or(p.pts), i)))
                .filter(|(t, _)| main_at.is_none_or(|m| *t <= m))
                .min_by_key(|(t, _)| *t)
                .map(|(_, i)| i);
            if let Some(i) = side {
                let mut p = self.sides[i].next.take().expect("a sidecar packet");
                p.pos = if self.last_pos == 0 {
                    self.main_next.as_ref().map_or(0, |m| m.pos)
                } else {
                    self.last_pos
                };
                return Ok(p);
            }
            if let Some(p) = self.main_next.take() {
                self.last_pos = p.pos;
                return Ok(p);
            }
            let more =
                (self.main_on() && !self.main_done) || self.sides.iter().any(|s| s.on && !s.done);
            if !more {
                return Err(Error::Eof);
            }
        }
    }
}
