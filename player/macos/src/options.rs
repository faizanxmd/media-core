//! What the app asks for when it opens a film (`CoreOpenOptions`), as the engine takes it.

use crate::caps::Caps;
use coreplayer::engine::{Options, Prefs};
use coreplayer::subtitle::Sidecar;
use coreplayer::Us;

/// `CoreOpenOptions` in Rust's terms.
#[derive(Clone, Debug, Default)]
pub struct Spec {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub start_us: i64,
    pub audio_languages: String,
    pub subtitle_languages: String,
    pub subtitles_on: bool,
    pub default_subtitles: bool,
    pub sdh: bool,
    pub sidecars: Vec<String>,
    pub refresh_hz: f64,
    pub max_channels: u32,
    pub memory_bytes: u64,
}

/// "en, hi,," → ["en", "hi"].
pub fn languages(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(String::from)
        .collect()
}

/// "Name: value" → (Name, value).
pub fn header(line: &str) -> Option<(String, String)> {
    let (k, v) = line.split_once(':')?;
    let k = k.trim();
    if k.is_empty() || k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
        return None;
    }
    Some((k.to_string(), v.trim().to_string()))
}

/// `uri|mime|language|label|forced|sdh` → a subtitle file beside the film. Split from the
/// right: only the address may hold a '|'.
pub fn sidecar(line: &str) -> Option<Sidecar> {
    let mut f: Vec<&str> = line.rsplitn(6, '|').collect();
    if f.len() != 6 || f[5].is_empty() {
        return None;
    }
    f.reverse();
    Some(Sidecar {
        uri: f[0].to_string(),
        codec: Sidecar::codec_for(f[1])?,
        language: f[2].to_string(),
        name: f[3].to_string(),
        forced: f[4] == "1",
        hearing_impaired: f[5] == "1",
    })
}

impl Spec {
    pub fn prefs(&self) -> Prefs {
        Prefs {
            audio_languages: languages(&self.audio_languages),
            subtitle_languages: languages(&self.subtitle_languages),
            subtitles_on: self.subtitles_on,
            default_subtitles: self.default_subtitles,
            // Nothing is passed through on a Mac: compressed sound is decoded by the server.
            passthrough: false,
            sdh: self.sdh,
        }
    }

    pub fn options(&self) -> Options {
        let mut o = Options {
            prefs: self.prefs(),
            sidecars: self.sidecars.iter().filter_map(|l| sidecar(l)).collect(),
            start_at: Us(self.start_us.max(0)),
            ..Default::default()
        };
        if self.memory_bytes > 0 {
            o.fit_memory(self.memory_bytes);
        }
        o.http.headers = self.headers.clone();
        o
    }

    /// The Mac's capabilities for this film: VideoToolbox's on macOS, PCM only elsewhere.
    pub fn caps(&self) -> Caps {
        let base = if cfg!(target_os = "macos") {
            Caps::default()
        } else {
            Caps::headless()
        };
        Caps {
            max_channels: self.max_channels.min(16) as u16,
            ..base.with_refresh(self.refresh_hz)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreplayer::media::Codec;

    #[test]
    fn language_lists() {
        assert_eq!(languages(" en, hi,,"), ["en", "hi"]);
        assert!(languages("").is_empty());
    }

    #[test]
    fn headers_must_be_one_line() {
        assert_eq!(
            header("Authorization: Bearer mc_x"),
            Some(("Authorization".into(), "Bearer mc_x".into()))
        );
        assert_eq!(header("X-A:b:c"), Some(("X-A".into(), "b:c".into())));
        assert_eq!(header("no colon"), None);
        assert_eq!(header(": v"), None);
        assert_eq!(header("X: a\r\nEvil: 1"), None);
    }

    #[test]
    fn sidecar_lines() {
        let s = sidecar("http://10.0.0.2:8790/api/v1/sub/a|b/0|text/vtt|en|English|0|1").unwrap();
        assert_eq!(s.uri, "http://10.0.0.2:8790/api/v1/sub/a|b/0");
        assert_eq!(s.codec, Codec::WebVtt);
        assert_eq!((s.language.as_str(), s.name.as_str()), ("en", "English"));
        assert!(!s.forced && s.hearing_impaired);
        assert!(sidecar("x|application/pdf|en|E|0|0").is_none());
        assert!(sidecar("too|few").is_none());
    }

    #[test]
    fn options_for_the_engine() {
        let spec = Spec {
            url: "core://10.0.0.2:8791/abc".into(),
            headers: vec![("Authorization".into(), "Bearer mc_test".into())],
            start_us: -5,
            audio_languages: "hi,en".into(),
            subtitles_on: true,
            sidecars: vec!["u|srt|en|E|0|0".into(), "bad".into()],
            memory_bytes: 1 << 30,
            refresh_hz: 120.0,
            max_channels: 2,
            ..Default::default()
        };
        let o = spec.options();
        assert_eq!(o.start_at, Us::ZERO);
        assert_eq!(o.prefs.audio_languages, ["hi", "en"]);
        assert!(o.prefs.subtitles_on && !o.prefs.passthrough);
        assert_eq!(o.sidecars.len(), 1);
        assert_eq!(o.http.headers.len(), 1);
        assert!(o.memory() <= 110 << 20);
        let c = spec.caps();
        assert_eq!((c.max_channels, c.vsync_ns), (2, 8_333_333));
    }
}
