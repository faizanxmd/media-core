//! Finding the best release of a film or an episode: looks up what there is, judges it by
//! the preferences, looks into the few best that are ready at TorBox, and recommends one
//! with a short reason, or says honestly that nothing will do.

use crate::ai::Ai;
use crate::app::App;
use crate::choosing::advising::recommend;
use crate::choosing::index::Release;
use crate::choosing::judging::{judge, rank, Judged, Title};
use crate::choosing::preferences::{valid_key, Prefs};
use crate::choosing::second_opinion::{self, in_its_words, left_out, Opinion, Wanted};
use crate::refused::{Refused, Why};
use crate::torbox::TorBox;
use shared::json::Value;

/// The most releases listed.
const LISTED: usize = 60;
/// Releases looked into for one search.
const LOOKED_INTO: usize = 3;

/// One search: what there is, and what is wanted of it.
struct Search<'a> {
    app: &'a App,
    tb: &'a TorBox,
    ai: Option<&'a Ai>,
    found: Vec<Release>,
    title: Title,
    prefs: Prefs,
    note: &'a str,
    /// The copy the viewer has now.
    current: Option<&'a Value>,
}

/// `asked`: `kind`, `tmdb` or `imdb`, `season` and `episode`; `key` for the title's saved
/// preferences, unsaved `prefs` and a `note` on top of them; and `probe: false` for a first
/// quick answer that looks into nothing.
pub fn find(app: &App, tb: &TorBox, asked: &Value) -> Result<Value, Refused> {
    let show = asked.s("kind") == "show";
    let tmdb = app.tmdb.as_ref();
    let details = tmdb.and_then(|t| t.details(show, asked.n("tmdb") as i64));
    let details = details.unwrap_or(Value::Null);
    let imdb = match asked.s("imdb").trim() {
        given if given.starts_with("tt") => given,
        _ => details.s("imdb"),
    };
    if imdb.is_empty() {
        let why = "No IMDb id is known for this title, so its releases can't be looked up";
        return Why::Missing.say(why);
    }
    let given = |k| asked.get(k).filter(|v| !matches!(v, Value::Null));
    let (choosing, key) = (&app.choosing, Some(asked.s("key")));
    let mut prefs = choosing.preferences.effective(key.filter(|k| valid_key(k)));
    if let Some(p) = given("prefs") {
        prefs = prefs.with(Some(
            &Prefs::from_json(p).map_err(|why| Why::Senseless.because(why))?,
        ));
    }
    let episode = show.then(|| (asked.n("season") as i32, asked.n("episode") as i32));
    let found = choosing.index.releases(&tb.account, imdb, episode);
    let search = Search {
        app,
        tb,
        ai: app.ai_that_may_read(),
        found: found.map_err(|_| {
            let why = "The release index couldn't be reached. Try again later.";
            Why::OutOfReach.because(why)
        })?,
        title: Title {
            language: details.s("language").into(),
            runtime: details.n("runtime") as i64,
        },
        prefs,
        note: asked.s("note").trim(),
        current: given("current"),
    };

    // The AI chooses first, so that the releases looked into are those it likes. Then it
    // chooses again, knowing what is in them.
    let mut ranked = search.ranked();
    let mut opinion = search.ask_ai(&ranked);
    let to_see = worth_a_look(&ranked, opinion.as_ref());
    let may_look = asked.get("probe").and_then(Value::bool).unwrap_or(true);
    let (mut seen, waiting) = (0, !may_look && !to_see.is_empty());
    if may_look && !to_see.is_empty() {
        seen = search.look_into(&to_see);
        ranked = search.ranked();
        if seen > 0 {
            opinion = search.ask_ai(&ranked).or(opinion);
        }
    }

    let mut o = Value::obj();
    o.push("imdb", imdb);
    o.push("prefs", search.prefs.to_json());
    o.push("needs_probe", waiting);
    if !search.note.is_empty() {
        o.push("note", search.note);
    }
    o.push("probed", seen);
    o.push("total", ranked.len());
    match opinion {
        Some(opinion) => advise_as_the_ai(&mut o, &ranked, &opinion),
        None => {
            let (best, why) = recommend(&ranked);
            let listed = ranked.iter().take(LISTED).map(Judged::to_json);
            o.push("recommended", best);
            o.push("keep_current", false);
            o.push("reason", why);
            o.push("releases", listed.collect::<Vec<_>>());
        }
    }
    Ok(o)
}

impl Search<'_> {
    fn ranked(&self) -> Vec<Judged> {
        let looks = &self.app.choosing.looks;
        let judge = |r: &Release| judge(r.clone(), looks.at(&r.hash), &self.prefs, &self.title);
        let mut all: Vec<Judged> = self.found.iter().map(judge).collect();
        rank(&mut all);
        all
    }

    fn ask_ai(&self, ranked: &[Judged]) -> Option<Opinion> {
        let wanted = Wanted {
            title: &self.title,
            prefs: &self.prefs,
            note: self.note,
            current: self.current,
        };
        second_opinion::ask(self.ai?, ranked, &wanted)
    }

    /// Looks into those releases, all at once. How many could be read.
    fn look_into(&self, to_see: &[Release]) -> usize {
        // A look removes what it added. Without knowing what was there already, it could take
        // away one of the owner's own.
        let Ok(mine) = self.tb.account.torrents_now() else {
            return 0;
        };
        let is_mine = |r: &Release| mine.iter().any(|t| t.hash.eq_ignore_ascii_case(&r.hash));
        let framing_matters = self.prefs.rules.contains_key("framing");
        let look = |r| {
            let looks = &self.app.choosing.looks;
            looks.take(self.tb, r, is_mine(r), framing_matters)
        };
        std::thread::scope(|threads| {
            let looks: Vec<_> = to_see
                .iter()
                .map(|r| threads.spawn(move || look(r)))
                .collect();
            let looks = looks.into_iter().filter_map(|l| l.join().ok());
            looks.filter(|l| l.media.is_some()).count()
        })
    }
}

/// The best releases that nobody looked into yet and that can be opened at once.
fn worth_a_look(ranked: &[Judged], opinion: Option<&Opinion>) -> Vec<Release> {
    let order = match opinion {
        Some(opinion) => opinion.order(ranked),
        None => ranked.iter().map(|j| (j, None)).collect(),
    };
    let wanted = order.into_iter().filter(|(j, said)| {
        j.release.cached && j.look.is_none() && !j.excluded() && !left_out(*said)
    });
    wanted
        .take(LOOKED_INTO)
        .map(|(j, _)| j.release.clone())
        .collect()
}

fn advise_as_the_ai(o: &mut Value, ranked: &[Judged], opinion: &Opinion) {
    let order = opinion.order(ranked);
    let is_best = |(j, _): &(&Judged, _)| Some(&j.release.hash) == opinion.recommended.as_ref();
    let reason = match (opinion.reason.as_str(), opinion.keep_current) {
        ("", true) => "Your current copy already matches your preferences.",
        ("", false) => "Best match among available releases.",
        (reason, _) => reason,
    };
    let listed = order.iter().take(LISTED).map(|(j, said)| match said {
        Some(said) => in_its_words(j, said),
        None => j.to_json(),
    });
    o.push("ai_analyzed", true);
    o.push("recommended", order.iter().position(is_best));
    o.push("keep_current", opinion.keep_current);
    o.push("reason", reason);
    o.push("releases", listed.collect::<Vec<_>>());
}
