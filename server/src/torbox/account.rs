//! The TorBox account: what is in it, putting something in, taking it out, and the links its
//! files are fetched by.

use crate::library::folder::{ext, VIDEO_EXT};
use crate::web::{self, Question};
use shared::json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TORBOX: &str = "https://api.torbox.app";
const PATIENCE_SECS: u32 = 25;
/// How long a link TorBox gave is used again.
const LINK_LASTS: Duration = Duration::from_secs(20 * 60);
/// A listing older than this is still used, while a new one is fetched.
const LISTING_LASTS: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentFile {
    pub id: u64,
    pub name: String,
    pub short_name: String,
    pub size: u64,
    pub is_video: bool,
}

/// Something in the account. Its files are sorted, films first and the largest of them first.
#[derive(Clone, Debug, PartialEq)]
pub struct Torrent {
    pub id: u64,
    pub name: String,
    pub hash: String,
    pub size: u64,
    pub progress: f64,
    pub state: String,
    pub cached: bool,
    pub ready: bool,
    pub files: Vec<TorrentFile>,
}

/// What TorBox said to something put in. Its id is 0 when TorBox didn't tell.
pub struct Added {
    pub torrent_id: u64,
    pub hash: String,
    pub detail: String,
}

/// Why TorBox gave no link.
#[derive(Debug)]
pub enum NoLink {
    /// It couldn't be asked: that says nothing about the file.
    OutOfReach(String),
    Refused(String),
}

pub struct Account {
    base: String,
    key: String,
    links: Mutex<HashMap<(u64, u64), (String, Instant)>>,
    listing: Mutex<Option<(Vec<Torrent>, Instant)>>,
    listing_again: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Account {
    /// `base`: another address TorBox is at, for tests.
    pub fn new(key: String, base: Option<String>) -> Account {
        let base = base.unwrap_or_else(|| TORBOX.into());
        Account {
            base: format!("{}/v1/api/torrents", base.trim_end_matches('/')),
            key,
            links: Mutex::default(),
            listing: Mutex::default(),
            listing_again: AtomicBool::new(false),
        }
    }

    /// A question for TorBox, with the account's key.
    fn question(&self, what: &str) -> Question<'_> {
        let question = web::ask(&format!("{}/{what}", self.base));
        question.key(&self.key).within(PATIENCE_SECS).refusals_too()
    }

    fn look_up(&self, what: &str) -> Result<Value, String> {
        granted(&self.question(what).answer()?).map(data)
    }

    /// Everything in the account, newest first, as TorBox says right now.
    pub fn torrents_now(&self) -> Result<Vec<Torrent>, String> {
        let data = self.look_up("mylist?bypass_cache=true")?;
        let Value::Arr(items) = data else {
            return Err("missing torrent list".into());
        };
        let mut all = items.iter().map(listed).collect::<Result<Vec<_>, _>>()?;
        all.sort_by_key(|t| std::cmp::Reverse(t.id));
        *lock(&self.listing) = Some((all.clone(), Instant::now()));
        Ok(all)
    }

    /// Everything in the account, from the last listing when there is one: nobody waits for
    /// TorBox to say it again.
    pub fn torrents(self: &Arc<Account>) -> Result<Vec<Torrent>, String> {
        let last = lock(&self.listing).clone();
        let Some((all, at)) = last else {
            return self.torrents_now();
        };
        if at.elapsed() >= LISTING_LASTS && !self.listing_again.swap(true, Ordering::AcqRel) {
            let me = self.clone();
            let list = move || {
                let _ = me.torrents_now();
                me.listing_again.store(false, Ordering::Release);
            };
            let thread = std::thread::Builder::new().name("torbox-list-refresh".into());
            if thread.spawn(list).is_err() {
                self.listing_again.store(false, Ordering::Release);
            }
        }
        Ok(all)
    }

    pub fn torrent(&self, id: u64) -> Result<Option<Torrent>, String> {
        let data = self.look_up(&format!("mylist?id={id}&bypass_cache=true"))?;
        Ok(Torrent::read(&data).or_else(|| data.arr().iter().find_map(Torrent::read)))
    }

    /// Which of these releases TorBox has ready for anyone who asks.
    pub fn ready_at_torbox(&self, hashes: &[String]) -> Result<HashSet<String>, String> {
        let hashes = hashes.join(",");
        let data = self.look_up(&format!("checkcached?hash={hashes}&format=list"))?;
        let ready = data.arr().iter().map(|r| r.s("hash").to_ascii_lowercase());
        Ok(ready.collect())
    }

