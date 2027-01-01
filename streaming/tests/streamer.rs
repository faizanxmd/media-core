//! Films from the network, through everything in between: the Planner, the Fetcher and the
//! Film Store against a server that misbehaves on purpose.

use shared::bytes::{ByteSource, HttpOptions, Renew, Who};
use shared::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use streaming::{CacheKey, FilmReader, KeyPicture, OpenFilm, Streamer, StreamerConfig};
use testing::*;

const MB: u64 = 1 << 20;

/// A folder that is gone afterwards.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("house-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Dir(d)
    }
    fn streamer(&self, max_mb: u64) -> Streamer {
        Streamer::new(StreamerConfig {
            max_bytes: max_mb * MB,
            min_free_bytes: 0,
            memory: 32 << 20,
            ..StreamerConfig::new(&self.0)
        })
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(streamer: &Streamer, server: &Server, size: u64) -> Arc<OpenFilm> {
    let http = HttpOptions {
        read_timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    };
    streamer.open(key(size), &server.url, http).unwrap()
}

fn key(size: u64) -> CacheKey {
    CacheKey::new("a film", size)
}

/// Reads `len` bytes at `at` and checks every one.
fn check(r: &FilmReader, data: &[u8], at: u64, len: u64) {
    let mut buf = vec![0u8; 100_000];
    let mut at = at as usize;
    let end = at + len as usize;
    while at < end {
        let most = buf.len().min(end - at);
        let n = r.read_at(at as u64, &mut buf[..most]).unwrap();
        assert!(n > 0);
        assert!(buf[..n] == data[at..at + n], "wrong bytes at {at}");
        at += n;
    }
}

/// An index with a key picture every second, for a film of `mb` MB at 1 MB a second.
fn index(film: &OpenFilm, mb: u64, scrub_pictures: bool) {
    let pictures = (0..mb).map(|s| KeyPicture {
        at: s as f64,
        head: s * MB,
        byte: s * MB,
    });
    film.set_index(pictures.collect(), mb as f64, scrub_pictures);
}

fn until(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < end, "not in {secs} s: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn what_arrived_once_plays_without_the_server() {
    let dir = Dir::new("again");
    let data = Arc::new(pattern(6 << 20));
    let size = data.len() as u64;
    let server = serve(data.clone(), Mood::KeepAlive);
    {
        let streamer = dir.streamer(100);
        let film = open(&streamer, &server, size);
        let r = film.reader(Who::Watching);
        r.will_read(0);
        check(&r, &data, 0, size);
        drop((r, film));
        assert!(streamer.wait_closed(&key(size), Duration::from_secs(5)));
        assert_eq!(streamer.cached_bytes(&key(size)), size);
    }
    server.fault(Some(Mood::GoneAfter(0)));
    // Another run of the program finds it.
    let streamer = dir.streamer(100);
    let film = open(&streamer, &server, size);
    assert_eq!(film.coverage().cached_bytes, size);
    check(&film.reader(Who::Watching), &data, 0, size);
}

#[test]
fn everyone_in_the_house_shares_one_download() {
    let dir = Dir::new("shared");
    let data = Arc::new(pattern(8 << 20));
    let server = serve(data.clone(), Mood::KeepAlive);
    let streamer = dir.streamer(100);
    let film = open(&streamer, &server, data.len() as u64);
    std::thread::scope(|s| {
        for who in [Who::Watching, Who::Watching, Who::Copying] {
            let r = film.reader(who);
            let data = &data;
            s.spawn(move || {
                r.will_read(0);
                check(&r, data, 0, data.len() as u64);
            });
        }
    });
    let net = film.reader(Who::Looking).stats().net_bytes;
    assert!(net <= data.len() as u64 + 2 * MB, "{net} bytes came");
}

#[test]
fn a_film_bigger_than_its_room_still_plays_to_the_end() {
    let dir = Dir::new("small");
    let data = Arc::new(pattern(80 << 20));
    let server = serve(data.clone(), Mood::KeepAlive);
    let streamer = dir.streamer(68);
    let film = open(&streamer, &server, data.len() as u64);
    index(&film, 80, false);
    let r = film.reader(Who::Watching);
    r.will_read(0);
    check(&r, &data, 0, data.len() as u64);
    // Room comes back only where a dropped piece frees its place in the file.
    if streamer.punch_hole_supported() {
        assert!(
            streamer.disk_usage() <= 68 * MB,
            "{}",
            streamer.disk_usage()
        );
    }
}

#[test]
fn no_room_on_the_disk_means_playing_from_memory() {
    let dir = Dir::new("full");
    let data = Arc::new(pattern(60 << 20));
    let server = serve(data.clone(), Mood::KeepAlive);
    let streamer = Streamer::new(StreamerConfig {
        min_free_bytes: u64::MAX / 2,
        memory: 16 << 20,
        ..StreamerConfig::new(&dir.0)
    });
    let film = open(&streamer, &server, data.len() as u64);
    let r = film.reader(Who::Watching);
    r.will_read(0);
    check(&r, &data, 0, 40 * MB);
    let c = film.coverage();
    assert!(c.mem_bytes <= 20 * MB && c.cached_bytes == 0, "{c:?}");
    // And back again.
    r.will_read(0);
    check(&r, &data, 0, 10 * MB);
}

#[test]
fn an_open_page_brings_the_start_and_no_more() {
    let dir = Dir::new("page");
    let data = Arc::new(pattern(80 << 20));
    let server = serve(data.clone(), Mood::KeepAlive);
    let streamer = dir.streamer(200);
    let film = open(&streamer, &server, data.len() as u64);
    index(&film, 80, false);
    let r = film.reader(Who::Ready);
    r.will_read(10 * MB);
    let here = |film: &OpenFilm| film.coverage().cached_bytes + film.coverage().mem_bytes;
    until("the half minute from there", 10, || here(&film) >= 30 * MB);
    std::thread::sleep(Duration::from_millis(500));
    assert!(here(&film) <= 34 * MB, "{} came", here(&film));
    // Someone presses play: now the rest comes too.
    r.reads_as(Who::Watching);
    until("the rest", 20, || here(&film) == 80 * MB);
}

#[test]
fn a_look_brings_only_what_it_asked_for() {
    let dir = Dir::new("look");
    let data = Arc::new(pattern(40 << 20));
    let server = serve(data.clone(), Mood::KeepAlive);
    let streamer = dir.streamer(200);
    let film = open(&streamer, &server, data.len() as u64);
    let r = film.reader(Who::Looking);
    check(&r, &data, 20 * MB, 1000);
    std::thread::sleep(Duration::from_millis(400));
    let net = r.stats().net_bytes;
    assert!(net <= 4 * MB, "{net} bytes came for a look");
}

#[test]
fn where_the_finger_rests_is_there_when_it_lets_go() {
    let dir = Dir::new("landing");
    let data = Arc::new(pattern(80 << 20));
    let server = serve(data.clone(), Mood::KeepAlive);
    let streamer = dir.streamer(200);
    let film = open(&streamer, &server, data.len() as u64);
    index(&film, 80, false);
    let r = film.reader(Who::Dragging);
    film.landing(&[(60 * MB, 5 * MB)]);
    let here = |film: &OpenFilm| film.coverage().cached_bytes + film.coverage().mem_bytes;
    until("the landing place", 10, || here(&film) >= 5 * MB);
    let misses = r.stats().cache_misses;
    r.reads_as(Who::Watching);
    r.will_read(60 * MB);
    check(&r, &data, 60 * MB, 5 * MB);
    assert_eq!(r.stats().cache_misses, misses, "it had to wait");
}

#[test]
fn a_busy_server_is_asked_again_until_it_answers() {
    let dir = Dir::new("busy");
    let data = Arc::new(pattern(20 << 20));
    let server = serve(data.clone(), Mood::Good);
    let streamer = dir.streamer(200);
    let film = open(&streamer, &server, data.len() as u64);
    server.fault(Some(Mood::Busy));
    let r = film.reader(Who::Watching);
    std::thread::scope(|s| {
        let reading = s.spawn(|| {
            r.will_read(5 * MB);
            check(&r, &data, 5 * MB, MB);
            Instant::now()
        });
        std::thread::sleep(Duration::from_secs(3));
        let back = Instant::now();
        server.fault(None);
        let took = reading.join().unwrap().duration_since(back);
        assert!(took < Duration::from_millis(2600), "{took:?}");
    });
    let (events, _, _) = r.upstream_events(0);
    assert!(
        events.iter().any(|e| e.detail.contains("503")),
        "{events:?}"
    );
}

#[test]
fn a_connection_gone_quiet_does_not_hold_up_the_film() {
    let dir = Dir::new("quiet");
    let data = Arc::new(pattern(8 << 20));
    // The first connection sends 100 KB and stops for half a minute; the others are fine.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let good = serve(data.clone(), Mood::Good);
    let to = good
        .url
        .trim_start_matches("http://")
        .trim_end_matches("/clip");
    let to = to.to_string();
    let url = format!("http://{}/clip", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for (i, a) in l.incoming().flatten().enumerate() {
            let b = std::net::TcpStream::connect(&to).unwrap();
            let (mut a2, mut b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
            std::thread::spawn(move || std::io::copy(&mut a2, &mut b2));
            std::thread::spawn(move || {
                use std::io::Read;
                let (mut a, mut b) = (a, b);
                if i == 0 {
                    let _ = std::io::copy(&mut (&mut b).take(100 << 10), &mut a);
                    std::thread::sleep(Duration::from_secs(30));
                }
                let _ = std::io::copy(&mut b, &mut a);
                let _ = a.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    let streamer = dir.streamer(200);
    let film = streamer
        .open(key(data.len() as u64), &url, HttpOptions::default())
        .unwrap();
    let r = film.reader(Who::Watching);
    let t = Instant::now();
    check(&r, &data, 0, data.len() as u64);
    let (events, _, _) = r.upstream_events(0);
    assert!(
        t.elapsed() < Duration::from_secs(4),
        "{:?} {events:?}",
        t.elapsed()
    );
    assert!(r.stats().upstream.unwrap().timeouts > 0);
}

#[test]
fn only_a_film_nobody_has_open_can_be_deleted() {
    let dir = Dir::new("evict");
    let data = Arc::new(pattern(2 << 20));
    let size = data.len() as u64;
    let server = serve(data.clone(), Mood::Good);
    let streamer = dir.streamer(200);
    let film = open(&streamer, &server, size);
    let r = film.reader(Who::Watching);
    r.will_read(0);
    check(&r, &data, 0, size);
    assert_eq!(streamer.evict_inactive(&key(size)).unwrap(), None);
    drop((r, film));
    assert!(streamer.wait_closed(&key(size), Duration::from_secs(5)));
    assert_eq!(streamer.evict_inactive(&key(size)).unwrap(), Some(true));
    assert_eq!(streamer.evict_inactive(&key(size)).unwrap(), Some(false));
    assert_eq!(
        (streamer.cached_bytes(&key(size)), streamer.disk_usage()),
        (0, 0)
    );
}

#[test]
fn a_film_deleted_while_it_plays_stops_and_leaves_nothing() {
    let dir = Dir::new("delete");
    let data = Arc::new(pattern(20 << 20));
    let size = data.len() as u64;
    let server = serve(data.clone(), Mood::Good);
    let streamer = dir.streamer(200);
    let film = open(&streamer, &server, size);
    let r = film.reader(Who::Watching);
    r.will_read(0);
    check(&r, &data, 0, 4 * MB);
    until("some of it on disk", 10, || streamer.disk_usage() > 0);

    streamer.delete(&key(size)).unwrap();
    let mut buf = [0; 1000];
    let read = r.read_at(0, &mut buf);
    assert!(matches!(read, Err(shared::Error::Refused(_))), "{read:?}");
    assert!(film.is_gone());
    drop((r, film));
    // Wanted again at once: it starts from nothing.
    let film = open(&streamer, &server, size);
    assert!(!film.is_gone());
    let r = film.reader(Who::Watching);
    r.will_read(0);
    check(&r, &data, 0, size);
    drop((r, film));
    assert!(streamer.wait_closed(&key(size), Duration::from_secs(5)));

    // Closed: only what nobody wants goes, and not right after it was used.
    streamer.delete_others(&[], Duration::from_secs(60));
    streamer.delete_others(&[key(size)], Duration::ZERO);
    assert_eq!(streamer.cached_bytes(&key(size)), size);
    streamer.delete_others(&[], Duration::ZERO);
    assert_eq!(streamer.disk_usage(), 0);
    assert_eq!(streamer.cached_bytes(&key(size)), 0);
}

#[test]
fn a_new_film_takes_the_room_of_the_one_unused_longest() {
    let dir = Dir::new("oldest");
    let data = Arc::new(pattern(30 << 20));
    let size = data.len() as u64;
    let server = serve(data.clone(), Mood::KeepAlive);
    let streamer = dir.streamer(100);
    let named = |n: &str| CacheKey::new(n, size);
    for name in ["first", "second", "third", "fourth"] {
        let film = streamer
            .open(named(name), &server.url, HttpOptions::default())
            .unwrap();
        let r = film.reader(Who::Watching);
        r.will_read(0);
        check(&r, &data, 0, size);
        drop((r, film));
        assert!(streamer.wait_closed(&named(name), Duration::from_secs(5)));
    }
    assert_eq!(streamer.cached_bytes(&named("first")), 0);
    for name in ["second", "third", "fourth"] {
        assert_eq!(streamer.cached_bytes(&named(name)), size, "{name}");
    }
    assert!(streamer.disk_usage() <= 100 * MB);
}

#[test]
fn a_kept_film_arrives_whole_and_leaves_as_an_ordinary_file() {
    let size = 24 * MB + 777;
    let data = Arc::new(pattern(size as usize));
    let server = serve(data.clone(), Mood::Good);
    let dir = Dir::new("kept");
    // More than films may take: what is kept doesn't count.
    let streamer = dir.streamer(8);
    let film = open(&streamer, &server, size);
    film.keep(true);
    let keeping = film.reader(Who::Keeping);
    until("half of it", 20, || film.coverage().cached_bytes > size / 2);
    let to = dir.0.join("The Film.mkv");
    assert!(!streamer.move_out(&key(size), &to).unwrap(), "it was open");
    // Stopped half way, it stays; and it goes on from there.
    drop(keeping);
    std::thread::sleep(Duration::from_millis(500));
    let there = film.coverage().cached_bytes;
    let _keeping = film.reader(Who::Keeping);
    until("all of it", 20, || film.coverage().cached_bytes == size);
    assert!(there > size / 2);
    assert!(film.is_alone());
    drop((_keeping, film));
    assert!(streamer.wait_closed(&key(size), Duration::from_secs(5)));
    assert!(streamer.move_out(&key(size), &to).unwrap());
    assert!(std::fs::read(&to).unwrap() == *data);
    assert_eq!(streamer.cached_bytes(&key(size)), 0);
    assert_eq!(streamer.disk_usage(), 0);
    assert!(!streamer.move_out(&key(size), &to).unwrap(), "it was gone");
}

#[test]
fn a_kept_film_goes_on_to_the_disk_while_others_fill_what_films_may_take() {
    let dir = Dir::new("kept-beside");
    let streamer = dir.streamer(8);
    let named = |name: &str, size| CacheKey::new(name, size);
    let (small, big) = (8 * MB, 48 * MB);
    let open = |name: &str, size: u64| {
        let data = Arc::new(pattern(size as usize));
        let server = serve(data.clone(), Mood::Good);
        let film = streamer.open(named(name, size), &server.url, HttpOptions::default());
        (film.unwrap(), data, server)
    };
    let (watched, data, _server) = open("watched", small);
    let r = watched.reader(Who::Watching);
    check(&r, &data, 0, small);
    until("the watched film on disk", 10, || {
        streamer.disk_usage() >= small - MB
    });
    // More than fits in memory, so it has to get to the disk.
    let (kept, _data, _server) = open("kept", big);
    kept.keep(true);
    let _keeping = kept.reader(Who::Keeping);
    until("all of the kept film", 20, || {
        kept.coverage().cached_bytes == big
    });
}

#[test]
fn a_file_gone_from_the_server_is_said_at_once() {
    let dir = Dir::new("gone");
    let data = Arc::new(pattern(2 << 20));
    let server = serve(data.clone(), Mood::GoneAfter(0));
    let streamer = dir.streamer(200);
    let film = open(&streamer, &server, data.len() as u64);
    let t = Instant::now();
    let r = film.reader(Who::Watching).read_at(0, &mut [0; 10]);
    assert!(matches!(r, Err(Error::Refused(_))), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
}

#[test]
#[ignore = "slow soak"]
fn every_byte_is_right_whatever_the_server_does() {
    for seed in 1..=4u64 {
        let dir = Dir::new(&format!("chaos{seed}"));
        let data = Arc::new(pattern(80 << 20));
        let size = data.len() as u64;
        let server = serve(data.clone(), Mood::Chaos(seed));
        // Small enough that pieces are dropped and fetched again all the time.
        let streamer = dir.streamer(66);
        let film = open(&streamer, &server, size);
        index(&film, 80, true);
        std::thread::scope(|s| {
            for n in 0..3u64 {
                let who = [Who::Watching, Who::Looking, Who::Dragging][n as usize];
                let r = film.reader(who);
                let data = &data;
                s.spawn(move || {
                    let mut rng = Rng::new(seed * 10 + n);
                    let end = Instant::now() + Duration::from_secs(8);
                    while Instant::now() < end {
                        let at = rng.below(data.len() - (2 << 20)) as u64;
                        if who == Who::Watching {
                            r.will_read(at);
                        }
                        check(&r, data, at, 1 + rng.below(2 << 20) as u64);
                    }
                });
            }
        });
    }
}

/// A film whose link leads to `old`; asked for a new one, the answer is `new`.
fn open_renewable(streamer: &Streamer, old: &Server, new: &Server, size: u64) -> Arc<OpenFilm> {
    let fresh = new.url.clone();
    let http = HttpOptions {
        read_timeout: Duration::from_secs(20),
        renew: Some(Renew(Arc::new(move || Ok(fresh.clone())))),
        ..HttpOptions::default()
    };
    streamer.open(key(size), &old.url, http).unwrap()
}

#[test]
fn a_server_that_stops_answering_is_left_for_another() {
    for (name, fault) in [("mute", Mood::Silent), ("shut", Mood::Hangs)] {
        let dir = Dir::new(name);
        let data = Arc::new(pattern(24 << 20));
        let size = data.len() as u64;
        let old = serve(data.clone(), Mood::KeepAlive);
        let new = serve(data.clone(), Mood::KeepAlive);
        let streamer = dir.streamer(100);
        let film = open_renewable(&streamer, &old, &new, size);
        let r = film.reader(Who::Watching);
        old.fault(Some(fault));
        let before = *old.connections.lock().unwrap();
        let began = Instant::now();
        check(&r, &data, 12 * MB, MB);
        let took = began.elapsed();
        assert!(took < Duration::from_secs(8), "{name}: {took:?}");
        assert!(!new.asked.lock().unwrap().is_empty());
        let knocked = *old.connections.lock().unwrap() - before;
        assert!(
            knocked <= 12,
            "{name}: {knocked} connections to a dead server"
        );
    }
}

#[test]
fn without_a_new_link_the_old_server_is_asked_until_it_answers() {
    let dir = Dir::new("no-new-link");
    let data = Arc::new(pattern(24 << 20));
    let old = serve(data.clone(), Mood::KeepAlive);
    let streamer = dir.streamer(100);
    let tries = Arc::new(Mutex::new(0));
    let count = tries.clone();
    let http = HttpOptions {
        renew: Some(Renew(Arc::new(move || {
            *count.lock().unwrap() += 1;
            Err(Error::Http("no internet".into()))
        }))),
        ..HttpOptions::default()
    };
    let film = streamer
        .open(key(data.len() as u64), &old.url, http)
        .unwrap();
    let r = film.reader(Who::Watching);
    old.fault(Some(Mood::Hangs));
    let fault = old.fault.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(6));
        *fault.lock().unwrap() = None;
    });
    let began = Instant::now();
    check(&r, &data, 12 * MB, MB);
    assert!(began.elapsed() < Duration::from_secs(10));
    assert_eq!(*tries.lock().unwrap(), 1);
}

/// Like `open_renewable`, but `renew` says what the new link is.
fn open_with(
    streamer: &Streamer,
    url: &str,
    size: u64,
    renew: impl Fn() -> shared::Result<String> + Send + Sync + 'static,
) -> Arc<OpenFilm> {
    let http = HttpOptions {
        read_timeout: Duration::from_secs(20),
        renew: Some(Renew(Arc::new(renew))),
        ..HttpOptions::default()
    };
    streamer.open(key(size), url, http).unwrap()
}

#[test]
fn a_link_that_expires_while_the_internet_is_out_does_not_end_the_film() {
    // No new link while the internet is out; the server refuses the old one once it is back. The
    // second time the way to a new link takes a second longer to come back.
    for (name, longer) in [("cut-expired", 0), ("cut-expired-later", 1)] {
        let dir = Dir::new(name);
        let data = Arc::new(pattern(24 << 20));
        let size = data.len() as u64;
        let old = serve(data.clone(), Mood::KeepAlive);
        let new = serve(data.clone(), Mood::KeepAlive);
        let streamer = dir.streamer(100);
        let (fresh, began) = (new.url.clone(), Instant::now());
        let film = open_with(&streamer, &old.url, size, move || {
            if began.elapsed() < Duration::from_secs(5 + longer) {
                return Err(Error::Http("no internet".into()));
            }
            Ok(fresh.clone())
        });
        let r = film.reader(Who::Watching);
        old.fault(Some(Mood::Hangs));
        let fault = old.fault.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(5));
            *fault.lock().unwrap() = Some(Mood::GoneAfter(0));
        });
        check(&r, &data, 12 * MB, MB);
        let took = began.elapsed();
        assert!(took < Duration::from_secs(9 + longer), "{name}: {took:?}");
    }
}

#[test]
fn what_is_saved_plays_before_there_is_a_link_and_the_rest_comes_with_it() {
    let dir = Dir::new("no-link-yet");
    let data = Arc::new(pattern(24 << 20));
    let size = data.len() as u64;
    let server = serve(data.clone(), Mood::KeepAlive);
    let no_internet = || HttpOptions {
        renew: Some(Renew(Arc::new(|| Err(Error::Http("no internet".into()))))),
        ..HttpOptions::default()
    };
    // Nothing of it is here.
    let streamer = dir.streamer(100);
    assert!(streamer
        .open_saved(key(size), no_internet())
        .unwrap()
        .is_none());
    let film = open(&streamer, &server, size);
    check(&film.reader(Who::Looking), &data, 0, 2 * MB);
    drop(film);
    assert!(streamer.wait_closed(&key(size), Duration::from_secs(5)));
    drop(streamer);

    let streamer = dir.streamer(100);
    let asked = server.asked.lock().unwrap().len();
    let (fresh, began) = (server.url.clone(), Instant::now());
    let back = Duration::from_secs(2);
    let http = HttpOptions {
        renew: Some(Renew(Arc::new(move || match began.elapsed() < back {
            true => Err(Error::Http("no internet".into())),
            false => Ok(fresh.clone()),
        }))),
        ..HttpOptions::default()
    };
    let film = streamer.open_saved(key(size), http).unwrap().unwrap();
    let r = film.reader(Who::Watching);
    check(&r, &data, 0, 2 * MB);
    assert!(began.elapsed() < back, "the saved part waited");
    assert_eq!(server.asked.lock().unwrap().len(), asked);
    check(&r, &data, 12 * MB, MB);
    let took = began.elapsed();
    assert!(took >= back && took < Duration::from_secs(6), "{took:?}");
    // Someone else who has no link doesn't take away the one there is.
    let again = streamer.open_saved(key(size), no_internet()).unwrap();
    check(&again.unwrap().reader(Who::Watching), &data, 20 * MB, MB);
}

#[test]
fn no_new_links_are_asked_for_when_nobody_wants_the_film() {
    let dir = Dir::new("nobody");
    let data = Arc::new(pattern(24 << 20));
    let size = data.len() as u64;
    let old = serve(data, Mood::KeepAlive);
    let streamer = dir.streamer(100);
    let tries = Arc::new(Mutex::new(0));
    let count = tries.clone();
    let film = open_with(&streamer, &old.url, size, move || {
        *count.lock().unwrap() += 1;
        Err(Error::Http("no internet".into()))
    });
    let r = film.reader(Who::Watching);
    old.fault(Some(Mood::Hangs));
    std::thread::scope(|s| {
        s.spawn(|| r.read_at(12 * MB, &mut [0; 1000]));
        std::thread::sleep(Duration::from_secs(2));
        r.cancel();
    });
    drop(r);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(*tries.lock().unwrap(), 0);
}
