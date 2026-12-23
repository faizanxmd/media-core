//! Choosing tracks and the way each one is decoded.

use super::state::AudioPath;
use super::TrackInfo;
use crate::decoding::audio::{audio_options, AudioOption};
use crate::decoding::{self, build_filters, Filter, FilterKind};
use crate::platform::{AudioFormat, Platform, VideoDecoder};
use shared::codec::{pcm_params, RefCheck, Transform};
use shared::container::Demuxer;
use shared::error::{Error, Result};
use shared::media::{Kind, MediaInfo, Track, TrackId};

#[derive(Clone, Debug)]
pub struct Prefs {
    /// Audio languages in order of preference ("en", "hi"). Empty: the file's default.
    pub audio_languages: Vec<String>,
    /// Subtitle languages; with `subtitles_on` false, only forced subtitles in these show.
    pub subtitle_languages: Vec<String>,
    pub subtitles_on: bool,
    /// Subtitles neither turned on nor off (a first open): the file's default subtitle track
    /// shows, as other players do. Turned off, they stay off.
    pub default_subtitles: bool,
    /// Prefer sending Dolby and DTS to the TV over decoding them here.
    pub passthrough: bool,
    /// Prefer the SDH (hearing impaired) subtitle track.
    pub sdh: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            audio_languages: vec!["en".into()],
            subtitle_languages: vec!["en".into()],
            subtitles_on: false,
            default_subtitles: false,
            passthrough: true,
            sdh: false,
        }
    }
}

pub(super) struct VideoSetup {
    pub track: TrackId,
    pub decoder: Box<dyn VideoDecoder>,
    pub filters: Vec<Box<dyn Filter>>,
    pub refs: Option<RefCheck>,
    pub label: String,
    /// What the decoder was made for: a failed one is replaced with another of the same.
    pub cfg: decoding::DecoderConfig,
}

/// The main video track: the file's default, or its first.
fn main_video(info: &MediaInfo) -> Option<&Track> {
    info.of_kind(Kind::Video)
        .find(|t| t.default)
        .or_else(|| info.of_kind(Kind::Video).next())
}

/// The main video track when this device can decode it, found without making a decoder
/// (`video` makes one, for the same track).
pub(super) fn video_track(info: &MediaInfo, p: &dyn Platform) -> Option<TrackId> {
    let t = main_video(info)?;
    let ok = decoding::options(t).is_ok_and(|o| o.iter().any(|c| p.supports(c)));
    ok.then_some(t.id)
}

/// The main video track with the best decoder the device has for it.
pub(super) fn video(info: &MediaInfo, p: &dyn Platform) -> Option<Result<VideoSetup>> {
    let t = main_video(info)?;
    let options = match decoding::options(t) {
        Ok(o) => o,
        Err(e) => return Some(Err(e)),
    };
    for cfg in options {
        if !p.supports(&cfg) {
            continue;
        }
        if let Some(decoder) = p.video_decoder(&cfg) {
            return Some(Ok(VideoSetup {
                track: t.id,
                decoder,
                filters: build_filters(&cfg.filters),
                refs: cfg.refs,
                label: cfg.label.clone(),
                cfg,
            }));
        }
    }
    Some(Err(Error::unsupported(format!(
        "no decoder on this device for {}",
        t.codec.label()
    ))))
}

/// How the source should decode sound to PCM for `p`: capped at the channels its output
/// plays when that is fewer than 7.1 and the source can mix down, else as it is (an older
/// server: the output mixes down itself, as before).
fn pcm_transform(demux: &dyn Demuxer, p: &dyn Platform) -> Transform {
    let n = match p.max_pcm_channels() {
        0 | 8.. => return Transform::AudioPcm,
        6 | 7 => 6,
        _ => 2,
    };
    let capped = Transform::AudioPcmMax(n);
    if demux.can_transform(capped) {
        capped
    } else {
        Transform::AudioPcm
    }
}

