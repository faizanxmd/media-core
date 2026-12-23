//! Asking other sites for something: TorBox, TMDB, the release index, the AI, new versions.
//!
//! `curl` does the talking. The address and the key go to it on its input, never as words of
//! its command, which anyone on this machine could read.

use shared::json::{self, Value};
use std::io::Write;
use std::process::{Command, Stdio};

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
        let config = self.config()?;
        let how = if self.refusals_too { "-sSL" } else { "-fsSL" };
        let mut curl = Command::new("curl")
            .args([how, "--max-time", &self.patience_secs.to_string()])
            .args(["--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Couldn't run curl: {e}"))?;
        if let Some(mut stdin) = curl.stdin.take() {
            let _ = stdin.write_all(config.as_bytes());
        }
        let out = curl.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr);
            return Err(format!("No answer: {}", why.trim()));
        }
        Ok(out.stdout)
    }

    pub fn json(self) -> Result<Value, String> {
        read_json(&self.answer()?)
    }

    fn config(&self) -> Result<String, String> {
        let mut lines = vec![("url", self.url.clone())];
        if let Some(key) = self.key {
            lines.push(("header", format!("Authorization: Bearer {key}")));
        }
        for (name, value) in &self.form {
            lines.push(("form-string", format!("{name}={value}")));
        }
        if let Some(body) = &self.body {
            lines.push(("header", "Content-Type: application/json".into()));
            lines.push(("data-raw", body.clone()));
        }
        let mut config = String::new();
        for (what, value) in lines {
            // A line break would let a value give curl orders of its own.
            if value.bytes().any(|b| b.is_ascii_control()) {
                return Err("control character in a request".into());
            }
            let value = value.replace('\\', "\\\\").replace('"', "\\\"");
            config.push_str(&format!("{what} = \"{value}\"\n"));
        }
        Ok(config)
    }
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
    fn nothing_in_a_question_gives_curl_orders() {
        for bad in [
            "https://api.example.com/3/movie/1\noutput = /tmp/x",
            "https://api.example.com/3/movie/1\r\nHost: evil",
            "https://api.example.com/3/movie/\x7f1",
        ] {
            assert!(ask(bad).answer().is_err(), "{bad:?}");
        }
        let key = "key\nurl = file:///etc/passwd";
        let asked = ask("https://api.example.com/3/movie/1").key(key);
        assert!(asked.answer().is_err());
        let quoted = ask("https://a.example/\"x\\").config().unwrap();
        assert_eq!(quoted, "url = \"https://a.example/\\\"x\\\\\"\n");
    }
}
