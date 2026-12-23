//! Opening a film: its tracks and decoders are chosen and the threads started, afresh or from
//! a head start.

use super::{Ctl, StartKind};
use crate::platform::Platform;
use crate::player::head_start::{HeadStart, Warm};
use crate::player::loader::{self, LoaderControl, Primed, Roles};
use crate::player::select::{self, Prefs, VideoSetup};
use crate::player::state::{lock, Core, Msg};
use crate::player::{audio, subs, video, Event, Opened, Options, Phase, SeekMode};
use shared::bytes::Source;
use shared::container::Demuxer;
use shared::error::{Error, Result};
use shared::media::{Kind, MediaInfo, TrackId};
use shared::time::Us;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

/// The film as the player sees it: the container's tracks, and the subtitle files beside it.
pub(in crate::player) fn film_info(demux: &dyn Demuxer, opts: &Options) -> MediaInfo {
    let mut info = demux.info().clone();
    for (i, s) in opts.sidecars.iter().enumerate() {
        info.tracks
            .push(s.track(crate::subtitles::SIDECAR_BASE + i as u32));
    }
    info
}

/// The tracks playing starts with, chosen without making anything (as `open_with` chooses
/// them), and the subtitle tracks the loader reads.
pub(in crate::player) fn pick_tracks(
    info: &MediaInfo,
    p: &dyn Platform,
    prefs: &Prefs,
) -> (Roles, Vec<TrackId>) {
    let audio = select::pick_audio(info, p, prefs);
    let lang = audio
        .and_then(|id| info.track(id))
        .map(|t| t.language.clone());
    let roles = Roles {
        video: select::video_track(info, p),
        audio,
        subtitle: select::pick_subtitle(info, prefs, lang.as_deref()),
    };
    (roles, text_tracks(info))
}

/// Every subtitle track the player can show: all are loaded, for instant switching.
fn text_tracks(info: &MediaInfo) -> Vec<TrackId> {
    info.tracks
        .iter()
        .filter(|t| t.kind == Kind::Subtitle && crate::subtitles::supported(&t.codec))
        .map(|t| t.id)
        .collect()
}

/// Takes over a head start's session, waiting for it if it's still at work. Its seek and
/// packets come back for the first seek when it chose as the player does now.
pub(super) fn prepared(core: &Arc<Core>, pw: HeadStart) -> (Result<Ctl>, Option<Primed>) {
    let uri = pw.uri().to_string();
    let waited = Instant::now();
    match pw.take(|| core.stopping()) {
        None | Some(Err(Error::Cancelled)) => (Err(Error::Cancelled), None),
        Some(Ok(w)) => {
            let ms = waited.elapsed().as_millis();
            core.log(&format!("head start taken over (waited {ms} ms)"));
            let Warm {
                source,
                demux,
                roles,
                target,
                primed,
                early,
            } = w;
            if early {
                let n = primed.packets.len();
                core.log(&format!(
                    "head start handed over early ({n} packets loaded)"
                ));
            }
            match open_with(core, source, demux) {
                Ok(ctl) => {
                    core.stats().head_started = true;
                    core.stats().head_start_early = early;
                    let same = (ctl.roles.video, ctl.roles.audio) == (roles.video, roles.audio)
                        && ctl.clamp(core.opts.start_at) == target;
                    if !same {
                        core.log("head start chose otherwise: seeking again");
                    }
                    (Ok(ctl), same.then_some(primed))
                }
                Err(e) => (Err(e), None),
            }
        }
        // The network let it down: the film may open now.
        Some(Err(e)) if e.is_transient() => {
            core.log(&format!("head start failed ({e}): opening afresh"));
            (open(core, &uri), None)
        }
        Some(Err(e)) => (Err(e), None),
    }
}

pub(super) fn open(core: &Arc<Core>, uri: &str) -> Result<Ctl> {
    // `core://` (the server sends packets) or a file (we demux it).
    let (source, mut demux) = crate::source::open(uri, core.opts.http.clone())?;
    for line in select::adapt(demux.as_mut(), core.platform.as_ref(), &core.opts.prefs) {
        core.log(&line);
    }
    open_with(core, source, demux)
}

