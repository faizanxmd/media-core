//! Where ffmpeg is and whether it runs, asked by everything that starts one.

use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The program used: `CORE_ENGINE_FFMPEG`, or `ffmpeg` on the PATH.
pub fn program() -> String {
    std::env::var("CORE_ENGINE_FFMPEG").unwrap_or_else(|_| "ffmpeg".into())
}

/// Whether ffmpeg runs here (looked at once).
pub fn available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        Command::new(program())
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}