    /// Puts a magnet link in the account. `if_ready`: only when TorBox needn't fetch it first.
    pub fn add(&self, magnet: &str, if_ready: bool) -> Result<Added, String> {
        let magnet = magnet.trim();
        if !magnet.starts_with("magnet:?") {
            return Err("Expected a magnet:? link".into());
        }
        let mut form = vec![("magnet", magnet), ("seed", "3"), ("allow_zip", "false")];
        if if_ready {
            form.push(("add_only_if_cached", "true"));
        }
        let reply = granted(&self.question("createtorrent").form(form).answer()?)?;
        *lock(&self.listing) = None;
        let detail = reply.s("detail").to_string();
        let it = data(reply);
        Ok(Added {
            torrent_id: it.n("torrent_id") as u64,
            hash: it.s("hash").into(),
            detail,
        })
    }

    /// Puts a release in the account and gives its id there: 0 while TorBox doesn't list it.
    pub fn add_release(&self, hash: &str, if_ready: bool) -> Result<u64, String> {
        let added = self.add(&format!("magnet:?xt=urn:btih:{hash}"), if_ready)?;
        if added.torrent_id > 0 {
            return Ok(added.torrent_id);
        }
        let all = self.torrents_now()?;
        let it = all.iter().find(|t| t.hash.eq_ignore_ascii_case(hash));
        Ok(it.map_or(0, |t| t.id))
    }

    pub fn delete(&self, torrent: u64) -> Result<(), String> {
        let mut order = Value::obj();
        order.push("torrent_id", torrent as i64);
        order.push("operation", "delete");
        granted(&self.question("controltorrent").send(&order).answer()?)?;
        lock(&self.links).retain(|&(t, _), _| t != torrent);
        *lock(&self.listing) = None;
        Ok(())
    }

    /// The link to a file: the last one while it is still good.
    pub fn link(&self, torrent: u64, file: u64) -> Result<String, NoLink> {
        let last = lock(&self.links).get(&(torrent, file)).cloned();
        match last {
            Some((link, at)) if at.elapsed() < LINK_LASTS => Ok(link),
            _ => self.new_link(torrent, file),
        }
    }

    /// Asks TorBox for a new link to a file, which may lead to another server than the last.
    pub fn new_link(&self, torrent: u64, file: u64) -> Result<String, NoLink> {
        let url = format!(
            "{}/requestdl?token={}&torrent_id={torrent}&file_id={file}&zip_link=false",
            self.base,
            web::url_encoded(&self.key)
        );
        let question = web::ask(&url).within(PATIENCE_SECS).refusals_too();
        let answer = question.answer().map_err(NoLink::OutOfReach)?;
        // A page in place of an answer comes from something in front of TorBox, in an outage.
        let from_torbox = answer.trim_ascii_start().starts_with(b"{");
        let no = |why| match from_torbox {
            true => NoLink::Refused(why),
            false => NoLink::OutOfReach(why),
        };
        let given = granted(&answer).map(data).map_err(no)?;
        let link = given.str().unwrap_or("").trim().to_string();
        let http = link.starts_with("https://") || link.starts_with("http://");
        if !http || link.bytes().any(|b| b.is_ascii_control()) {
            let why = "TorBox returned an invalid download URL";
            return Err(NoLink::Refused(why.into()));
        }
        let kept = (link.clone(), Instant::now());
        lock(&self.links).insert((torrent, file), kept);
        Ok(link)
    }
}

/// TorBox's reply, unless it says no.
fn granted(answer: &[u8]) -> Result<Value, String> {
    let reply = web::read_json(answer)?;
    if yes(&reply, "success") {
        return Ok(reply);
    }
    let why = [reply.s("detail"), reply.s("error"), "TorBox refused"];
    let why = why.into_iter().find(|w| !w.is_empty());
    Err(why.unwrap_or_default().into())
}

fn data(reply: Value) -> Value {
    let Value::Obj(parts) = reply else {
        return Value::Null;
    };
    let data = parts.into_iter().find(|(name, _)| name == "data");
    data.map_or(Value::Null, |(_, v)| v)
}

fn yes(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::bool).unwrap_or(false)
}

/// One of the account's listing. Something ready whose files TorBox doesn't name fails the
/// whole listing: its films would look as if they had gone.
fn listed(v: &Value) -> Result<Torrent, String> {
    let t = Torrent::read(v).ok_or("invalid torrent in listing")?;
    let unclear = |f: &Value| {
        let number = |k| f.get(k).and_then(Value::num);
        let nameless = f.s("name").is_empty() && f.s("short_name").is_empty();
        nameless || number("id").is_none() || number("size").is_none()
    };
    let files = v.get("files").map(Value::arr).unwrap_or_default();
    if t.ready && (t.hash.trim().is_empty() || files.is_empty() || files.iter().any(unclear)) {
        return Err("incomplete file listing for ready torrent".into());
    }
    Ok(t)
}