/// Chooses tracks and decoders for an opened film and starts the threads.
fn open_with(core: &Arc<Core>, source: Source, demux: Box<dyn Demuxer>) -> Result<Ctl> {
    *lock(&core.source) = Some(source);
    let info = Arc::new(film_info(demux.as_ref(), &core.opts));
    *lock(&core.duration) = info.duration;
    let p = core.platform.as_ref();
    let prefs = &core.opts.prefs;
    // Closed while the file was opening: make no decoders for a surface that may be gone.
    // Declared before the decoders, so it is let go of after them.
    let hw = core.take_hw().ok_or(Error::Cancelled)?;

    // A track that is there but can't play here fails the film, picture or sound: the app
    // then hands it to a player that may (ExoPlayer with its FFmpeg audio), at the same place.
    // Only a file without that kind of track at all plays without it.
    let video: Option<VideoSetup> = select::video(&info, p).transpose()?;
    let mut audio_id = select::pick_audio(&info, p, prefs);
    if audio_id.is_none() && info.of_kind(Kind::Audio).next().is_some() {
        return Err(Error::unsupported("no supported audio track"));
    }
    let audio_path = match audio_id.and_then(|id| info.track(id)) {
        Some(t) => match select::audio_path(t, p, prefs) {
            Ok(path) => Some(path),
            // Listed as playable, but its decoder wouldn't start: another track's may.
            Err(e) => {
                let other = info
                    .of_kind(Kind::Audio)
                    .filter(|o| o.id != t.id)
                    .find_map(|o| select::audio_path(o, p, prefs).ok().map(|a| (o.id, a)));
                let (id, path) = other.ok_or(e)?;
                audio_id = Some(id);
                Some(path)
            }
        },
        None => None,
    };
    if video.is_none() && audio_path.is_none() {
        return Err(Error::unsupported("nothing in this file can play here"));
    }
    let audio_lang = audio_id
        .and_then(|id| info.track(id))
        .map(|t| t.language.clone());
    let subtitle = select::pick_subtitle(&info, prefs, audio_lang.as_deref());
    lock(&core.cues).reset(subtitle);

    let roles = Roles {
        video: video.as_ref().map(|v| v.track),
        audio: audio_id,
        subtitle,
    };
    {
        let mut st = core.stats();
        if let Some(v) = &video {
            st.video_decoder = v.decoder.name();
            st.video_codec = v.label.clone();
        }
    }
    core.emit(Event::Opened(Opened {
        duration: info.duration,
        tracks: select::track_infos(&info, p, prefs),
        chapters: info.chapters.clone(),
        video: roles.video,
        audio: roles.audio,
        subtitle,
        keyframes: demux.keyframes().to_vec(),
    }));
    let keyframes = demux.keyframes().to_vec();
    let can_reread = demux.can_reread();
    let hints = demux.scrub_hints();

    let loader = Arc::new(LoaderControl::default());
    let (mut lanes, mut others) = (Vec::new(), Vec::new());
    // A panic in a thread becomes an error report; otherwise the player would hang silently.
    let spawn = |name: &str, report: fn(Error) -> Msg, f: Box<dyn FnOnce() + Send>| {
        let c = core.clone();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
                    c.send(report(Error::from_panic(p.as_ref())));
                }
            })
            .map_err(Error::Io)
    };
    {
        let (c, l) = (core.clone(), loader.clone());
        let texts = text_tracks(&info);
        others.push(spawn(
            "cp-loader",
            Msg::LoaderCrashed,
            Box::new(move || loader::run(c, demux, l, roles, texts)),
        )?);
    }
    if let Some(v) = video {
        let aspect = info
            .track(v.track)
            .and_then(|t| t.video.as_ref())
            .map_or(1.0, display_aspect);
        let (c, h) = (core.clone(), hw.share());
        lanes.push(spawn(
            "cp-video",
            |error| Msg::LaneCrashed {
                kind: Kind::Video,
                error,
            },
            Box::new(move || video::run(c, v, aspect, h)),
        )?);
    }
    if let Some(a) = audio_path {
        let (c, h) = (core.clone(), hw.share());
        lanes.push(spawn(
            "cp-audio",
            |error| Msg::LaneCrashed {
                kind: Kind::Audio,
                error,
            },
            Box::new(move || audio::run(c, a, h)),
        )?);
    }
    {
        let (c, i) = (core.clone(), info.clone());
        others.push(spawn(
            "cp-subs",
            |error| Msg::LaneCrashed {
                kind: Kind::Subtitle,
                error,
            },
            Box::new(move || subs::run(c, i)),
        )?);
    }
    Ok(Ctl {
        core: core.clone(),
        info,
        loader,
        hints,
        roles,
        lanes,
        others,
        phase: Phase::Opening,
        gen: 0,
        stream: 0,
        target: Us::ZERO,
        mode: SeekMode::Exact,
        start_kind: StartKind::Normal,
        rebuffering: false,
        rebuffers: 0,
        resumed_at: None,
        video_ready: None,
        audio_ready: false,
        audio_absent: false,
        audio_switching: false,
        loader_ended: false,
        video_ended: false,
        audio_ended: false,
        passthrough_refused: false,
        keyframes,
        can_reread,
        started_at: None,
        seek_at: Instant::now(),
        first_frame_done: false,
        stalls: VecDeque::new(),
        trouble: None,
        trouble_shown: false,
        late_shown: false,
        outage_shown: None,
        told_viewer: None,
        coming: None,
        loader_dead: None,
        dry_since: Instant::now(),
        scrubbing: false,
        scrub_in_flight: false,
        pending_scrub: None,
        scrub_at: Instant::now(),
        scrub_mark: 0,
        scrub_ms_sum: 0,
    })
}

/// Pixel aspect ratio of the picture as it should be shown.
fn display_aspect(v: &shared::media::VideoParams) -> f32 {
    match v.display {
        Some((dw, dh)) if v.width > 0 && v.height > 0 => {
            (dw as f32 / dh as f32) / (v.width as f32 / v.height as f32)
        }
        _ => 1.0,
    }
}
