//! Plays pretend evenings through the real server and the real player, and times what a viewer
//! would see. Nothing leaves this computer.
//!
//! `cargo run --release -p rehearsal` plays them all; add part of a scene's name to play only
//! the ones that match. The numbers go to `target/rehearsal/<name>.tsv` with `--save <name>`,
//! so the same evenings can be compared before and after a change.

mod cable;
mod film;
mod home;
mod torbox;
mod viewer;

use film::Film;
use home::{place, Home, Line, OFFLINE};
use server::pictures::worker::make_missing;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use torbox::{CONNECTION_MBPS, LINE_MBPS};
use viewer::{open_page, wait, Freezes, Landing, Viewer};

/// Two hours, as long as a film is.
const HOURS: f64 = 2.0 * 3600.0;
const USUAL: f64 = 45.0;
const HEAVY: f64 = 63.0;
/// The film and the line of a real evening whose line went dead for some 20
/// seconds every few minutes.
const CUT_OUT: f64 = 57.0;
const CUT_OUT_LINE: Line = Line {
    mbps: 90.0,
    connection_mbps: 80.0,
};
const CUT_OUT_SECS: f64 = 22.0;
/// What everyone else at home may use.
const OTHERS: f64 = 20.0;
/// A scene that needs more than the cable to the TV carries, though TorBox brings enough.
const BATTLE: (std::ops::Range<f64>, f64) = (50.0..150.0, 97.0);
const CABLE_MBPS: f64 = 93.0;
const FAST_LINE: Line = Line {
    mbps: 300.0,
    connection_mbps: 120.0,
};
/// How long the offline film is: it has to fit on this disk.
const OFFLINE_SECS: f64 = 240.0;
/// Evenings played at the same time.
const AT_ONCE: usize = 12;
/// The line with nobody else on it.
const USUAL_LINE: Line = Line {
    mbps: LINE_MBPS,
    connection_mbps: CONNECTION_MBPS,
};

/// What one evening measured: a name and a number. NaN: it never happened.
type Notes = Vec<(String, f64)>;

struct Films {
    usual: Arc<Film>,
    heavy: Arc<Film>,
    cut_out: Arc<Film>,
    second: Arc<Film>,
    battle: Arc<Film>,
    offline: PathBuf,
}

struct Night<'a> {
    films: &'a Films,
    seed: u64,
    notes: Notes,
}