/// What the source should change on its side before tracks are chosen, so this device can
/// play them (only a `core://` server can): Dolby Vision 7 as 8.1 where the device's best
/// way would otherwise be converting here, and sound it can't play as PCM. Tracks it plays as
/// they are stay untouched. Returns a log line per change asked.
pub(super) fn adapt(demux: &mut dyn Demuxer, p: &dyn Platform, prefs: &Prefs) -> Vec<String> {
    let mut asks: Vec<(TrackId, Transform, String)> = Vec::new();
    let info = demux.info();
    if let Some(t) = main_video(info) {
        let best = decoding::options(t)
            .ok()
            .and_then(|o| o.into_iter().find(|c| p.supports(c)));
        let local = best.is_some_and(|c| {
            c.filters
                .iter()
                .any(|f| matches!(f, FilterKind::DoviP7ToP81 { .. }))
        });
        if local && Transform::DoviP81.applies(t) && demux.can_transform(Transform::DoviP81) {
            asks.push((
                t.id,
                Transform::DoviP81,
                format!("track {}: Dolby Vision 7 sent as 8.1 by the server", t.id),
            ));
        }
    }
    if demux.can_transform(Transform::AudioPcm) {
        let pcm_kind = pcm_transform(demux, p);
        for t in info.of_kind(Kind::Audio) {
            if playable(t, p, prefs) || !Transform::AudioPcm.applies(t) {
                continue;
            }
            // Mixed down on the server only when it would send more channels than are heard.
            let kind = match pcm_kind {
                Transform::AudioPcmMax(n) => {
                    let all = pcm_params(&t.audio.clone().unwrap_or_default());
                    if all.channels > n {
                        pcm_kind
                    } else {
                        Transform::AudioPcm
                    }
                }
                k => k,
            };
            let mut pcm = t.clone();
            kind.apply_to(&mut pcm);
            if playable(&pcm, p, prefs) {
                let ch = pcm.audio.as_ref().map_or(0, |a| a.channels);
                asks.push((
                    t.id,
                    kind,
                    format!(
                        "track {}: {} decoded by the server to PCM ({ch} ch)",
                        t.id,
                        t.codec.label()
                    ),
                ));
            }
        }
    }
    let mut done = Vec::new();
    for (id, kind, line) in asks {
        match demux.transform(id, kind) {
            Ok(()) => done.push(line),
            Err(e) => done.push(format!("track {id}: {kind:?} refused: {e}")),
        }
    }
    done
}

/// The best way to play audio track `t` here, without creating anything.
fn audio_plan(t: &Track, p: &dyn Platform, prefs: &Prefs) -> Option<AudioOption> {
    let a = t.audio.clone().unwrap_or_default();
    audio_options(t).ok()?.into_iter().find(|o| match o {
        AudioOption::Passthrough { encoding, .. } => {
            prefs.passthrough && p.passthrough(*encoding, a.sample_rate, a.channels)
        }
        AudioOption::Decode(cfg) => p.supports(cfg),
    })
}

/// Can audio track `t` play here at all? Nothing is made to find out.
pub(super) fn playable(t: &Track, p: &dyn Platform, prefs: &Prefs) -> bool {
    audio_plan(t, p, prefs).is_some()
}

/// Builds the chosen way to play audio track `t`.
pub(super) fn audio_path(t: &Track, p: &dyn Platform, prefs: &Prefs) -> Result<AudioPath> {
    let a = t.audio.clone().unwrap_or_default();
    let mut tried = Vec::new();
    for o in audio_options(t)? {
        match o {
            AudioOption::Passthrough { encoding, label } => {
                if prefs.passthrough && p.passthrough(encoding, a.sample_rate, a.channels) {
                    let format = AudioFormat {
                        encoding,
                        sample_rate: a.sample_rate,
                        channels: a.channels,
                    };
                    return Ok(AudioPath::Passthrough { format, label });
                }
            }
            AudioOption::Decode(cfg) => {
                if p.supports(&cfg) {
                    if let Some(decoder) = p.audio_decoder(&cfg) {
                        return Ok(AudioPath::Decode {
                            decoder,
                            filters: build_filters(&cfg.filters),
                            label: cfg.label.clone(),
                            cfg: Box::new(cfg),
                        });
                    }
                }
                tried.push(cfg.mime);
            }
        }
    }
    Err(Error::unsupported(format!(
        "no way to play {} audio ({})",
        t.codec.label(),
        tried.join(", ")
    )))
}

fn lang_rank(lang: &str, wanted: &[String]) -> usize {
    wanted
        .iter()
        .position(|w| w.eq_ignore_ascii_case(lang))
        .unwrap_or(wanted.len())
}

/// The audio track to start with: wanted language, not commentary, playable here, the file's
/// default, then passthrough over decoding, then more channels.
pub(super) fn pick_audio(info: &MediaInfo, p: &dyn Platform, prefs: &Prefs) -> Option<TrackId> {
    info.of_kind(Kind::Audio)
        .filter_map(|t| audio_plan(t, p, prefs).map(|o| (t, o)))
        .min_by_key(|(t, o)| {
            (
                t.commentary,
                lang_rank(&t.language, &prefs.audio_languages),
                !t.default,
                !matches!(o, AudioOption::Passthrough { .. }),
                std::cmp::Reverse(t.audio.as_ref().map_or(0, |a| a.channels)),
                t.id,
            )
        })
        .map(|(t, _)| t.id)
}

