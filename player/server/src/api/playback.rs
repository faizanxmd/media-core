//! Streaming, active sessions, cache status/eviction, diagnostics, telemetry, and app downloads.

use super::{err, inside_root, json, json_body, library_err, map, not_found, selected_profile};
use crate::activity::StreamKind;
use crate::app::App;
use crate::auth::Who;
use crate::catalog::Kind;
use crate::http::{serve_file, serve_source, Request, Response};
use crate::json::Value;
use crate::library::{self, StorageKind};
use crate::Handle;
use coreplayer::io::ReadTier;

/// Hands attempts that went quiet without a final report to playback health; true if any.
fn record_unfinished(app: &App) -> bool {
    let rows = app.diag.sweep_unfinished();
    let any = !rows.is_empty();
    for row in rows {
        app.telemetry.attempt(row);
    }
    any
}

fn video_mime(ext: &str) -> &'static str {
    match ext {
        "mkv" => "video/x-matroska",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" => "video/mp2t",
        _ => "application/octet-stream",
    }
}

pub(super) fn handle_stream(core: &Handle, req: &Request, id: &str, who: Option<&Who>) -> Response {
    let app = core.app();
    let device = match who {
        Some(Who::Device(d)) => Some(d.id.clone()),
        _ => None,
    };
    let mut r = stream(core, req, id, device.clone());
    let download = req.query("dl").is_some_and(|d| !d.is_empty());
    if r.status < 300 && req.method == "GET" && !download {
        let bytes = r.len();
        let cloud = app.catalog().get(id).is_none();
        let g = app.diag.http_request(device, &req.path, bytes, cloud);
        let prev = r._guard.take();
        r = r.with_guard((prev, g));
    }
    r
}