impl Torrent {
    fn read(v: &Value) -> Option<Torrent> {
        let id = Some(v.n("id") as u64).filter(|&id| id > 0)?;
        let progress = v.n("progress").clamp(0.0, 1.0);
        let files = v.get("files").map(Value::arr).unwrap_or_default();
        let mut files: Vec<TorrentFile> = files.iter().map(TorrentFile::read).collect();
        files.sort_by_key(|f| std::cmp::Reverse((f.is_video, f.size)));
        Some(Torrent {
            id,
            name: v.s("name").into(),
            hash: v.s("hash").into(),
            size: v.n("size") as u64,
            progress,
            state: v.s("download_state").into(),
            cached: yes(v, "cached"),
            ready: yes(v, "download_present") || yes(v, "download_finished") || progress >= 1.0,
            files,
        })
    }

    /// The film called `name` in it, else its largest.
    pub fn film(&self, name: &str) -> Option<&TorrentFile> {
        let is = |n: &str| n.eq_ignore_ascii_case(name.trim());
        let films = || self.files.iter().filter(|f| f.is_video);
        let named = films().find(|f| is(&f.short_name) || is(&f.name));
        named.or_else(|| films().next())
    }

    pub fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("id", self.id as i64);
        o.push("name", self.name.as_str());
        o.push("hash", self.hash.as_str());
        o.push("size", self.size as i64);
        o.push("progress", self.progress);
        o.push("state", self.state.as_str());
        o.push("cached", self.cached);
        o.push("ready", self.ready);
        let files = self.files.iter().map(TorrentFile::to_json);
        o.push("files", files.collect::<Vec<_>>());
        o
    }
}

impl TorrentFile {
    fn read(v: &Value) -> TorrentFile {
        let name = v.s("name");
        let short_name = match v.s("short_name") {
            "" => name.rsplit(['/', '\\']).next().unwrap_or(name),
            short => short,
        };
        TorrentFile {
            id: v.n("id") as u64,
            name: name.into(),
            short_name: short_name.into(),
            size: v.n("size") as u64,
            is_video: VIDEO_EXT.contains(&ext(short_name).as_str()),
        }
    }

    fn to_json(&self) -> Value {
        let mut o = Value::obj();
        o.push("id", self.id as i64);
        o.push("name", self.name.as_str());
        o.push("short_name", self.short_name.as_str());
        o.push("size", self.size as i64);
        o.push("is_video", self.is_video);
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// The account at a TorBox that answers one question, with `body`.
    fn account(body: &str) -> Account {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.read(&mut [0u8; 4096]);
            let _ = s.write_all(reply.as_bytes());
        });
        Account::new("test-key".into(), Some(base))
    }

    #[test]
    fn the_listing_puts_films_first() {
        let at = account(
            r#"{"success":true,"data":[{"id":10,"name":"Example.2024","hash":"abc","size":5000,"progress":1.0,"download_state":"cached","cached":true,"download_present":true,"files":[{"id":1,"name":"Example/readme.txt","short_name":"readme.txt","size":100},{"id":2,"name":"Example/Example.2024.mkv","short_name":"Example.2024.mkv","size":4900}]}]}"#,
        );
        let all = at.torrents_now().unwrap();
        assert_eq!((all.len(), all[0].id), (1, 10));
        assert!(all[0].cached && all[0].ready);
        assert_eq!(all[0].files[0].id, 2);
        assert!(all[0].files[0].is_video && !all[0].files[1].is_video);
    }

    #[test]
    fn an_unclear_listing_is_not_kept() {
        let at =
            account(r#"{"success":true,"data":[{"id":1,"hash":"abc","progress":1,"files":null}]}"#);
        assert!(at.torrents_now().is_err());
        assert!(lock(&at.listing).is_none());
    }

    #[test]
    fn a_link_is_asked_for_once() {
        let at = account(r#"{"success":true,"data":"https://cdn.example.invalid/movie.mkv"}"#);
        // The second time nobody would answer.
        for _ in 0..2 {
            let link = at.link(10, 2).unwrap();
            assert_eq!(link, "https://cdn.example.invalid/movie.mkv");
        }
    }

    #[test]
    fn no_new_link_in_an_outage_is_not_a_refusal() {
        let nobody = Account::new("test-key".into(), Some("http://127.0.0.1:1".into()));
        let page = account("<html>502 Bad Gateway</html>");
        let no = account(r#"{"success":false,"detail":"not found"}"#);
        let ask = |at: &Account| at.new_link(10, 2);
        assert!(matches!(ask(&nobody), Err(NoLink::OutOfReach(_))));
        assert!(matches!(ask(&page), Err(NoLink::OutOfReach(_))));
        assert!(matches!(ask(&no), Err(NoLink::Refused(_))));
    }
}