impl Night<'_> {
    fn note(&mut self, what: &str, n: f64) {
        self.notes.push((what.into(), n));
    }

    fn landing(&mut self, what: &str, l: Landing) {
        self.note(
            &format!("{what}: first picture, ms"),
            l.picture.unwrap_or(f64::NAN),
        );
        self.note(&format!("{what}: moving, ms"), l.moving.unwrap_or(f64::NAN));
    }

    fn freezes(&mut self, what: &str, f: Freezes) {
        self.note(&format!("{what}: freezes"), f.times as f64);
        self.note(&format!("{what}: frozen, s"), f.seconds);
    }

    fn asked(&mut self, h: &Home) {
        let most = h.torbox.most_asked();
        self.note("most requests to one server in a minute", most as f64);
    }

    /// A place in the film no other evening of this scene uses.
    fn place(&self, n: u64) -> f64 {
        let x = (self.seed * 97 + n * 61 + 13).wrapping_mul(2_654_435_761) % 1000;
        300.0 + x as f64 / 1000.0 * (HOURS - 900.0)
    }

    fn home(&self, film: &Arc<Film>, line: Line) -> (Home, String) {
        let h = Home::new(vec![film.clone()], line, None);
        let id = h.cloud_films().remove(0);
        let url = h.server.url(&id);
        (h, url)
    }

    /// Play, watch, jump around.
    fn evening(&mut self, film: Arc<Film>, line: Line) {
        let (h, url) = self.home(&film, line);
        let v = Viewer::play(&url, 0.0);
        self.landing("start", v.started(0.0));
        self.freezes("watching", v.sit(15.0));
        self.landing("skip 10 s", v.skip(10.0));
        for n in 0..5 {
            wait(1.0);
            self.landing("far jump", v.jump(self.place(n)));
            self.freezes("after a jump", v.sit(7.0));
        }
        self.asked(&h);
    }

    /// Someone looks for a scene: a jump every few seconds, for longer than a minute.
    fn restless(&mut self) {
        let film = self.films.usual.clone();
        let (h, url) = self.home(&film, USUAL_LINE);
        let v = Viewer::play(&url, 0.0);
        v.started(0.0);
        for n in 0..18 {
            self.landing("far jump", v.jump(self.place(n)));
            self.freezes("after a jump", v.sit(3.0));
        }
        self.asked(&h);
    }

    fn trouble(&mut self, after_jump: f64, silent: f64, watch: f64) {
        let film = self.films.usual.clone();
        let (h, url) = self.home(&film, USUAL_LINE);
        let v = Viewer::play(&url, 0.0);
        v.started(0.0);
        v.sit(5.0);
        v.jump(self.place(0));
        v.sit(after_jump);
        h.torbox.go_silent(silent);
        self.freezes("from the silence on", v.sit(watch));
        self.gave_up(&v, 0.0);
    }

    /// Three quick skips empty the TV, right before a scene too heavy for its cable.
    fn battle(&mut self) {
        let film = self.films.battle.clone();
        let h = Home::new(vec![film], FAST_LINE, None);
        let url = h.server.url(&h.cloud_films()[0]);
        let server = h.server.addr();
        let tv = cable::lay(server, CABLE_MBPS);
        let v = Viewer::play(&url.replace(&server.to_string(), &tv.to_string()), 0.0);
        self.landing("start", v.started(0.0));
        v.sit(14.0);
        v.player.skip(viewer::secs(10.0));
        wait(2.0);
        v.player.skip(viewer::secs(10.0));
        wait(0.4);
        self.landing("last of three skips", v.skip(10.0));
        self.freezes("in the battle", v.sit(110.0));
    }

    /// How much of the line it uses to get film in hand, and how much of it that is.
    fn saving_up(&mut self) {
        let film = self.films.cut_out.clone();
        let (h, url) = self.home(&film, CUT_OUT_LINE);
        let from = self.place(0);
        let v = Viewer::play(&url, from);
        v.started(from);
        let start = h.torbox.sent();
        let mut last = start;
        for till in [15, 30, 45, 60] {
            v.sit(15.0);
            let sent = h.torbox.sent();
            let mbps = |bytes: u64, secs: f64| bytes as f64 * 8.0 / 1e6 / secs;
            self.note(
                &format!("line used, {} to {till} s, Mbps", till - 15),
                mbps(sent - last, 15.0),
            );
            self.note(
                &format!("downloaded beyond what was watched by {till} s, s"),
                mbps(sent - start, CUT_OUT) - till as f64,
            );
            last = sent;
        }
    }

    /// The line goes dead, after each of these many seconds of watching.
    fn cutting_out(&mut self, watch: &[f64]) {
        let film = self.films.cut_out.clone();
        let (h, url) = self.home(&film, CUT_OUT_LINE);
        let from = self.place(0);
        let v = Viewer::play(&url, from);
        v.started(from);
        for secs in watch {
            self.freezes("before the line went dead", v.sit(*secs));
            h.torbox.go_down(CUT_OUT_SECS);
            self.freezes("from then on", v.sit(CUT_OUT_SECS + 18.0));
        }
        self.gave_up(&v, 0.0);
    }

    /// While the film is getting its reserve, somebody else starts a video.
    fn someone_joins(&mut self, router: bool) {
        let film = self.films.usual.clone();
        let h = Home::with_router(vec![film], USUAL_LINE, None, router);
        let url = h.server.url(&h.cloud_films()[0]);
        let v = Viewer::play(&url, 0.0);
        v.started(0.0);
        v.sit(35.0);
        let before = h.torbox.sent();
        let mut got = [(0.0, 0.0); 2];
        std::thread::scope(|s| {
            let phone = s.spawn(|| [5.0, 25.0].map(|secs| h.torbox.someone_else(OTHERS, secs)));
            self.freezes("watching", v.sit(30.0));
            got = phone.join().unwrap();
        });
        for (when, (mbps, stood)) in ["first 5 s", "after that"].into_iter().zip(got) {
            self.note(&format!("they wanted 20 Mbps and got, {when}"), mbps);
            self.note(&format!("each thing stood in line, {when}, ms"), stood);
        }
        let ours = (h.torbox.sent() - before) as f64 * 8.0 / 1e6 / 30.0;
        self.note("we took meanwhile, Mbps", ours);
        let before = h.torbox.sent();
        v.sit(8.0);
        let ours = (h.torbox.sent() - before) as f64 * 8.0 / 1e6 / 8.0;
        self.note("we took once they left, Mbps", ours);
    }

    fn gave_up(&mut self, v: &Viewer, since: f64) {
        let e = v.gave_up();
        if let Some((_, message)) = &e {
            eprintln!("the player gave up: {message}");
        }
        let at = e.map_or(f64::NAN, |e| e.0 - since);
        self.note("the player gave up after, s", at);
    }

    fn busy(&mut self, secs: f64) {
        let film = self.films.usual.clone();
        let (h, url) = self.home(&film, USUAL_LINE);
        let v = Viewer::play(&url, 0.0);
        v.started(0.0);
        v.sit(5.0);
        h.torbox.be_busy(secs);
        let since = v.since_play();
        self.landing("jump", v.jump(self.place(0)));
        self.gave_up(&v, since);
    }

    /// The film's server stops answering for good, in the middle of a lot of skipping.
    fn server_lost(&mut self) {
        let film = self.films.usual.clone();
        let (h, url) = self.home(&film, USUAL_LINE);
        let v = Viewer::play(&url, 0.0);
        v.started(0.0);
        let before = h.torbox.connections();
        for n in 0..10 {
            v.jump(self.place(n));
            wait(2.0);
        }
        let made = h.torbox.connections() - before;
        self.note("connections made in 10 jumps", made as f64);
        h.torbox.lose_server();
        let (before, since) = (h.torbox.connections(), v.since_play());
        self.landing("jump", v.jump(self.place(10)));
        self.freezes("after the jump", v.sit(12.0));
        let made = h.torbox.connections() - before;
        self.note("connections made after it was lost", made as f64);
        self.asked(&h);
        self.gave_up(&v, since);
    }

    fn drag(&mut self, url: &str, places: Vec<f64>) {
        let v = Viewer::play(url, 0.0);
        v.started(0.0);
        v.sit(3.0);
        v.player.pause();
        let last = *places.last().unwrap();
        for p in places {
            self.note("picture while dragging, ms", v.drag(p).unwrap_or(f64::NAN));
        }
        self.landing("let go", v.let_go(last));
    }

    /// The server's own thumbnail maker, run for `secs`; with someone watching, or not.
    fn thumbnails(&mut self, secs: f64, watched: bool, silence: Option<f64>) {
        let film = self.films.usual.clone();
        let (h, url) = self.home(&film, USUAL_LINE);
        let id = h.cloud_films().remove(0);
        let v = watched.then(|| Viewer::play(&url, 0.0));
        let began = Instant::now();
        if let Some(s) = silence {
            let t = &h.torbox;
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    wait(5.0);
                    t.go_silent(s);
                });
                maker(&h, began, secs);
            });
        } else {
            maker(&h, began, secs);
        }
        let (made, all) = h.pictures(&id);
        self.note("pictures made", made as f64);
        self.note("seconds it had", secs);
        if made > 0 {
            self.note(
                "a whole film at that pace, minutes",
                secs / made as f64 * all as f64 / 60.0,
            );
        }
        self.asked(&h);
        drop(v);
    }

    /// A film being copied to a phone while the TV plays.
    fn phone_copy(&mut self) {
        let h = Home::new(
            vec![self.films.usual.clone(), self.films.second.clone()],
            USUAL_LINE,
            None,
        );
        let ids = h.cloud_films();
        let v = Viewer::play(&h.server.url(&ids[0]), 0.0);
        v.started(0.0);
        v.sit(5.0);
        let at = h.http();
        let copied = Arc::new(AtomicUsize::new(0));
        let (count, id) = (copied.clone(), ids[1].clone());
        std::thread::spawn(move || {
            let mut s = std::net::TcpStream::connect(at).unwrap();
            let _ = write!(
                s,
                "GET /api/v1/stream/{id}?dl=1 HTTP/1.1\r\nHost: {at}\r\nConnection: close\r\n\r\n"
            );
            let mut buf = vec![0u8; 256 << 10];
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    break;
                }
                count.fetch_add(n, Relaxed);
            }
        });
        self.freezes("watching", v.sit(45.0));
        for n in 0..3 {
            self.landing("far jump", v.jump(self.place(n)));
            self.freezes("after a jump", v.sit(7.0));
        }
        self.asked(&h);
        self.note("copied, MB", copied.load(Relaxed) as f64 / 1e6);
    }
}