/// The subtitle track to start with, if any: forced ones in the audio's language always,
/// full ones only when subtitles are on.
pub(super) fn pick_subtitle(
    info: &MediaInfo,
    prefs: &Prefs,
    audio_lang: Option<&str>,
) -> Option<TrackId> {
    let subs: Vec<&Track> = info
        .of_kind(Kind::Subtitle)
        .filter(|t| crate::subtitles::supported(&t.codec))
        .collect();
    if prefs.subtitles_on {
        return subs
            .iter()
            .min_by_key(|t| {
                (
                    lang_rank(&t.language, &prefs.subtitle_languages),
                    t.forced,
                    t.hearing_impaired != prefs.sdh,
                    // Text renders sharper and lighter than pictures.
                    t.codec == shared::media::Codec::Pgs,
                    t.id,
                )
            })
            .map(|t| t.id);
    }
    if prefs.default_subtitles {
        // Text before pictures when a file marks more than one.
        let default = subs
            .iter()
            .filter(|t| t.default)
            .min_by_key(|t| (t.codec == shared::media::Codec::Pgs, t.id));
        if let Some(t) = default {
            return Some(t.id);
        }
    }
    let lang = audio_lang?;
    subs.iter()
        .find(|t| t.forced && t.language.eq_ignore_ascii_case(lang))
        .map(|t| t.id)
}

pub(super) fn track_infos(info: &MediaInfo, p: &dyn Platform, prefs: &Prefs) -> Vec<TrackInfo> {
    info.tracks
        .iter()
        .map(|t| {
            let (codec, playable) = match t.kind {
                Kind::Audio => match audio_plan(t, p, prefs) {
                    Some(o) => (o.label().to_string(), true),
                    None => (t.codec.label(), false),
                },
                Kind::Video => match decoding::options(t) {
                    Ok(opts) => match opts.iter().find(|c| p.supports(c)) {
                        Some(c) => (c.label.clone(), true),
                        None => (t.codec.label(), false),
                    },
                    Err(_) => (t.codec.label(), false),
                },
                Kind::Subtitle => (t.codec.label(), crate::subtitles::supported(&t.codec)),
            };
            TrackInfo {
                id: t.id,
                kind: t.kind,
                language: t.language.clone(),
                name: t.name.clone(),
                codec,
                mime: t.codec.mime(),
                channels: t.audio.as_ref().map_or(0, |a| a.channels),
                width: t.video.as_ref().map_or(0, |v| v.width),
                height: t.video.as_ref().map_or(0, |v| v.height),
                fps: t.video.as_ref().and_then(|v| v.fps),
                default: t.default,
                forced: t.forced,
                hearing_impaired: t.hearing_impaired,
                commentary: t.commentary,
                playable,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::media::Codec;

    fn sub(id: TrackId, codec: Codec, lang: &str, default: bool, forced: bool) -> Track {
        Track {
            id,
            kind: Kind::Subtitle,
            codec,
            codec_id: String::new(),
            private: std::sync::Arc::from(Vec::new()),
            language: lang.into(),
            name: String::new(),
            default,
            forced,
            hearing_impaired: false,
            commentary: false,
            video: None,
            audio: None,
        }
    }

    #[test]
    fn the_files_default_subtitle_shows_on_a_first_open_only() {
        let info = MediaInfo {
            tracks: vec![
                sub(0, Codec::Pgs, "en", true, false),
                sub(1, Codec::Srt, "en", true, false),
                sub(2, Codec::Srt, "en", false, true),
            ],
            ..MediaInfo::default()
        };
        let first_open = Prefs {
            subtitle_languages: vec![],
            default_subtitles: true,
            ..Prefs::default()
        };
        // Neither on nor off: the default, text over pictures.
        assert_eq!(pick_subtitle(&info, &first_open, Some("en")), Some(1));
        // Turned off: only forced ones, never the default.
        let off = Prefs {
            default_subtitles: false,
            ..first_open.clone()
        };
        assert_eq!(pick_subtitle(&info, &off, Some("en")), Some(2));
        assert_eq!(pick_subtitle(&info, &off, Some("hi")), None);
        // No default in the file: forced in the audio's language, as before.
        let plain = MediaInfo {
            tracks: vec![
                sub(0, Codec::Srt, "en", false, false),
                sub(1, Codec::Srt, "en", false, true),
            ],
            ..MediaInfo::default()
        };
        assert_eq!(pick_subtitle(&plain, &first_open, Some("en")), Some(1));
    }
}
