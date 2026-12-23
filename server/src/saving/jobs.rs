//! The list of films being saved: waiting, arriving, paused, going into the library, and
//! how the last ones went. It is in `jobs.json`, and nothing changes that isn't written
//! there first, so a stopped server carries on where it was.

use crate::disk::save_whole;
use crate::journal::problems::Problems;
use crate::random;
use crate::refused::{Refused, Why};
use crate::saving::keeping::{Keeper, Progress};
use crate::saving::placing;
use crate::unix_now;
use shared::json::{self, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How far a film has come is written down at most this often.
const WRITE_PROGRESS_EVERY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Queued,
    Downloading,
    Paused,
    /// All of it is here; it goes to its place in the library.
    Placing,
    Done,
    Failed,
    Cancelled,
}

const STATES: [(State, &str); 7] = [
    (State::Queued, "queued"),
    (State::Downloading, "downloading"),
    (State::Paused, "paused"),
    (State::Placing, "placing"),
    (State::Done, "done"),
    (State::Failed, "failed"),
    (State::Cancelled, "cancelled"),
];

impl State {
    pub fn word(self) -> &'static str {
        STATES.iter().find(|(s, _)| *s == self).map_or("", |s| s.1)
    }

    pub fn is_over(self) -> bool {
        matches!(self, State::Done | State::Failed | State::Cancelled)
    }

    fn is_arriving(self) -> bool {
        matches!(self, State::Queued | State::Downloading | State::Paused)
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: String,
    /// TorBox's torrent and file. None in old jobs that were links.
    pub film: Option<(u64, u64)>,
    /// `movie` or `show`; "" until it is read from the file's name.
    pub kind: String,
    pub title: String,
    pub year: i32,
    pub season: i32,
    pub episode: i32,
    pub state: State,
    pub total: u64,
    pub here: u64,
    pub speed: u64,
    pub error: String,
    /// Its place in the library, from `Placing` on.
    pub placed: String,
    pub created: i64,
    pub updated: i64,
}

