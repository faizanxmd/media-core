//! Asking other sites for something: TorBox, TMDB, the release index, the AI, new versions.
//!
//! `streaming::http` does the talking, over connections it keeps open for the next question.

use shared::json::{self, Value};
use std::time::Duration;
use streaming::Url;

/// One question for a site.
pub struct Question<'a> {
    url: String,
    key: Option<&'a str>,
    form: Vec<(&'a str, &'a str)>,
    body: Option<String>,
    patience_secs: u32,
    refusals_too: bool,
}

pub fn ask<'a>(url: &str) -> Question<'a> {
    Question {
        url: url.into(),
        key: None,
        form: vec![],
        body: None,
        patience_secs: 20,
        refusals_too: false,
    }
}

impl<'a> Question<'a> {
    pub fn key(mut self, key: &'a str) -> Self {
        self.key = Some(key);
        self
    }

    pub fn form(mut self, fields: Vec<(&'a str, &'a str)>) -> Self {
        self.form = fields;
        self
    }

    pub fn send(mut self, body: &Value) -> Self {
        self.body = Some(body.to_json());
        self
    }

    pub fn within(mut self, secs: u32) -> Self {
        self.patience_secs = secs;
        self
    }

    /// What a site says while refusing counts as its answer too.
    pub fn refusals_too(mut self) -> Self {
        self.refusals_too = true;
        self
    }

    pub fn answer(self) -> Result<Vec<u8>, String> {
        let words = [self.url.as_str(), self.key.unwrap_or("")];
        if words
            .iter()
            .any(|w| w.bytes().any(|b| b.is_ascii_control()))
        {
            return Err("control character in a request".into());
        }
        let no = |e: shared::Error| format!("No answer: {e}");
        let key = self.key.map(|k| ("Authorization", format!("Bearer {k}")));
        let form = (!self.form.is_empty())
            .then(|| form(&self.form))
            .transpose()?;
        let json = |body: String| ("application/json".to_string(), body.into_bytes());
        let question = streaming::Question {
            url: Url::parse(&self.url).map_err(no)?,
            headers: key.into_iter().collect(),
            body: self.body.map(json).or(form),
            patience: Duration::from_secs(self.patience_secs.into()),
        };
        match question.answer().map_err(no)? {
            (status, _) if status >= 400 && !self.refusals_too => {
                Err(format!("No answer: status {status}"))
            }
            (_, said) => Ok(said),
        }
    }

    pub fn json(self) -> Result<Value, String> {
        read_json(&self.answer()?)
    }
}

/// A form as a browser sends it, and its `Content-Type`.
fn form(fields: &[(&str, &str)]) -> Result<(String, Vec<u8>), String> {
    const EDGE: &str = "core-engine-form-7d1c";
    let mut body = String::new();
    for (name, value) in fields {
        if value.contains(EDGE) || name.contains(['"', '\r', '\n']) {
            return Err("a form that can't be sent".into());
        }
        body.push_str(&format!(
            "--{EDGE}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        ));
    }
    body.push_str(&format!("--{EDGE}--\r\n"));
    let kind = format!("multipart/form-data; boundary={EDGE}");
    Ok((kind, body.into_bytes()))
}

pub fn read_json(answer: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(answer).map_err(|_| "The answer isn't text")?;
    json::parse(text).map_err(|e| format!("The answer isn't JSON: {e}"))
}

/// `s` as it is written inside an address.
pub fn url_encoded(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A key given at the start, else the one in `file` of the state folder.
pub fn key_from(
    given: Option<String>,
    state: Option<&std::path::Path>,
    file: &str,
) -> Option<String> {
    let kept = || std::fs::read_to_string(state?.join(file)).ok();
    let real = |k: String| Some(k.trim().to_string()).filter(|k| !k.is_empty());
    given
        .and_then(real)
        .or_else(|| kept().and_then(real))
        .filter(|k| !k.bytes().any(|b| b.is_ascii_control()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_in_a_question_adds_to_the_request() {
        for bad in [
            "https://api.example.com/3/movie/1\noutput = /tmp/x",
            "https://api.example.com/3/movie/1\r\nHost: evil",
            "https://api.example.com/3/movie/\x7f1",
        ] {
            assert!(ask(bad).answer().is_err(), "{bad:?}");
        }
        let key = "key\r\nHost: evil";
        let asked = ask("https://api.example.com/3/movie/1").key(key);
        assert!(asked.answer().is_err());
    }

    #[test]
    fn a_form_is_written_field_by_field() {
        let (kind, body) = form(&[("magnet", "magnet:?x"), ("seed", "3")]).unwrap();
        let edge = kind.strip_prefix("multipart/form-data; boundary=").unwrap();
        let body = String::from_utf8(body).unwrap();
        let parts: Vec<_> = body.split(&format!("--{edge}")).collect();
        assert_eq!(parts.len(), 4);
        assert!(parts[1].ends_with("name=\"magnet\"\r\n\r\nmagnet:?x\r\n"));
        assert_eq!(parts[3], "--\r\n");
    }
}
