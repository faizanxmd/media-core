//! Torrentio release stream parsing and ffmpeg cropdetect aspect-ratio probing.

use super::Release;
use crate::catalog::{ext, VIDEO_EXT};
use crate::json::JsonExt;
use crate::json::{self, Value};
use std::process::{Command, Stdio};

/// Parses Torrentio JSON streams into clean, video-only `Release` records.
/// Rejects non-video filenames (`.exe`, `.zip`, `.scr`, etc.) and deduplicates by info-hash.
pub(super) fn parse_torrentio_streams(bytes: &[u8]) -> Result<Vec<Release>, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "Torrentio returned non-UTF-8")?;
    let val = json::parse(text).map_err(|e| format!("Torrentio returned invalid JSON: {e}"))?;
    let streams = val.get("streams").map(Value::arr).unwrap_or(&[]);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for s in streams {
        let hash = s.s("infoHash").trim().to_ascii_lowercase();
        if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if !seen.insert(hash.clone()) {
            continue;
        }
        let filename = s
            .get("behaviorHints")
            .map(|h| h.s("filename").trim().to_string())
            .unwrap_or_default();
        // Strictly reject any non-video file (prevents .exe, .zip, .scr, .lnk, etc.).
        if !filename.is_empty() && !VIDEO_EXT.contains(&ext(&filename).as_str()) {
            continue;
        }
        let name_field = s.s("name");
        let title_field = s.s("title");
        let title = title_field.lines().next().unwrap_or("").trim().to_string();
        if title.is_empty() {
            continue;
        }
        // Skip obvious low-quality CAM/TS releases so clean formats stay at the top.
        if is_cam_junk(&title) {
            continue;
        }
        let (resolution, hdr) = parse_quality(name_field, &title);
        let (seeders, size_text, size_bytes, source) = parse_meta_line(title_field);
        out.push(Release {
            hash,
            title,
            filename,
            resolution,
            hdr,
            size_text,
            size_bytes,
            seeders,
            source,
            cached: false,
        });
        if out.len() >= 80 {
            break;
        }
    }
    Ok(out)
}

fn is_cam_junk(title: &str) -> bool {
    let up = title.to_ascii_uppercase();
    for tok in up.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(
            tok,
            "CAM" | "HDCAM" | "CAMRIP" | "TS" | "HDTS" | "TELESYNC" | "TC" | "TELECINE"
        ) {
            return true;
        }
    }
    false
}

pub(super) fn parse_quality(name_field: &str, title: &str) -> (String, String) {
    let combined = format!("{name_field} {title}").to_ascii_lowercase();
    let res = if combined.contains("2160p") || combined.contains("4k") || combined.contains("uhd") {
        "4K".to_string()
    } else if combined.contains("1080p") {
        "1080p".to_string()
    } else if combined.contains("720p") {
        "720p".to_string()
    } else if combined.contains("480p") {
        "480p".to_string()
    } else {
        String::new()
    };
    let mut hdr_parts = Vec::new();
    if combined.contains("dv") || combined.contains("dovi") || combined.contains("dolby vision") {
        hdr_parts.push("DV");
    }
    if combined.contains("hdr10+") {
        hdr_parts.push("HDR10+");
    } else if combined.contains("hdr") {
        hdr_parts.push("HDR");
    }
    (res, hdr_parts.join(" · "))
}

fn parse_meta_line(title_field: &str) -> (u32, String, u64, String) {
    let mut seeders = 0u32;
    let mut size_text = String::new();
    let mut size_bytes = 0u64;
    let mut source = String::new();
    for line in title_field.lines().skip(1) {
        if let Some(after) = line.split('👤').nth(1) {
            if let Some(tok) = after.split_whitespace().next() {
                seeders = tok.parse().unwrap_or(seeders);
            }
        }
        if let Some(after) = line.split('💾').nth(1) {
            let mut it = after.split_whitespace();
            if let (Some(num), Some(unit)) = (it.next(), it.next()) {
                size_text = format!("{num} {unit}");
                size_bytes = parse_size_bytes(num, unit);
            }
        }
        if let Some(after) = line.split("⚙️").nth(1).or_else(|| line.split('⚙').nth(1)) {
            let s = after.trim();
            if !s.is_empty() {
                source = s.to_string();
            }
        }
    }
    (seeders, size_text, size_bytes, source)
}

fn parse_size_bytes(num: &str, unit: &str) -> u64 {
    let Ok(v) = num.parse::<f64>() else {
        return 0;
    };
    let mult = match unit.to_ascii_uppercase().as_str() {
        "TB" | "TIB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "GB" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        "MB" | "MIB" => 1024.0 * 1024.0,
        "KB" | "KIB" => 1024.0,
        _ => 1.0,
    };
    (v * mult).max(0.0) as u64
}

pub(super) fn res_rank(res: &str) -> u8 {
    match res {
        "4K" => 4,
        "1080p" => 3,
        "720p" => 2,
        "480p" => 1,
        _ => 0,
    }
}

/// One look at a single position (about a third of the way in) for black bars, on a frame
/// stored at about 16:9. Returns the measured picture ratio and the second it was taken at.
/// A frame stored wider than that already shows its shape, so it gets no look.
pub(super) fn spot_ratio(url: &str, media: &Value) -> Option<(f64, f64)> {
    let (w, h) = (media.n("w"), media.n("h"));
    if w <= 0.0 || h <= 0.0 || w / h > 1.86 {
        return None;
    }
    let dur = media.n("dur");
    let at = if dur > 600.0 {
        (dur / 3.0).floor()
    } else {
        300.0
    };
    let out = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-nostdin",
            "-rw_timeout",
            "7000000",
            "-ss",
            &format!("{at:.0}"),
            "-i",
            url,
            "-frames:v",
            "1",
            "-vf",
            "cropdetect=24:2:0",
            "-f",
            "null",
            "-",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    let ratio = parse_cropdetect(&String::from_utf8_lossy(&out.stderr))?;
    Some((ratio, at))
}

/// The last `crop=W:H:X:Y` ffmpeg's cropdetect printed, as a width-to-height ratio.
pub(super) fn parse_cropdetect(stderr: &str) -> Option<f64> {
    stderr
        .split_whitespace()
        .rev()
        .filter_map(|tok| tok.strip_prefix("crop="))
        .filter_map(|rest| {
            let mut parts = rest.split(':');
            let cw = parts.next()?.parse::<f64>().ok()?;
            let ch = parts.next()?.parse::<f64>().ok()?;
            (cw > 0.0 && ch > 0.0).then(|| cw / ch)
        })
        .next()
}