impl Job {
    /// What the manager asked for (`kind`, `title`, `year`, `season`, `episode`).
    pub fn asked(b: &Value, film: (u64, u64)) -> Job {
        let now = unix_now();
        Job {
            id: format!("j_{}", random::hex(6)),
            film: Some(film),
            kind: b.s("kind").into(),
            title: placing::safe_name(b.s("title")),
            year: b.n("year") as i32,
            season: b.n("season") as i32,
            episode: b.n("episode") as i32,
            state: State::Queued,
            total: 0,
            here: 0,
            speed: 0,
            error: String::new(),
            placed: String::new(),
            created: now,
            updated: now,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut v = Value::obj();
        v.push("id", self.id.as_str());
        v.push("kind", self.kind.as_str());
        v.push("title", self.title.as_str());
        for (name, n) in [
            ("year", self.year),
            ("season", self.season),
            ("episode", self.episode),
        ] {
            if n > 0 {
                v.push(name, n as i64);
            }
        }
        v.push("state", self.state.word());
        v.push("total_bytes", self.total as i64);
        v.push("done_bytes", self.here as i64);
        v.push("speed_bps", self.speed as i64);
        if !self.error.is_empty() {
            v.push("error", self.error.as_str());
        }
        if !self.placed.is_empty() {
            v.push("placed", Value::Arr(vec![self.placed.as_str().into()]));
        }
        v.push("created", self.created);
        v.push("updated", self.updated);
        if let Some((torrent, file)) = self.film {
            v.push("source", format!("torbox:{torrent}:{file}"));
        }
        v
    }

    fn from_json(v: &Value) -> Option<Job> {
        let film = v.s("source").strip_prefix("torbox:").and_then(|s| {
            let (torrent, file) = s.split_once(':')?;
            Some((torrent.parse().ok()?, file.parse().ok()?))
        });
        // Unpacking was a step of links.
        let word = v.s("state").replace("unpacking", "placing");
        let (state, _) = STATES.into_iter().find(|(_, w)| *w == word)?;
        let placed = v.get("placed").and_then(|p| p.arr().first()?.str());
        let mut job = Job {
            id: Some(v.s("id")).filter(|id| !id.is_empty())?.into(),
            film,
            kind: v.s("kind").replace("auto", ""),
            title: v.s("title").into(),
            year: v.n("year") as i32,
            season: v.n("season") as i32,
            episode: v.n("episode") as i32,
            state,
            total: v.n("total_bytes") as u64,
            here: v.n("done_bytes") as u64,
            speed: 0,
            error: v.s("error").into(),
            placed: placed.unwrap_or("").into(),
            created: v.n("created") as i64,
            updated: v.n("updated") as i64,
        };
        if job.film.is_none() && !state.is_over() {
            job.fail("Only films from TorBox are saved now".into());
        } else if state == State::Placing && job.placed.is_empty() {
            job.state = State::Queued;
        }
        Some(job)
    }

    fn fail(&mut self, why: String) {
        self.state = State::Failed;
        self.error = why;
    }
}

struct List {
    jobs: Vec<Job>,
    written: Option<Instant>,
}

pub struct Jobs {
    root: PathBuf,
    path: Option<PathBuf>,
    /// Why `jobs.json` couldn't be read. It is then left alone.
    unreadable: Option<String>,
    /// None without TorBox or the Film Store: nothing can be saved.
    keeper: Option<Keeper>,
    list: Mutex<List>,
    problems: Arc<Problems>,
}

impl Jobs {
    pub fn new(root: PathBuf, state: Option<&Path>, problems: Arc<Problems>) -> Jobs {
        let path = state.map(|s| s.join("jobs.json"));
        let read = path.as_deref().map_or(Ok(vec![]), read);
        let unreadable = read.as_ref().err().map(|e| {
            format!("Cannot read jobs.json ({e}). Repair it and restart to resume downloads.")
        });
        if let Some(e) = &unreadable {
            problems.add("download", e);
        }
        Jobs {
            root,
            path,
            unreadable,
            keeper: None,
            list: Mutex::new(List {
                jobs: read.unwrap_or_default(),
                written: None,
            }),
            problems,
        }
    }

    pub fn keep_with(&mut self, keeper: Keeper) {
        self.keeper = Some(keeper);
    }

    pub fn can_save(&self) -> bool {
        self.keeper.is_some()
    }