/// The original file, with byte ranges: plain HTTP playback beside `core://`.
fn stream(core: &Handle, req: &Request, id: &str, device: Option<String>) -> Response {
    let app = core.app();
    let local = app
        .catalog()
        .get(id)
        .and_then(|it| it.file.clone().map(|f| (f, it.title.clone())))
        .or_else(|| {
            let r = app.library.resolve_v1_id(id).ok().flatten()?;
            let rel = r
                .locations
                .iter()
                .filter(|l| l.available && l.kind == StorageKind::LocalPermanent)
                .find_map(|l| l.rel_path.clone())?;
            Some((app.root.join(rel), r.title.title))
        });
    let Some((file, title)) = local else {
        return cloud_stream(core, req, id, device);
    };
    if !inside_root(&app.root, &file) {
        return not_found();
    }
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ext = crate::catalog::ext(name);
    let mut r = serve_file(req, &file, video_mime(&ext));
    if r.status < 300 {
        if req.method != "HEAD" {
            let rel = file
                .strip_prefix(&app.root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let label = if title.is_empty() {
                name.to_string()
            } else {
                title
            };
            r = r.with_guard(app.activity.register_with(
                StreamKind::HttpStream,
                false,
                rel,
                label,
                device,
            ));
        }
        if req.query("dl").is_some_and(|d| !d.is_empty()) {
            let n = name.replace('"', "");
            r = r.header(
                "Content-Disposition",
                &format!("attachment; filename=\"{n}\""),
            );
        }
    }
    r
}

/// `/api/v1/stream` of a file only TorBox has.
fn cloud_stream(core: &Handle, req: &Request, id: &str, device: Option<String>) -> Response {
    let app = core.app();
    let Some(tb) = app.torbox.as_ref() else {
        return not_found();
    };
    let lib = &app.library;
    let mut r = lib.resolve_v1_id(id).ok().flatten();
    if r.is_none() {
        app.sync_torbox_library();
        r = lib.resolve_v1_id(id).ok().flatten();
    }
    let ids = r.as_ref().and_then(|r| {
        r.locations
            .iter()
            .filter(|l| l.available && l.kind == StorageKind::TorBoxRemote)
            .find_map(|l| Some((l.torbox_torrent_id? as u64, l.torbox_file_id? as u64)))
    });
    let Some((tid, fid)) = ids.or_else(|| crate::torbox::parse_stream_path(id)) else {
        return not_found();
    };
    let (src, cf, cache_key) =
        match tb.open_cached_or_direct_source(app.cache.as_ref(), tid, fid, ReadTier::Playback) {
            Ok(s) => s,
            Err(e) => return err(502, &e.to_string()),
        };
    let Some(size) = src.len() else {
        src.cancel();
        return err(502, "TorBox didn't say how big the file is");
    };
    let (key, label, name) = match r.as_ref().and_then(|r| r.file.as_ref().map(|f| (r, f))) {
        Some((r, f)) => (f.id.clone(), r.title.title.clone(), f.filename.clone()),
        None => {
            let name = tb
                .file_identity(tid, fid)
                .map(|(_, _, n)| n)
                .unwrap_or_default();
            (crate::torbox::stream_key(tid, fid), name.clone(), name)
        }
    };
    let file_id = r
        .as_ref()
        .and_then(|r| r.file.as_ref().map(|f| f.id.clone()));
    let ext = crate::catalog::ext(&name);
    if req.method == "HEAD" {
        src.cancel();
        return serve_source(req, src, size, video_mime(&ext), None);
    }
    let guard = std::sync::Arc::new(app.activity.register_with(
        StreamKind::HttpStream,
        true,
        key.clone(),
        label,
        device,
    ));
    let progress: Box<dyn FnMut(u64) + Send> = {
        let (guard, activity, cf) = (guard.clone(), app.activity.clone(), cf.clone());
        Box::new(move |off| {
            guard.update_position(None, Some(off));
            if let Some(cf) = &cf {
                cf.set_play_pos(activity.min_play_offset_for_file(&key).unwrap_or(off));
            }
        })
    };
    let mut resp = serve_source(req, src, size, video_mime(&ext), Some(progress));
    if resp.status < 300 && req.query("dl").is_some_and(|d| !d.is_empty()) {
        let n = name.replace('"', "");
        resp = resp.header(
            "Content-Disposition",
            &format!("attachment; filename=\"{n}\""),
        );
    }
    let note = cf
        .clone()
        .zip(cache_key)
        .zip(file_id)
        .map(|((cf, key), file)| CacheNote {
            library: app.library.clone(),
            file_id: file,
            cache_key: key,
            cf,
        });
    resp.with_guard((guard, cf, note))
}

/// Records, once a response is written, how much of a cloud file the cache now holds.
struct CacheNote {
    library: std::sync::Arc<library::Library>,
    file_id: String,
    cache_key: String,
    cf: std::sync::Arc<coreplayer::io::CachedFile>,
}

impl Drop for CacheNote {
    fn drop(&mut self) {
        let held = self.cf.coverage().cached_bytes as i64;
        let _ = self
            .library
            .upsert_sparse_cache(&self.file_id, &self.cache_key, held);
    }
}

pub(super) fn speedtest(req: &Request) -> Response {
    static BLOCK: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let chunk: &'static [u8] = BLOCK.get_or_init(|| {
        let mut out = vec![0u8; 1 << 20];
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        for c in out.as_chunks_mut::<8>().0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            *c = s.to_le_bytes();
        }
        out
    });
    let n = req
        .query("bytes")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1 << 20)
        .clamp(1 << 20, 50 << 20);
    Response {
        status: 200,
        headers: vec![
            ("Content-Type".into(), "application/octet-stream".into()),
            ("Cache-Control".into(), "no-store".into()),
        ],
        body: crate::http::Body::Repeat { chunk, len: n },
        _guard: None,
    }
}

pub(super) fn app_file(app: &App, req: &Request, name: &str, mime: &str) -> Response {
    let Some(state) = &app.state else {
        return not_found();
    };
    let p = state.join("app").join(name);
    let mut r = serve_file(req, &p, mime);
    if r.status < 300 {
        r = r.header("Cache-Control", "no-store");
    }
    r
}

