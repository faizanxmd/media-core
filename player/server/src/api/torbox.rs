//! TorBox cloud library and download/ingest job endpoints.

use super::{err, json, json_body, ok};
use crate::app::App;
use crate::catalog::Kind;
use crate::http::{Request, Response};
use crate::json::Value;
use crate::Handle;

fn job_from_body(
    b: &Value,
    url: String,
    fallback_title: &str,
    source: String,
) -> crate::ingest::NewJob {
    crate::ingest::NewJob {
        url,
        kind: b.s("kind").to_string(),
        title: if b.s("title").is_empty() {
            fallback_title.to_string()
        } else {
            b.s("title").to_string()
        },
        year: b.n("year") as i32,
        season: b.n("season") as i32,
        episode: b.n("episode") as i32,
        source,
    }
}

pub(super) fn jobs_add(core: &Handle, req: &Request) -> Response {
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let new_job = job_from_body(&b, b.s("url").to_string(), "", String::new());
    match core.app().ingest.add_job(new_job) {
        Ok(job) => json(200, &crate::jobj! { "job" => job.to_json(), "ok" => true }),
        Err((s, m)) => err(s, &m),
    }
}

/// Tries a failed or cancelled download again. A TorBox download asks for a fresh link,
/// since the old one has usually expired.
pub(super) fn retry_job(core: &Handle, id: &str) -> Result<crate::ingest::Job, (u16, String)> {
    let app = core.app();
    let Some(job) = app.ingest.list().into_iter().find(|j| j.id == id) else {
        return Err((404, "job not found".into()));
    };
    if !matches!(job.state.as_str(), "failed" | "cancelled") {
        return Err((
            409,
            "Only a failed or cancelled download can be tried again".into(),
        ));
    }
    let mut url = job.url.clone();
    if let Some(rest) = job.source.strip_prefix("torbox:") {
        let mut parts = rest.split(':').map(|p| p.parse::<u64>().unwrap_or(0));
        let (tid, fid) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
        let Some(tb) = app.torbox.as_ref() else {
            return Err((503, "TorBox is not set up".into()));
        };
        url = tb.request_dl(tid, fid).map_err(|_| {
            (
                502,
                "TorBox didn't give a fresh link. Try again later.".to_string(),
            )
        })?;
    }
    app.ingest.add_job(crate::ingest::NewJob {
        url,
        kind: if job.kind == "auto" {
            String::new()
        } else {
            job.kind.clone()
        },
        title: job.title.clone(),
        year: job.year,
        season: job.season,
        episode: job.episode,
        source: job.source.clone(),
    })
}

pub(super) fn torbox_list(core: &Handle) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return json(
            200,
            &crate::jobj! {
                "configured" => false,
                "deepseek" => false,
                "torrents" => Vec::<Value>::new(),
            },
        );
    };
    match tb.my_list() {
        Ok(list) => json(
            200,
            &crate::jobj! {
                "configured" => true,
                "deepseek" => tb.has_deepseek(),
                "torrents" => list.iter().map(|t| t.to_json()).collect::<Vec<_>>(),
            },
        ),
        Err(e) => err(502, &e),
    }
}

pub(super) fn torbox_add(core: &Handle, req: &Request) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match tb.create_torrent(b.s("magnet")) {
        Ok(created) => json(
            200,
            &crate::jobj! { "ok" => true, "torrent" => created.to_json() },
        ),
        Err(e) => err(400, &e),
    }
}

pub(super) fn torbox_download(core: &Handle, req: &Request) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let tid = b.n("torrent_id") as u64;
    let fid = b.n("file_id") as u64;
    if tid == 0 {
        return err(400, "torrent_id is required");
    }
    let url = match tb.request_dl(tid, fid) {
        Ok(u) => u,
        Err(e) => return err(502, &e),
    };
    let new_job = job_from_body(&b, url, "", format!("torbox:{tid}:{fid}"));
    match core.app().ingest.add_job(new_job) {
        Ok(job) => json(200, &crate::jobj! { "job" => job.to_json(), "ok" => true }),
        Err((s, m)) => err(s, &m),
    }
}

pub(super) fn torbox_delete(core: &Handle, req: &Request) -> Response {
    let Some(tb) = core.app().torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let tid = b.n("torrent_id") as u64;
    if tid == 0 {
        return err(400, "torrent_id is required");
    }
    match tb.delete_torrent(tid) {
        Ok(()) => {
            let app = core.app();
            if let Ok(removed) = app.library.prune_torbox_torrent(tid) {
                for (file_id, identity) in removed {
                    if let Some(v2) = app.v2_dir() {
                        crate::thumbs_v2::remove(&v2, &file_id);
                    }
                    if let (Some(cache), Some(rest)) =
                        (app.cache.as_ref(), identity.strip_prefix("torbox:"))
                    {
                        let mut parts = rest.split(':');
                        if let (Some(hash), Some(fid), Some(size)) =
                            (parts.next(), parts.next(), parts.next())
                        {
                            if let Ok(size) = size.parse() {
                                let key =
                                    coreplayer::io::CacheKey::new(format!("tb_{hash}_{fid}"), size);
                                cache.evict(&key);
                            }
                        }
                    }
                }
            }
            app.sync_torbox_library();
            ok()
        }
        Err(e) => err(502, &e),
    }
}

