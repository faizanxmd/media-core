//! Changing the sound or the subtitles while the film plays.

use super::Ctl;
use crate::player::select;
use crate::player::state::{lock, AudioWant};
use crate::player::{Event, Phase, SeekMode};
use shared::error::Error;
use shared::media::Kind;
use std::sync::atomic::Ordering;

impl Ctl {
    /// The TV turned the compressed sound down (or stopped taking it): decode it here, from
    /// where we are, rather than play on silent. Every track from now on is decoded here.
    pub(super) fn decode_instead(&mut self, e: Error) {
        // Handled here: the output's fault is no cause of a later error.
        self.core.report.fault(None);
        self.passthrough_refused = true;
        let mut prefs = self.core.opts.prefs.clone();
        prefs.passthrough = false;
        let p = self.core.platform.as_ref();
        let track = self
            .roles
            .audio
            .and_then(|id| self.info.track(id))
            .filter(|t| select::playable(t, p, &prefs))
            .cloned();
        match track {
            Some(track) => {
                self.core
                    .log(&format!("passthrough failed ({e}): decoding instead"));
                *lock(&self.core.audio_next) = Some(AudioWant {
                    track,
                    passthrough: false,
                });
                self.restart();
            }
            // Nothing here can play it: fail, so the app hands the film to a player that can.
            None => self.fail(e),
        }
    }

    pub(super) fn switch_audio(&mut self, id: shared::media::TrackId) {
        let Some(t) = self.info.track(id).filter(|t| t.kind == Kind::Audio) else {
            return;
        };
        if self.roles.audio == Some(id) {
            return;
        }
        let mut prefs = self.core.opts.prefs.clone();
        prefs.passthrough &= !self.passthrough_refused;
        // No lane to play it (the file had no sound at first), or no way to play this one
        // here: checked without making anything.
        let problem = if self.roles.audio.is_none() {
            Some(Error::unsupported("sound can't be played in this session"))
        } else if !select::playable(t, self.core.platform.as_ref(), &prefs) {
            Some(Error::unsupported(format!(
                "no way to play {} audio here",
                t.codec.label()
            )))
        } else {
            None
        };
        if let Some(e) = problem {
            self.core.emit(Event::from(&e));
            return;
        }
        // The lane builds it, after letting go of the old one.
        *lock(&self.core.audio_next) = Some(AudioWant {
            track: t.clone(),
            passthrough: prefs.passthrough,
        });
        self.roles.audio = Some(id);
        let at = self.position();
        if self.seamless_switch() {
            // The picture, its decoder and the clock go on. Only the sound starts again: the
            // source sends the new track alone from here, then the stream on from where it
            // was read; the lane joins it to the clock to the sample.
            self.core.audio.switch(id);
            self.audio_ended = false;
            self.audio_switching = true;
            self.core.audio_switch.fetch_add(1, Ordering::AcqRel);
            self.loader.reread(at, self.roles);
            self.core.stats().seamless_audio_switches += 1;
            self.core.log(&format!(
                "sound switch to track {id} at {at}: the picture plays on"
            ));
        } else {
            self.loader.roles(self.roles);
            self.seek(at, SeekMode::Exact);
        }
        self.core.emit(Event::TracksChanged {
            audio: self.roles.audio,
            subtitle: self.roles.subtitle,
        });
    }

    /// Whether a sound switch can leave the picture as it is: the source can send the new sound
    /// alone, and the film is playing (or paused) with its stream going, not seeking, scrubbing
    /// or failing.
    fn seamless_switch(&self) -> bool {
        self.can_reread
            && self.phase == Phase::Ready
            && !self.scrubbing
            && self.has_video()
            && self.loader_dead.is_none()
    }

    pub(super) fn switch_subtitle(&mut self, id: Option<shared::media::TrackId>) {
        if self.roles.subtitle == id {
            return;
        }
        if let Some(i) = id {
            if !self
                .info
                .track(i)
                .is_some_and(|t| t.kind == Kind::Subtitle && crate::subtitles::supported(&t.codec))
            {
                return;
            }
        }
        // Every subtitle track is loaded all along, so the lane switches on its own: it decodes
        // the new track's recent packets (to find the line on screen now) and carries on.
        self.roles.subtitle = id;
        lock(&self.core.cues).reset(id);
        self.core.emit(Event::TracksChanged {
            audio: self.roles.audio,
            subtitle: id,
        });
    }
}