/// What's streaming now: the device, the title, since when, and how far in.
pub(super) fn playing(core: &Handle) -> Value {
    let app = core.app();
    let c = app.catalog();
    let devices = app.auth.list_devices();
    let by_rel: std::collections::HashMap<&str, usize> = c
        .items()
        .iter()
        .enumerate()
        .filter(|(_, it)| !it.rel.is_empty())
        .map(|(i, it)| (it.rel.as_str(), i))
        .collect();
    let out: Vec<Value> = core
        .playing()
        .into_iter()
        .map(|p| {
            let mut v = Value::obj();
            match p
                .device
                .as_deref()
                .and_then(|d| devices.iter().find(|x| x.id == d))
            {
                Some(d) => {
                    v.push("device", d.name.as_str());
                    v.push("device_kind", d.kind.as_str());
                }
                None => v.push("device", "This computer"),
            }
            match by_rel.get(p.rel.as_str()).map(|&i| c.item(i)) {
                Some(it) => {
                    v.push("id", it.id.as_str());
                    v.push("type", it.kind.name());
                    v.push("title", it.title.as_str());
                    if it.kind == Kind::Episode {
                        let show = c
                            .get(&it.show_id)
                            .and_then(|s| s.meta.as_ref().map(|m| m.s("title").to_string()))
                            .filter(|t| !t.is_empty())
                            .unwrap_or_else(|| it.show.clone());
                        v.push("show", show);
                        v.push("season", it.season);
                        v.push("episode", it.episode);
                    } else if let Some(t) = it
                        .meta
                        .as_ref()
                        .map(|m| m.s("title"))
                        .filter(|t| !t.is_empty())
                    {
                        v.set("title", t);
                    }
                    if let Some(w) = app.latest_watch(&it.id) {
                        v.push("pos", w.pos);
                        if w.dur > 0 {
                            v.push("dur", w.dur);
                        }
                    }
                }
                None if p.cloud || !p.label.is_empty() => {
                    v.push("title", p.label.as_str());
                    v.push("source", if p.cloud { "torbox" } else { "local" });
                    if let Some(pos) = p.pos_ms {
                        v.push("pos", pos);
                    }
                }
                None => v.push("title", p.rel.rsplit('/').next().unwrap_or("")),
            }
            v.push("since", p.since);
            v
        })
        .collect();
    Value::Arr(out)
}

/// `/api/v2/cache`: the cloud cache, and the streams open now.
pub(super) fn cache_status(app: &App) -> Value {
    let mut v = Value::obj();
    match &app.cache {
        Some(c) => {
            let cfg = c.config();
            v.push("enabled", true);
            v.push("punch_hole_supported", c.punch_hole_supported());
            v.push("disk_ok", c.disk_ok());
            v.push("disk_usage", c.disk_usage() as i64);
            v.push("max_bytes", cfg.max_bytes as i64);
            v.push("min_free_bytes", cfg.min_free_bytes as i64);
        }
        None => v.push("enabled", false),
    }
    let sessions: Vec<Value> = app
        .activity
        .active_sessions()
        .into_iter()
        .map(|s| {
            let mut o = Value::obj();
            o.push("session_id", s.session_id as i64);
            o.push(
                "kind",
                match s.kind {
                    StreamKind::LocalCore => "local_core",
                    StreamKind::CloudCore => "cloud_core",
                    StreamKind::HttpStream => "http",
                },
            );
            o.push("cloud", s.cloud);
            o.push("file", s.file_key.as_str());
            o.push("label", s.label.as_str());
            if let Some(d) = &s.device {
                o.push("device", d.as_str());
            }
            o.push("secs", s.started_at.elapsed().as_secs() as i64);
            if let Some(p) = s.play_pos_ms {
                o.push("pos", p);
            }
            if let Some(b) = s.play_byte_offset {
                o.push("byte", b as i64);
            }
            if s.kind != StreamKind::HttpStream {
                o.push("media_bytes", s.media_bytes as i64);
            }
            o
        })
        .collect();
    v.push("playing", app.activity.is_playing());
    v.push("sessions", sessions);
    v
}