pub(super) fn torbox_discover(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    let Some(tb) = app.torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let is_show = req.query("kind").unwrap_or("movie") == "show";
    let season = req
        .query("season")
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1);
    let episode = req
        .query("episode")
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1);
    let imdb_id = if let Some(im) = req.query("imdb").filter(|s| !s.trim().is_empty()) {
        im.trim().to_string()
    } else if let Some(tid) = req.query("tmdb").and_then(|s| s.parse::<i64>().ok()) {
        let Some(tmdb) = app.tmdb.as_ref() else {
            return err(503, "TMDB is not configured");
        };
        let k = if is_show { Kind::Show } else { Kind::Movie };
        match tmdb.imdb_id(k, tid) {
            Some(id) => id,
            None => return err(404, "No IMDb ID found for this title on TMDB"),
        }
    } else {
        return err(400, "Pass tmdb or imdb query parameter");
    };
    match tb.discover(is_show, &imdb_id, season, episode) {
        Ok(list) => json(
            200,
            &crate::jobj! {
                "imdb" => imdb_id,
                "releases" => list.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
            },
        ),
        Err(e) => err(502, &e),
    }
}

pub(super) fn torbox_grab(core: &Handle, req: &Request) -> Response {
    let app = core.app();
    let Some(tb) = app.torbox.as_ref() else {
        return err(503, "TorBox is not configured (set TORBOX_KEY)");
    };
    let b = match json_body(req) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let hash = b.s("hash");
    let filename = b.s("filename");
    let mode = b.s("mode");
    let grabbed = match tb.grab_hash(hash, filename) {
        Ok(g) => g,
        Err(e) => return err(502, &e),
    };
    if !grabbed.ready {
        return json(
            200,
            &crate::jobj! { "ok" => true, "ready" => false, "torrent_id" => grabbed.torrent_id as i64 },
        );
    }
    let core_path = format!("torbox/{}/{}", grabbed.torrent_id, grabbed.file_id);
    let item_id = format!("tb_{}_{}", grabbed.torrent_id, grabbed.file_id);
    let tmdb_id = b.n("tmdb") as i64;
    let title_str = if b.s("title").is_empty() {
        &grabbed.file_name
    } else {
        b.s("title")
    };
    let year = b.n("year") as i32;
    let probed_media = app
        .probes
        .get(&hash.to_ascii_lowercase())
        .and_then(|(m, _)| m);
    let need_bg = probed_media.is_none();
    tb.seed_enrich(
        &item_id,
        title_str,
        year,
        (tmdb_id > 0).then_some(tmdb_id),
        probed_media,
    );
    app.sync_torbox_library();
    if need_bg {
        tb.ensure_enriched(
            &item_id,
            grabbed.torrent_id,
            grabbed.file_id,
            title_str,
            &grabbed.file_name,
            year,
            (tmdb_id > 0).then_some(tmdb_id),
        );
    }
    let (title_id, edition_id) = grabbed_title(app, grabbed.torrent_id, grabbed.file_id);
    let mut out = crate::jobj! {
        "core_path" => core_path,
        "edition_id" => edition_id,
        "file_id" => grabbed.file_id as i64,
        "ok" => true,
        "ready" => true,
        "title_id" => title_id,
        "torrent_id" => grabbed.torrent_id as i64,
    };
    if mode == "stream" {
        out.push("file_name", grabbed.file_name);
        return json(200, &out);
    }
    let Some(url) = grabbed.download_url else {
        return err(502, "TorBox did not return a download link");
    };
    let new_job = job_from_body(
        &b,
        url,
        &grabbed.file_name,
        format!("torbox:{}:{}", grabbed.torrent_id, grabbed.file_id),
    );
    match app.ingest.add_job(new_job) {
        Ok(job) => {
            out.push("job", job.to_json());
            json(200, &out)
        }
        Err((s, m)) => err(s, &m),
    }
}

/// The library title and edition a just-grabbed TorBox file landed in ("" until synced).
fn grabbed_title(app: &App, torrent_id: u64, file_id: u64) -> (String, String) {
    let lib = &app.library;
    let found = lib
        .cloud_file(torrent_id, file_id)
        .ok()
        .flatten()
        .and_then(|c| lib.get_file(&c.file_id).ok().flatten())
        .and_then(|f| lib.get_edition(&f.edition_id).ok().flatten());
    match found {
        Some(e) => (e.title_id, e.id),
        None => (String::new(), String::new()),
    }
}
