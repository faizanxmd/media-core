//! Stand-ins on loopback for everything the server talks to: TMDB, the release index,
//! TorBox and the AI. Nothing leaves the machine.

use server::json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type Answer = dyn Fn(&str, &str, &str) -> Option<String> + Send + Sync;

/// A stand-in server: `answer(method, path, body)` gives a 200 body or `None` (404).
/// Every request is recorded as `METHOD path body`.
pub struct Fake {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Fake {
    pub fn start(answer: Arc<Answer>) -> Fake {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = ln.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stop_bg, seen_bg) = (stop.clone(), seen.clone());
        std::thread::spawn(move || {
            ln.set_nonblocking(true).unwrap();
            while !stop_bg.load(Ordering::Relaxed) {
                let Ok((mut s, _)) = ln.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let mut len = 0usize;
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                        break;
                    }
                    if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                let _ = r.read_exact(&mut body);
                let body = String::from_utf8_lossy(&body).to_string();
                seen_bg
                    .lock()
                    .unwrap()
                    .push(format!("{method} {path} {body}"));
                let (status, out) = match answer(&method, &path, &body) {
                    Some(b) => ("200 OK", b),
                    None => ("404 Not Found", "{}".to_string()),
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
            }
        });
        Fake { addr, seen, stop }
    }

    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub const H_REMUX: &str = "1111111111111111111111111111111111111111";
pub const H_IMAX: &str = "2222222222222222222222222222222222222222";
pub const H_1080: &str = "3333333333333333333333333333333333333333";
pub const H_FRENCH: &str = "4444444444444444444444444444444444444444";

/// TMDB as far as these tests go: "Arrival" (2016), "Star Wars" and "Dark" exist, and it
/// answers any other film's name with an unrelated one first. Dark has two seasons out: three
/// episodes aired in the first, one of two in the second.
pub fn tmdb(_: &str, path: &str, _: &str) -> Option<String> {
    let p = path.split('?').next().unwrap_or("");
    let body = match p {
        "/3/search/multi" if path.contains("query=Arrival") => {
            r#"{"results":[{"id":329865,"media_type":"movie","title":"Arrival","release_date":"2016-11-11"},{"id":99,"media_type":"person","name":"Someone"},{"id":70523,"media_type":"tv","name":"Dark","first_air_date":"2017-12-01"}]}"#
        }
        "/3/search/movie" if path.contains("query=Arrival") => {
            r#"{"results":[{"id":329865,"title":"Arrival","release_date":"2016-11-11","poster_path":"/arr.jpg","overview":"Linguist meets visitors."}]}"#
        }
        "/3/search/movie" => {
            r#"{"results":[{"id":11,"title":"Star Wars","release_date":"1977-05-25"},{"id":329865,"title":"Arrival","release_date":"2016-11-11"}]}"#
        }
        "/3/search/tv" if path.contains("query=Dark") => {
            r#"{"results":[{"id":70523,"name":"Dark","first_air_date":"2017-12-01"}]}"#
        }
        "/3/movie/11" => r#"{"id":11,"title":"Star Wars","release_date":"1977-05-25"}"#,
        "/3/movie/329865" => {
            r#"{"id":329865,"title":"Arrival","release_date":"2016-11-11","overview":"Linguist meets visitors.","poster_path":"/arr.jpg","runtime":116,"original_language":"en","genres":[{"name":"Drama"}],"credits":{"cast":[{"name":"Made Up Actor","character":"Linguist"}],"crew":[{"name":"Made Up Director","job":"Director"}]},"external_ids":{"imdb_id":"tt2543164"}}"#
        }
        "/3/movie/329865/external_ids" => r#"{"imdb_id":"tt2543164"}"#,
        "/3/tv/70523/external_ids" => r#"{"imdb_id":"tt5753856"}"#,
        "/3/tv/70523/season/1" => {
            r#"{"name":"Season 1","episodes":[{"episode_number":1,"name":"Secrets","air_date":"2017-12-01"},{"episode_number":2,"name":"Lies","air_date":"2017-12-01"},{"episode_number":3,"name":"Past and Present","air_date":"2017-12-01"}]}"#
        }
        "/3/tv/70523" => {
            r#"{"id":70523,"name":"Dark","first_air_date":"2017-12-01","status":"Ended","original_language":"de","episode_run_time":[60],"seasons":[{"season_number":0,"episode_count":4,"air_date":"2017-11-01"},{"season_number":1,"episode_count":3,"name":"Season 1","air_date":"2017-12-01"},{"season_number":2,"episode_count":2,"name":"Season 2","air_date":"2019-06-21"},{"season_number":3,"episode_count":8,"air_date":"2099-01-01"}],"last_episode_to_air":{"season_number":2,"episode_number":1},"external_ids":{"imdb_id":"tt5753856"}}"#
        }
        _ => return None,
    };
    Some(body.to_string())
}

fn stream(name: &str, title: &str, hash: &str) -> String {
    format!(
        r#"{{"name":"Torrentio\n{name}","title":"{title}","infoHash":"{hash}","behaviorHints":{{"filename":"{}.mkv"}}}}"#,
        title.split("\\n").next().unwrap_or(title)
    )
}

pub fn torrentio(_: &str, path: &str, _: &str) -> Option<String> {
    if path.starts_with("/stream/series/tt5753856:2:1.json") {
        let one = stream("1080p", "Dark.S02E01.1080p.WEB-DL-GRP", H_1080);
        return Some(format!(r#"{{"streams":[{one}]}}"#));
    }
    if !path.starts_with("/stream/movie/tt2543164.json") {
        return None;
    }
    let list = [
        stream(
            "4k DV",
            "Arrival.2016.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos.7.1-GRP\\n\u{1F464} 40 \u{1F4BE} 78.0 GB",
            H_REMUX,
        ),
        stream(
            "4k DV",
            "Arrival.2016.IMAX.2160p.WEB-DL.DV.DDP5.1.Atmos-GRP\\n\u{1F464} 90 \u{1F4BE} 21.0 GB",
            H_IMAX,
        ),
        stream(
            "1080p",
            "Arrival.2016.1080p.WEB-DL.DDP5.1-GRP\\n\u{1F464} 300 \u{1F4BE} 7.5 GB",
            H_1080,
        ),
        stream(
            "4k HDR",
            "Arrival.2016.FRENCH.2160p.WEB-DL.HDR.DDP5.1-GRP\\n\u{1F464} 12 \u{1F4BE} 19.0 GB",
            H_FRENCH,
        ),
    ];
    Some(format!(r#"{{"streams":[{}]}}"#, list.join(",")))
}

pub fn torbox(_: &str, path: &str, _: &str) -> Option<String> {
    if path.starts_with("/v1/api/torrents/checkcached") {
        return Some(format!(
            r#"{{"success":true,"data":[{{"hash":"{H_IMAX}"}},{{"hash":"{H_1080}"}},{{"hash":"{H_FRENCH}"}}]}}"#
        ));
    }
    if path.starts_with("/v1/api/torrents/mylist") {
        return Some(r#"{"success":true,"data":[]}"#.into());
    }
    None
}

/// DeepSeek answering with a sensible reading plus things that must be dropped: an unknown
/// key, an unknown value and a long "unsupported" phrase. It is down when asked to be.
pub fn deepseek(_: &str, path: &str, input: &str) -> Option<String> {
    if path != "/chat" || input.contains("while the AI is down") {
        return None;
    }
    let content = r#"{"framing":{"value":"imax","required":false},"language":{"value":"english","required":true},"mastering":{"value":"best"},"hdr":{"value":"super-hdr","required":true},"unsupported":["make it look like the cinema I went to in 2016, the one with the very large screen downtown"]}"#;
    let content = if input.contains("two titles") {
        r#"{"titles":[{"title":"Dark","kind":"show","year":2017},{"title":"Arrival","kind":"movie","year":2016},{"title":"Dark","kind":"show","year":2017}]}"#
    } else if input.contains("arivl") {
        r#"{"titles":[{"title":"Arrival","kind":"movie","year":2016}]}"#
    } else {
        content
    };
    let mut msg = Value::obj();
    msg.push("content", content);
    let mut choice = Value::obj();
    choice.push("message", msg);
    let mut root = Value::obj();
    root.push("choices", Value::Arr(vec![choice]));
    Some(root.to_json())
}

const HASH_A: &str = "0123456789abcdef0123456789abcdef01234567";
const HASH_B: &str = "89abcdef0123456789abcdef0123456789abcdef";
/// TorBox skips videos under 50 MiB as samples.
pub const CLOUD_SIZE: u64 = 64 << 20;

/// A TorBox account with two films in it, which takes a third and gives up what it is told to.
pub fn torbox_account(cdn: String) -> Arc<Answer> {
    let has = Mutex::new(vec![
        (7, HASH_A, "Made.Up.Film.2021.2160p.WEB-DL"),
        (8, HASH_B, "A.Film.2024.1080p.WEB-DL"),
    ]);
    Arc::new(move |_, path, body| {
        let mut has = has.lock().unwrap();
        let one = |&(id, hash, name): &(u64, &str, &str)| {
            format!(
                r#"{{"id":{id},"name":"{name}","hash":"{hash}","size":{CLOUD_SIZE},"progress":1,"download_state":"cached","cached":true,"download_finished":true,"download_present":true,"files":[{{"id":3,"name":"{name}/{name}.mkv","short_name":"{name}.mkv","size":{CLOUD_SIZE}}}]}}"#
            )
        };
        let data = match path.strip_prefix("/v1/api/torrents/")? {
            p if p.starts_with("requestdl") => format!(r#""{cdn}""#),
            p if p.starts_with("checkcached") => {
                format!(r#"[{{"hash":"{H_IMAX}"}},{{"hash":"{H_1080}"}},{{"hash":"{H_FRENCH}"}}]"#)
            }
            p if p.starts_with("createtorrent") => {
                let hash = if body.contains(H_IMAX) {
                    H_IMAX
                } else {
                    H_1080
                };
                let id = if hash == H_IMAX { 9 } else { 10 };
                if !has.iter().any(|t| t.0 == id) {
                    has.push((id, hash, "Arrival.2016.IMAX.2160p.WEB-DL"));
                }
                format!(r#"{{"torrent_id":{id},"hash":"{hash}"}}"#)
            }
            p if p.starts_with("controltorrent") => {
                has.retain(|t| !body.contains(&format!(r#""torrent_id":{}"#, t.0)));
                "null".into()
            }
            p if p.starts_with("mylist?id=") => {
                let id = p["mylist?id=".len()..].split('&').next()?;
                one(has.iter().find(|t| t.0.to_string() == id)?)
            }
            p if p.starts_with("mylist") => {
                let all: Vec<_> = has.iter().map(one).collect();
                format!("[{}]", all.join(","))
            }
            _ => return None,
        };
        Some(format!(r#"{{"success":true,"data":{data}}}"#))
    })
}