/// `POST /api/v2/cache/evict`: clears the local cloud sparse cache for one inactive file.
pub(super) fn evict_file_cache(app: &App, req: &Request) -> Response {
    let b = match json_body(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    if b.get("confirm").and_then(Value::bool) != Some(true) {
        return err(400, "confirm: true is required");
    }
    let file_id = b.s("file_id").trim();
    if file_id.is_empty() {
        return err(400, "file_id is required");
    }
    let Some(cache) = app.cache.as_ref() else {
        return err(400, "Cloud cache is not enabled");
    };
    let file = match app.library.get_file(file_id) {
        Ok(Some(f)) => f,
        Ok(None) => return err(404, "No such file"),
        Err(e) => return library_err(&e),
    };
    let locs = match app.library.locations(file_id) {
        Ok(l) => l,
        Err(e) => return library_err(&e),
    };
    let active_keys: Vec<String> = app
        .activity
        .all_sessions()
        .into_iter()
        .map(|s| s.file_key)
        .collect();
    let torbox_key = locs.iter().find_map(|l| {
        if l.kind == StorageKind::TorBoxRemote {
            match (l.torbox_torrent_id, l.torbox_file_id) {
                (Some(tid), Some(fid)) if tid > 0 && fid >= 0 => {
                    Some(crate::torbox::stream_key(tid as u64, fid as u64))
                }
                _ => None,
            }
        } else {
            None
        }
    });
    if active_keys
        .iter()
        .any(|k| k == file_id || torbox_key.as_deref() == Some(k.as_str()))
    {
        return err(
            409,
            "Cannot clear cache while this file is active or playing",
        );
    }
    let key = locs
        .iter()
        .find(|l| l.kind == StorageKind::ManagedSparseCache)
        .and_then(|l| l.cache_key.as_deref())
        .filter(|k| !k.is_empty())
        .and_then(|k| {
            u64::try_from(file.size_bytes)
                .ok()
                .filter(|&s| s > 0)
                .map(|s| coreplayer::io::CacheKey::new(k.to_string(), s))
        })
        .or_else(|| {
            let rest = file.identity_key.strip_prefix("torbox:")?;
            let mut parts = rest.split(':');
            let (hash, fid, size) = (parts.next()?, parts.next()?, parts.next()?);
            let size: u64 = size.parse().ok().filter(|&s| s > 0)?;
            Some(coreplayer::io::CacheKey::new(
                format!("tb_{hash}_{fid}"),
                size,
            ))
        });
    let Some(key) = key else {
        return err(400, "File has no cloud cache key");
    };
    let before = cache.cached_bytes(&key);
    let evicted = match cache.evict_inactive(&key) {
        Ok(Some(changed)) => changed,
        Ok(None) => {
            return err(
                409,
                "Cannot clear cache while this file is open in the cache",
            )
        }
        Err(_) => return err(500, "Could not clear the cache files"),
    };
    if let Err(e) = app.library.remove_sparse_cache(file_id) {
        return library_err(&e);
    }
    json(
        200,
        &map(vec![
            ("ok", true.into()),
            ("file_id", file_id.into()),
            ("evicted", evicted.into()),
            (
                "freed_bytes",
                (if evicted { before } else { 0 } as i64).into(),
            ),
        ]),
    )
}

pub(super) fn diag_report(app: &App, req: &Request, who: Option<&Who>) -> Response {
    if req.body.len() > 64 << 10 {
        return err(413, "report too large");
    }
    let b = match json_body(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let device = match who {
        Some(Who::Device(d)) => Some(d.id.clone()),
        _ => None,
    };
    match app.diag.report(device, &b) {
        Ok(done) => {
            if let Some(row) = done.health {
                app.telemetry.attempt(row);
            }
            record_unfinished(app);
            if let Some(p) = app.profile_id(selected_profile(req)) {
                for (kind, what, picked) in done.choices {
                    app.telemetry.choice(&p, &done.title, &kind, &what, picked);
                }
            }
            json(200, &map(vec![("ok", true.into())]))
        }
        Err(m) => err(400, &m),
    }
}

pub(super) fn diag_list(app: &App) -> Response {
    record_unfinished(app);
    let mut v = app.diag.to_json();
    v.push("thumbs", app.thumb_diagnostics());
    json(200, &v)
}

pub(super) fn telemetry_health(app: &App) -> Response {
    if record_unfinished(app) {
        app.telemetry.flush();
    }
    json(200, &app.telemetry.health())
}

pub(super) fn telemetry_attempts(app: &App, req: &Request) -> Response {
    if record_unfinished(app) {
        app.telemetry.flush();
    }
    let num = |k: &str, def: u32| {
        req.query(k)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(def)
    };
    json(
        200,
        &app.telemetry.attempts(num("days", 30), num("limit", 500)),
    )
}

pub(super) fn telemetry_settings(app: &App, req: &Request) -> Response {
    let b = match json_body(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let p = b.s("profile");
    if !p.is_empty() && app.profile_id(Some(p)).as_deref() != Some(p) {
        return err(404, "no such profile");
    }
    match app.telemetry.update(&b) {
        Ok(_) => json(200, &app.telemetry.health()),
        Err(m) => err(400, &m),
    }
}

pub(super) fn telemetry_delete(app: &App, req: &Request) -> Response {
    let b = match json_body(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let (diagnostics, viewing) = match b.s("what") {
        "diagnostics" => (true, false),
        "viewing" => (false, true),
        "all" => (true, true),
        _ => return err(400, "what must be diagnostics, viewing or all"),
    };
    let profile = Some(b.s("profile")).filter(|p| !p.is_empty());
    match app.telemetry.delete(diagnostics, viewing, profile) {
        Ok(()) => {
            if diagnostics {
                app.diag.clear_recent();
            }
            json(200, &map(vec![("ok", true.into())]))
        }
        Err(e) => err(500, &e),
    }
}

pub(super) fn telemetry_viewing(app: &App, req: &Request) -> Response {
    let Some(p) = req.query("profile").filter(|p| !p.is_empty()) else {
        return err(400, "profile is needed");
    };
    json(200, &app.telemetry.viewing(p, req.query("title")))
}
