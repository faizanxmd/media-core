//! The shape of a film's picture inside its black bars. Most 16:9 files of wide films have
//! bars in the picture itself, so the header alone gives the wrong shape.

use crate::library::media_info::{
    aspect_sample_times, aspect_verdict, aspect_worth_checking, parse_cropdetect, AspectPass,
    ASPECT_SAMPLES_NEEDED,
};
use crate::pictures::making::black_bars_at;
use crate::torbox::recognizing::Video;
use crate::torbox::{TorBox, Torrent};
use shared::bytes::Who;
use shared::container::{self, Demuxer, OPEN_CHUNK};
use shared::json::Value;
use shared::media::Kind;
use shared::Us;

/// What looking at the pictures came to.
enum Shape {
    /// The bars leave this ratio; none when the whole frame is picture.
    Measured(Option<f64>),
    /// Too few pictures could be read.
    Unclear,
    /// Someone started watching.
    Stopped,
}

impl TorBox {
    /// Measures the films in `torrents` that weren't yet (never episodes), until `busy`. Each
    /// is measured once, and what it showed is remembered with its other details.
    pub fn measure_shapes(&self, torrents: &[Torrent], busy: &dyn Fn() -> bool) -> AspectPass {
        let mut pass = AspectPass::default();
        if !crate::ffmpeg::available() {
            return pass;
        }
        let ready = torrents.iter().filter(|t| t.ready);
        for film in ready.flat_map(Video::all_in).filter(|v| !v.episode) {
            let Some(media) = self.recognized.unmeasured(&film) else {
                continue;
            };
            if busy() {
                pass.more = true;
                break;
            }
            match self.shape_of(&film, &media, busy) {
                Shape::Measured(ratio) => {
                    self.recognized.measured(&film, ratio);
                    pass.done += 1;
                }
                Shape::Unclear => self.recognized.measure_later(&film),
                Shape::Stopped => {
                    pass.more = true;
                    break;
                }
            }
        }
        pass
    }

    fn shape_of(&self, film: &Video, media: &Value, busy: &dyn Fn() -> bool) -> Shape {
        let (w, h, dur) = (media.n("w") as u32, media.n("h") as u32, media.n("dur"));
        if !aspect_worth_checking(w, h, dur) {
            return Shape::Measured(None);
        }
        let Ok(bytes) = self.open(film.torrent, film.file, None, Who::Looking) else {
            return Shape::Unclear;
        };
        let opened = container::open_with_chunk(bytes.src.clone(), OPEN_CHUNK);
        let shape = opened.map_or(Shape::Unclear, |mut opened| {
            shape_in(opened.as_mut(), (w, h), dur, busy)
        });
        bytes.src.cancel();
        shape
    }
}

fn shape_in(
    film: &mut dyn Demuxer,
    (w, h): (u32, u32),
    dur: f64,
    busy: &dyn Fn() -> bool,
) -> Shape {
    let picture = film.info().of_kind(Kind::Video).next();
    let picture = picture.and_then(|t| t.video.as_ref());
    // The verdict counts in square pixels.
    if picture.is_some_and(|v| (v.pixel_aspect() - 1.0).abs() > 0.01) {
        return Shape::Measured(None);
    }
    let mut boxes = Vec::new();
    for at in aspect_sample_times(dur) {
        if busy() {
            return Shape::Stopped;
        }
        let said = black_bars_at(film, Us::from_secs(at as i64));
        boxes.extend(said.and_then(|said| parse_cropdetect(&said, w, h)));
    }
    if boxes.len() < ASPECT_SAMPLES_NEEDED {
        return Shape::Unclear;
    }
    Shape::Measured(aspect_verdict(&boxes, w, h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::bytes::FileSource;
    use std::process::{Command, Stdio};
    use std::sync::Arc;

    #[test]
    fn a_wide_film_in_a_16_9_file_is_measured_without_its_bars() {
        if !crate::ffmpeg::available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("measuring-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shape = |name: &str, picture: &str| {
            let file = dir.join(name);
            let made = Command::new(crate::ffmpeg::program())
                .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", picture])
                .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "5"])
                .arg(&file)
                .stdin(Stdio::null())
                .status();
            if !made.is_ok_and(|s| s.success()) {
                eprintln!("ffmpeg lacks libx264: skipped");
                return None;
            }
            let src = Arc::new(FileSource::open(file.to_str().unwrap()).unwrap());
            let mut film = container::open_with_chunk(src, OPEN_CHUNK).unwrap();
            let stopped = shape_in(film.as_mut(), (1280, 720), 65.0, &|| true);
            assert!(matches!(stopped, Shape::Stopped));
            match shape_in(film.as_mut(), (1280, 720), 65.0, &|| false) {
                Shape::Measured(ratio) => Some(ratio),
                _ => panic!("{name} couldn't be measured"),
            }
        };
        let bars = "color=c=black:s=1280x720:r=1:d=65,drawbox=y=92:h=536:w=1280:color=gray:t=fill";
        if let Some(ratio) = shape("wide.mkv", bars) {
            assert_eq!(ratio, Some(2.39));
            assert_eq!(
                shape("full.mkv", "color=c=gray:s=1280x720:r=1:d=65"),
                Some(None)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