/// Runs the thumbnail maker as the server does: again and again.
fn maker(h: &Home, began: Instant, secs: f64) {
    let app = h.server.app().clone();
    let done = move || began.elapsed().as_secs_f64() >= secs;
    while began.elapsed().as_secs_f64() < secs {
        make_missing(&app, &done);
        wait(0.5);
    }
}

type Scene = (&'static str, usize, fn(&mut Night));

/// Every scene, and how many evenings it takes to trust its numbers.
fn scenes() -> Vec<Scene> {
    vec![
        ("offline film", 2, |n| {
            let h = Home::new(Vec::new(), USUAL_LINE, Some(&n.films.offline));
            let v = Viewer::play(&h.server.url(OFFLINE), 0.0);
            n.landing("start", v.started(0.0));
            n.freezes("watching", v.sit(10.0));
            n.landing("skip 10 s", v.skip(10.0));
            for to in [200.0, 90.0, 170.0, 60.0, 140.0] {
                wait(1.0);
                n.landing("far jump", v.jump(to));
                n.freezes("after a jump", v.sit(4.0));
            }
        }),
        ("offline film, dragging", 1, |n| {
            let h = Home::new(Vec::new(), USUAL_LINE, Some(&n.films.offline));
            let url = h.server.url(OFFLINE);
            n.drag(&url, vec![50.0, 80.0, 110.0, 140.0, 170.0, 200.0]);
        }),
        ("TorBox film", 4, |n| {
            n.evening(n.films.usual.clone(), USUAL_LINE)
        }),
        ("TorBox film, others at 20 Mbps", 3, |n| {
            n.evening(
                n.films.usual.clone(),
                Line {
                    mbps: LINE_MBPS - OTHERS,
                    ..USUAL_LINE
                },
            )
        }),
        ("TorBox film, one connection gets the whole line", 3, |n| {
            n.evening(
                n.films.usual.clone(),
                Line {
                    connection_mbps: LINE_MBPS,
                    ..USUAL_LINE
                },
            )
        }),
        ("TorBox film, 63 Mbps", 3, |n| {
            n.evening(n.films.heavy.clone(), USUAL_LINE)
        }),
        ("TorBox film, a jump every few seconds", 3, |n| n.restless()),
        ("TorBox film, its page open for 5 s", 3, |n| {
            let film = n.films.usual.clone();
            let (h, url) = n.home(&film, USUAL_LINE);
            let id = h.cloud_films().remove(0);
            let from = n.place(0);
            h.get(&format!("/api/v1/item/{id}"));
            let page = open_page(&url, from);
            wait(5.0);
            let v = Viewer::play_ready(page);
            n.landing("start", v.started(from));
            n.freezes("watching", v.sit(10.0));
        }),
        ("TorBox film, dragging", 3, |n| {
            let film = n.films.usual.clone();
            let (_h, url) = n.home(&film, USUAL_LINE);
            let places = (0..6).map(|i| n.place(i)).collect();
            n.drag(&url, places);
        }),
        ("silent 4 s, 5 s after a jump", 3, |n| {
            n.trouble(5.0, 4.0, 20.0)
        }),
        ("silent 4 s, 20 s after a jump", 3, |n| {
            n.trouble(20.0, 4.0, 20.0)
        }),
        ("silent 10 s, 20 s after a jump", 3, |n| {
            n.trouble(20.0, 10.0, 25.0)
        }),
        ("silent 25 s, 20 s after a jump", 3, |n| {
            n.trouble(20.0, 25.0, 45.0)
        }),
        ("saving up, on the line that goes dead", 3, |n| {
            n.saving_up()
        }),
        ("the line dead for 22 s, 60 s and 90 s apart", 3, |n| {
            n.cutting_out(&[60.0, 90.0])
        }),
        ("the line dead for 22 s, 20 s after Play", 3, |n| {
            n.cutting_out(&[20.0])
        }),
        ("the line dead for 22 s, 35 s after Play", 3, |n| {
            n.cutting_out(&[35.0])
        }),
        ("the line dead for 22 s, 45 s after Play", 3, |n| {
            n.cutting_out(&[45.0])
        }),
        ("busy for 5 s at a jump", 3, |n| n.busy(5.0)),
        ("busy for 15 s at a jump", 3, |n| n.busy(15.0)),
        ("the film's server lost for good at a jump", 3, |n| {
            n.server_lost()
        }),
        ("thumbnails, nobody watching", 2, |n| {
            n.thumbnails(45.0, false, None)
        }),
        ("thumbnails, someone watching", 2, |n| {
            n.thumbnails(45.0, true, None)
        }),
        ("thumbnails, silent 25 s once", 4, |n| {
            n.thumbnails(60.0, false, Some(25.0))
        }),
        ("someone else starts a video, the router silent", 3, |n| {
            n.someone_joins(false)
        }),
        ("someone else starts a video, the router tells", 3, |n| {
            n.someone_joins(true)
        }),
        ("a scene too heavy for the cable to the TV", 3, |n| {
            n.battle()
        }),
        ("a phone copies another film", 3, |n| n.phone_copy()),
    ]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let save = args
        .iter()
        .position(|a| a == "--save")
        .map(|i| &args[i + 1]);
    let wanted = args
        .iter()
        .find(|a| *a != "--save" && Some(*a) != save)
        .cloned()
        .unwrap_or_default();

    let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/tests/data/clip.mkv");
    std::fs::create_dir_all(place()).unwrap();
    let offline = place().join("offline.mkv");
    let films = Films {
        usual: Arc::new(Film::new(&clip, HOURS, USUAL)),
        heavy: Arc::new(Film::new(&clip, HOURS, HEAVY)),
        cut_out: Arc::new(Film::new(&clip, HOURS, CUT_OUT)),
        second: Arc::new(Film::new(&clip, HOURS, USUAL)),
        battle: Arc::new(Film::with_battle(&clip, HOURS, HEAVY, Some(BATTLE))),
        offline: offline.clone(),
    };
    write_whole(&Film::new(&clip, OFFLINE_SECS, USUAL), &offline);

    let all = scenes();
    let mut todo: Vec<(usize, u64)> = Vec::new();
    for (i, s) in all.iter().enumerate().filter(|s| s.1 .0.contains(&wanted)) {
        todo.extend((0..s.1 as u64).map(|n| (i, n)));
    }
    let next = AtomicUsize::new(0);
    let found: Mutex<BTreeMap<usize, Notes>> = Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        for _ in 0..AT_ONCE {
            scope.spawn(|| {
                while let Some(&(scene, seed)) = todo.get(next.fetch_add(1, Relaxed)) {
                    let mut n = Night {
                        films: &films,
                        seed,
                        notes: Vec::new(),
                    };
                    all[scene].2(&mut n);
                    eprintln!("played: {} ({})", all[scene].0, seed + 1);
                    found
                        .lock()
                        .unwrap()
                        .entry(scene)
                        .or_default()
                        .extend(n.notes);
                }
            });
        }
    });
    report(&all, &found.into_inner().unwrap(), save);
    std::fs::remove_dir_all(place()).unwrap();
}