    pub fn readable(&self) -> Result<(), Refused> {
        match &self.unreadable {
            Some(e) => Why::Unavailable.say(e),
            None => Ok(()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, List> {
        self.list.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn list(&self) -> Vec<Job> {
        self.lock().jobs.clone()
    }

    pub fn active(&self) -> usize {
        self.lock()
            .jobs
            .iter()
            .filter(|j| !j.state.is_over())
            .count()
    }

    /// Where a job's film is between arriving and going to its place.
    fn folder(&self, id: &str) -> PathBuf {
        self.root.join(".incoming").join(id)
    }

    /// Changes the list, once the change is written down.
    fn change<T>(
        &self,
        how: impl FnOnce(&mut Vec<Job>) -> Result<T, Refused>,
    ) -> Result<T, Refused> {
        self.readable()?;
        let mut list = self.lock();
        let mut jobs = list.jobs.clone();
        let out = how(&mut jobs)?;
        self.write(&jobs)?;
        *list = List {
            jobs,
            written: Some(Instant::now()),
        };
        Ok(out)
    }

    fn write(&self, jobs: &[Job]) -> Result<(), Refused> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut v = Value::obj();
        v.push("jobs", Value::Arr(jobs.iter().map(Job::to_json).collect()));
        save_whole(path, v.to_json().as_bytes()).or_else(|e| {
            let why = format!("Cannot save jobs.json: {e}");
            self.problems.add("download", &why);
            Why::Broken.say(why)
        })
    }

    /// Puts a film on the list. One that is on it already isn't saved twice.
    pub fn add(&self, mut job: Job) -> Result<Job, Refused> {
        let Some(keeper) = &self.keeper else {
            return Why::Unavailable.say("Saving films needs TorBox and the disk cache");
        };
        match job.kind.as_str() {
            "movie" | "show" | "" => {}
            "auto" => job.kind.clear(),
            _ => return Why::Senseless.say("kind must be movie, show or auto"),
        }
        if let Some(name) = job.film.and_then(|f| keeper.name(f)) {
            placing::read_name(&mut job, &name);
        }
        self.change(|jobs| {
            if let Some(same) = going(jobs, job.film) {
                return Ok(same.clone());
            }
            jobs.push(job.clone());
            Ok(job)
        })
    }

    /// What the manager can do to a job: `pause`, `resume`, `cancel` and `retry`.
    pub fn act(&self, id: &str, act: &str) -> Result<Job, Refused> {
        let job = self.change(|jobs| {
            let Some(at) = jobs.iter().position(|j| j.id == id) else {
                return Why::Missing.say("job not found");
            };
            let was = jobs[at].state;
            let state = match act {
                "retry" if matches!(was, State::Failed | State::Cancelled) => {
                    if jobs[at].film.is_none() {
                        return Why::NotNow.say("This was a link, which can't be tried again");
                    }
                    if let Some(same) = going(jobs, jobs[at].film) {
                        return Ok(same.clone());
                    }
                    State::Queued
                }
                "retry" => {
                    return Why::NotNow.say("Only a failed or cancelled download can be retried")
                }
                "pause" | "resume" | "cancel" if !was.is_arriving() => {
                    return Why::NotNow.say("download is already being imported or finished")
                }
                "pause" => State::Paused,
                "resume" => State::Downloading,
                "cancel" => State::Cancelled,
                _ => {
                    return Why::Senseless
                        .say("unknown action (use pause, resume, cancel or retry)")
                }
            };
            let job = &mut jobs[at];
            job.state = state;
            job.speed = 0;
            job.error.clear();
            job.placed.clear();
            job.updated = unix_now();
            Ok(job.clone())
        })?;
        match job.state {
            State::Paused => self.keeper.iter().for_each(|k| k.pause(id)),
            State::Cancelled => self.clean_up(id),
            _ => {}
        }
        Ok(job)
    }

    /// Lets go of a job's film, and deletes what is in the job's folder.
    fn clean_up(&self, id: &str) {
        self.keeper.iter().for_each(|k| k.forget(id));
        let _ = std::fs::remove_dir_all(self.folder(id));
    }

    /// Takes everything that is over off the list.
    pub fn clear(&self) -> Result<usize, Refused> {
        let over = self.change(|jobs| {
            let (over, rest): (Vec<_>, _) = jobs.drain(..).partition(|j| j.state.is_over());
            *jobs = rest;
            Ok(over)
        })?;
        // What an old link brought stays for whoever wants to look at it.
        for job in over.iter().filter(|j| j.film.is_some()) {
            self.clean_up(&job.id);
        }
        Ok(over.len())
    }

    /// Carries every job on. `placed` is told of each film that now is in the library, just
    /// before its job says it is done. True when there was one.
    pub fn carry_on(&self, placed: impl Fn(&Job)) -> bool {
        let Some(keeper) = &self.keeper else {
            return false;
        };
        let mut any = false;
        for job in self.list() {
            let Some(film) = job.film.filter(|_| !job.state.is_over()) else {
                continue;
            };
            let folder = self.folder(&job.id);
            let mut placing = Some(job.clone());
            if job.state != State::Placing {
                let now = keeper.look(&job, film, &folder);
                if !self.wanted(&job.id) {
                    self.clean_up(&job.id);
                    continue;
                }
                placing = self.note(&job, now);
            }
            if let Some(job) = placing {
                any |= self.place(&job, &folder, &placed);
            }
        }
        any
    }

    /// Not cancelled, perhaps while it was looked at.
    fn wanted(&self, id: &str) -> bool {
        let list = self.lock();
        let job = list.jobs.iter().find(|j| j.id == id);
        job.is_some_and(|j| j.state != State::Cancelled)
    }

    /// Notes how a job's film is doing. Gives the job back when it can go to its place.
    fn note(&self, job: &Job, now: Progress) -> Option<Job> {
        match now {
            Progress::Coming { total, here, speed } => {
                self.progress(job, total, here, speed);
                None
            }
            Progress::Failed(why) => {
                self.move_on(job, |j| j.fail(why));
                None
            }
            Progress::Arrived(file) => {
                let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let size = std::fs::metadata(&file).map_or(0, |m| m.len());
                let next = self.move_on(job, |j| {
                    placing::read_name(j, name);
                    (j.total, j.here, j.speed) = (size, size, 0);
                    match placing::place_for(&self.root, j, name) {
                        Ok(place) => {
                            j.placed = place;
                            j.state = State::Placing;
                        }
                        Err(why) => j.fail(why),
                    }
                });
                next.filter(|j| j.state == State::Placing)
            }
        }
    }

    fn progress(&self, job: &Job, total: u64, here: u64, speed: u64) {
        let started = job.state == State::Queued;
        let how = |j: &mut Job| {
            if started {
                j.state = State::Downloading;
            }
            (j.total, j.here, j.speed) = (total, here, speed);
        };
        let written = self.lock().written;
        let moved = (job.total, job.here) != (total, here);
        if started || moved && written.is_none_or(|t| t.elapsed() >= WRITE_PROGRESS_EVERY) {
            self.move_on(job, how);
            return;
        }
        let mut list = self.lock();
        let now = list.jobs.iter_mut().find(|j| j.id == job.id);
        if let Some(j) = now.filter(|j| j.state == job.state) {
            how(j);
            j.updated = unix_now();
        }
    }

    /// Moves a film to its place.
    fn place(&self, job: &Job, folder: &Path, placed: &impl Fn(&Job)) -> bool {
        let moved = placing::move_in(&self.root, folder, job);
        let there = moved == Ok(true);
        if there {
            placed(job);
        }
        let next = self.move_on(job, |j| match moved {
            Ok(true) => j.state = State::Done,
            // It is gone from both places: it has to come again.
            Ok(false) => j.state = State::Queued,
            Err(why) => j.fail(why),
        });
        if next.is_some_and(|j| j.state == State::Done) {
            let _ = std::fs::remove_dir_all(folder);
        }
        there
    }

    /// Changes a job, unless somebody else did meanwhile. When it can't be written down it
    /// stays as it was, and is looked at again.
    fn move_on(&self, was: &Job, how: impl FnOnce(&mut Job)) -> Option<Job> {
        let changed = self.change(|jobs| {
            let job = jobs.iter_mut().find(|j| j.id == was.id);
            let Some(job) = job.filter(|j| j.state == was.state) else {
                return Why::NotNow.say("changed meanwhile");
            };
            how(job);
            job.updated = unix_now();
            Ok(job.clone())
        });
        let changed = changed.ok()?;
        if changed.state == State::Failed {
            let what = format!("{}: {}", changed.title, changed.error);
            self.problems.add("download", what);
        }
        Some(changed)
    }
}

/// The job that is saving this film now.
fn going(jobs: &[Job], film: Option<(u64, u64)>) -> Option<&Job> {
    jobs.iter().find(|j| !j.state.is_over() && j.film == film)
}

fn read(path: &Path) -> Result<Vec<Job>, String> {
    let text = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        text => text.map_err(|e| e.to_string())?,
    };
    let root = json::parse(&text).map_err(|e| e.to_string())?;
    let Some(Value::Arr(entries)) = root.get("jobs") else {
        return Err("expected a jobs array".into());
    };
    let mut ids = HashSet::new();
    let job = |v| Job::from_json(v).filter(|j| ids.insert(j.id.clone()));
    let jobs: Option<Vec<Job>> = entries.iter().map(job).collect();
    jobs.ok_or_else(|| "invalid or duplicate job".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saving::tests::Folder;

    fn open(at: &Folder) -> Jobs {
        Jobs::new(at.0.clone(), Some(&at.0), Arc::default())
    }

    /// The list, with one job on it whose film has just arrived.
    fn arrived(at: &Folder, kind: &str, title: &str, name: &str) -> (Jobs, Job, PathBuf) {
        let asked = format!(r#"{{"kind":"{kind}","title":"{title}"}}"#);
        let job = Job::asked(&json::parse(&asked).unwrap(), (7, 3));
        let jobs = open(at);
        jobs.change(|list| {
            list.push(job.clone());
            Ok(())
        })
        .unwrap();
        let file = at.put(&format!(".incoming/{}/{name}", job.id), 32);
        (jobs, job, file)
    }

    #[test]
    fn a_damaged_list_is_never_replaced_by_an_empty_one() {
        for text in [
            "{",
            "{}",
            r#"{"jobs":null}"#,
            r#"{"jobs":[{"id":"x","state":"done"},{}]}"#,
        ] {
            let at = Folder::new("damaged");
            std::fs::write(at.0.join("jobs.json"), text).unwrap();
            let jobs = open(&at);
            assert_eq!(jobs.readable().unwrap_err().why, Why::Unavailable);
            assert_eq!(jobs.clear().unwrap_err().why, Why::Unavailable);
            assert_eq!(jobs.act("x", "retry").unwrap_err().why, Why::Unavailable);
            let now = std::fs::read_to_string(at.0.join("jobs.json")).unwrap();
            assert_eq!(now, text);
        }
    }

    #[test]
    fn a_film_reaches_its_place_though_the_server_stops_on_the_way() {
        for moved_before_the_stop in [false, true] {
            let at = Folder::new("stop");
            let name = "Dune.Part.Two.2024.2160p.WEB-DL.mkv";
            let (jobs, job, file) = arrived(&at, "", "", name);
            // Nothing moves before it is written down.
            let list = at.0.join("jobs.json");
            std::fs::remove_file(&list).unwrap();
            std::fs::create_dir(&list).unwrap();
            assert!(jobs.note(&job, Progress::Arrived(file.clone())).is_none());
            assert!(file.exists());
            std::fs::remove_dir(&list).unwrap();
            jobs.note(&job, Progress::Arrived(file.clone())).unwrap();

            let place =
                at.0.join("Movies/Dune Part Two (2024)/Dune Part Two (2024).mkv");
            if moved_before_the_stop {
                std::fs::create_dir_all(place.parent().unwrap()).unwrap();
                std::fs::rename(&file, &place).unwrap();
            }
            let jobs = open(&at);
            let job = jobs.list().remove(0);
            assert_eq!(job.state, State::Placing);
            assert!(jobs.place(&job, &jobs.folder(&job.id), &|_| {}));
            assert_eq!(open(&at).list()[0].state, State::Done);
            assert!(place.exists() && !jobs.folder(&job.id).exists());
        }
    }

    #[test]
    fn an_episode_joins_its_show_and_never_replaces_one() {
        let at = Folder::new("episode");
        let there = at.put(
            "TV Shows/Fargo (2014)/Season 03/Fargo (2014) - S03E04.mkv",
            99,
        );
        let (jobs, job, file) = arrived(&at, "show", "Fargo", "fargo.s03e04.720p.mkv");
        assert!(jobs.note(&job, Progress::Arrived(file.clone())).is_none());
        assert_eq!(jobs.list()[0].state, State::Failed);
        assert!(file.exists());
        assert_eq!(std::fs::metadata(&there).unwrap().len(), 99);
        // With that one gone, trying again needs no second download.
        std::fs::remove_file(&there).unwrap();
        let job = jobs.act(&job.id, "retry").unwrap();
        let job = jobs.note(&job, Progress::Arrived(file)).unwrap();
        assert!(jobs.place(&job, &jobs.folder(&job.id), &|_| {}));
        assert!(there.exists());
    }
}