fn write_whole(film: &Film, to: &Path) {
    let mut f = std::fs::File::create(to).unwrap();
    let mut buf = vec![0u8; 4 << 20];
    let mut at = 0;
    while at < film.bytes {
        let n = (film.bytes - at).min(buf.len() as u64) as usize;
        film.fill(at, &mut buf[..n]);
        f.write_all(&buf[..n]).unwrap();
        at += n as u64;
    }
}

/// The least, the middle and the most of every number, scene by scene.
fn report(all: &[Scene], found: &BTreeMap<usize, Notes>, save: Option<&String>) {
    let mut tsv = String::from("scene\twhat\tleast\tmiddle\tmost\ttimes\tnever\n");
    for (scene, notes) in found {
        println!(
            "\n{:<46} {:>9} {:>9} {:>9}",
            all[*scene].0, "least", "middle", "most"
        );
        let mut names: Vec<&String> = Vec::new();
        for (name, _) in notes {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        for name in names {
            let mut n: Vec<f64> = notes.iter().filter(|x| &x.0 == name).map(|x| x.1).collect();
            let times = n.len();
            n.retain(|x| !x.is_nan());
            let never = times - n.len();
            n.sort_by(f64::total_cmp);
            let (least, middle, most) = match n.last() {
                Some(m) => (n[0], (n[n.len() / 2] + n[(n.len() - 1) / 2]) / 2.0, *m),
                None => (f64::NAN, f64::NAN, f64::NAN),
            };
            let lost = if never > 0 {
                format!("   never: {never}")
            } else {
                String::new()
            };
            println!("  {name:<44} {least:>9.1} {middle:>9.1} {most:>9.1}  of {times}{lost}");
            tsv += &format!(
                "{}\t{name}\t{least:.1}\t{middle:.1}\t{most:.1}\t{times}\t{never}\n",
                all[*scene].0
            );
        }
    }
    if let Some(name) = save {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/rehearsal");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}.tsv")), tsv).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_torbox_is_waited_for_and_the_viewer_hears_why() {
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/tests/data/clip.mkv");
        std::fs::create_dir_all(place()).unwrap();
        let film = Arc::new(Film::new(&clip, HOURS, USUAL));
        let h = Home::new(vec![film], USUAL_LINE, None);
        let v = Viewer::play(&h.server.url(&h.cloud_films()[0]), 0.0);
        assert!(v.started(0.0).moving.is_some());
        assert_eq!(v.said_late(), (false, false));
        h.torbox.go_silent(6.0);
        let landed = v.jump(3000.0);
        assert!(landed.moving.is_some_and(|ms| ms > 5000.0), "{landed:?}");
        assert_eq!(v.said_late(), (true, false));
        assert_eq!(v.gave_up(), None);
    }

    #[test]
    fn a_scene_too_heavy_for_the_cable_is_waited_for_once() {
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/tests/data/clip.mkv");
        std::fs::create_dir_all(place()).unwrap();
        let film = Film::with_battle(&clip, HOURS, USUAL, Some((600.0..620.0, 127.0)));
        let h = Home::new(vec![Arc::new(film)], FAST_LINE, None);
        let server = h.server.addr();
        let tv = cable::lay(server, CABLE_MBPS);
        let url = h.server.url(&h.cloud_films()[0]);
        let v = Viewer::play(&url.replace(&server.to_string(), &tv.to_string()), 0.0);
        // Light so far: it starts at once, and shows what the cable carries.
        assert!(v.started(0.0).moving.is_some_and(|ms| ms < 3000.0));
        assert_eq!(v.sit(5.0).times, 0);
        let landed = v.jump(600.0);
        assert!(landed.moving.is_some_and(|ms| ms > 4000.0), "{landed:?}");
        assert_eq!(v.sit(15.0).times, 0);
        // One heavy scene doesn't make a heavy film.
        assert_eq!(v.said_heavy(), (false, false));
    }

    #[test]
    fn a_film_too_heavy_for_the_way_to_the_tv_says_so_while_it_waits() {
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/tests/data/clip.mkv");
        std::fs::create_dir_all(place()).unwrap();
        let film = Arc::new(Film::new(&clip, HOURS, HEAVY));
        let h = Home::new(vec![film], FAST_LINE, None);
        let server = h.server.addr();
        let tv = cable::lay(server, 40.0);
        let url = h.server.url(&h.cloud_films()[0]);
        let v = Viewer::play(&url.replace(&server.to_string(), &tv.to_string()), 0.0);
        assert!(v.started(0.0).moving.is_some());
        let began = Instant::now();
        while !v.said_heavy().0 && began.elapsed().as_secs() < 30 {
            wait(0.1);
        }
        assert_eq!(v.said_heavy(), (true, true));
        // And no longer, once it goes on.
        while v.said_heavy().1 && began.elapsed().as_secs() < 60 {
            wait(0.1);
        }
        assert_eq!(v.said_heavy(), (true, false));
        assert_eq!(v.gave_up(), None);
    }

    #[test]
    fn a_viewer_with_film_saved_hears_of_an_outage_and_of_its_end() {
        let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/tests/data/clip.mkv");
        std::fs::create_dir_all(place()).unwrap();
        let film = Arc::new(Film::new(&clip, HOURS, 15.0));
        let h = Home::new(vec![film], USUAL_LINE, None);
        let v = Viewer::play(&h.server.url(&h.cloud_films()[0]), 0.0);
        v.started(0.0);
        assert_eq!(v.sit(5.0).times, 0);
        assert!(!v.said_saved().iter().any(Option::is_some));
        h.torbox.go_silent(8.0);
        assert_eq!(v.sit(7.0).times, 0);
        let until = v.said_saved().last().copied().flatten();
        assert!(until.is_some_and(|s| s > 20.0), "{:?}", v.said_saved());
        assert_eq!(v.sit(6.0).times, 0);
        assert_eq!(v.said_saved().last(), Some(&None));
    }
}
