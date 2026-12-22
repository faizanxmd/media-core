//! Finding the best release of a film or an episode: looks up what there is, checks it
//! against the preferences, reads the few best that are ready at TorBox, and recommends one
//! with a short reason, or says honestly that nothing qualifies.

use crate::app::App;
use crate::json::Value;
use crate::torbox::releases::{
    self as rel, AiReleaseChoice, Candidate, Eval, Prefs, Spot, TitleFacts,
};
use crate::torbox::{Release, TorBox};
use std::collections::HashSet;
use std::sync::Arc;

type Refused = (u16, String);

/// The most releases listed.
const LISTED: usize = 60;
/// How many of them the AI reads.
const FOR_AI: usize = 16;

/// One search: what is looked for, and what is wanted of it.
struct Search<'a> {
    app: &'a App,
    tb: &'a Arc<TorBox>,
    found: Vec<Release>,
    title: TitleFacts,
    prefs: Prefs,
    /// The copy the viewer has now.
    current: Option<&'a Value>,
    note: Option<&'a str>,
}

/// `asked`: `kind`, `tmdb` or `imdb`, `season` and `episode`; `key` for the title's saved
/// preferences, unsaved `prefs` and a `note` on top of them; and `probe: false` for a first
/// quick answer that reads nothing.
pub fn find(app: &App, tb: &Arc<TorBox>, asked: &Value) -> Result<Value, Refused> {
    let show = asked.s("kind") == "show";
    let number = |k| (asked.n(k) as i32).max(1);
    let tmdb = app.tmdb.as_ref().filter(|t| t.configured());
    let details = tmdb.and_then(|t| t.details(show, asked.n("tmdb") as i64));
    let known = |k| details.as_ref().map_or("", |d| d.s(k));
    let imdb = match asked.s("imdb").trim() {
        given if given.starts_with("tt") => given,
        _ => known("imdb"),
    };
    if imdb.is_empty() {
        let why = "No IMDb id is known for this title, so its releases can't be looked up";
        return Err((404, why.into()));
    }
    let title = TitleFacts {
        language: known("language").to_string(),
        runtime: details.as_ref().map_or(0, |d| d.n("runtime") as i64),
    };
    let given = |k| asked.get(k).filter(|v| !matches!(v, Value::Null));
    let key = Some(asked.s("key")).filter(|k| rel::valid_key(k));
    let mut prefs = app.release_prefs.effective(key);
    if let Some(p) = given("prefs") {
        prefs = prefs.with(Some(&Prefs::from_json(p).map_err(|why| (400, why))?));
    }
    let found = tb
        .discover(show, imdb, number("season"), number("episode"))
        .map_err(|_| {
            let why = "The release index couldn't be reached. Try again later.";
            (502, why.to_string())
        })?;
    let search = Search {
        app,
        tb,
        found,
        title,
        prefs,
        current: given("current"),
        note: Some(asked.s("note").trim()).filter(|s| !s.is_empty()),
    };

    // The AI chooses first, so that what is read is what it likes. Then again, knowing
    // what was in them.
    let mut ranked = search.ranked();
    let mut ai = search.ask_ai(&ranked);
    let plan = search.worth_reading(&ranked, ai.as_ref());
    let may_read = asked.get("probe").and_then(Value::bool).unwrap_or(true);
    let mut read = 0;
    if may_read && !plan.is_empty() {
        read = search.read(&plan);
        ranked = search.ranked();
        if read > 0 {
            ai = search.ask_ai(&ranked).or(ai);
        }
    }

    let mut o = Value::obj();
    o.push("imdb", imdb);
    o.push("prefs", search.prefs.to_json());
    o.push("needs_probe", !may_read && !plan.is_empty());
    if let Some(note) = search.note {
        o.push("note", note);
    }
    let advice = match &ai {
        Some(ai) => ai_advice(&ranked, ai),
        None => own_advice(&ranked),
    };
    let place = advice.pick.map(|i| Value::from(i as i64));
    o.push("recommended", place.unwrap_or(Value::Null));
    o.push("keep_current", advice.keep_current);
    o.push("reason", advice.reason);
    if ai.is_some() {
        o.push("ai_analyzed", true);
    }
    o.push("probed", read as i64);
    o.push("total", ranked.len() as i64);
    o.push("releases", advice.releases);
    Ok(o)
}

impl Search<'_> {
    fn ranked(&self) -> Vec<Eval> {
        let judge = |r: &Release| {
            let (media, spot) = self.app.probes.get(&r.hash).unwrap_or((None, None));
            let release = r.clone();
            let candidate = Candidate {
                release,
                media,
                spot,
            };
            rel::evaluate(candidate, &self.prefs, &self.title)
        };
        let mut out: Vec<Eval> = self.found.iter().map(judge).collect();
        rel::rank(&mut out);
        out
    }

    fn ask_ai(&self, ranked: &[Eval]) -> Option<AiReleaseChoice> {
        if !self.app.release_prefs.ai_allowed() || !self.tb.has_deepseek() {
            return None;
        }
        let ask = |sys: &str, user: &str| self.tb.ask_deepseek_json(sys, user, 4096, "20");
        let best = rel::select_for_ai(ranked, FOR_AI);
        let (prefs, title) = (&self.prefs, &self.title);
        rel::analyze_with_ai(ranked, &best, prefs, title, self.current, self.note, &ask)
    }

    /// Which releases to look into, by hash: ready at TorBox, and not read before.
    fn worth_reading(&self, ranked: &[Eval], ai: Option<&AiReleaseChoice>) -> Vec<String> {
        let read = |hash: &str| self.app.probes.get(hash).is_some();
        let Some(ai) = ai else {
            return rel::probe_plan(ranked, &read);
        };
        let left_out = |i| ai.items.get(i).is_some_and(|m| m.exclude);
        ai.order
            .iter()
            .filter(|i| !left_out(i))
            .filter_map(|&i| ranked.get(i))
            .filter(|e| !e.excluded() && e.candidate.release.cached)
            .filter(|e| e.candidate.media.is_none())
            .map(|e| e.candidate.release.hash.clone())
            .filter(|hash| !read(hash))
            .take(rel::PROBE_MAX)
            .collect()
    }

    /// Reads those releases, all at once, and keeps what was in them.
    fn read(&self, plan: &[String]) -> usize {
        let (tb, app) = (self.tb, self.app);
        let mine = tb.my_list().unwrap_or_default();
        let mine: HashSet<String> = mine.iter().map(|t| t.hash.to_ascii_lowercase()).collect();
        let framing = self.prefs.rules.get("framing");
        let look_at_picture = framing.is_some_and(|r| r.value != "any");
        let found = |hash: &String| self.found.iter().find(|r| &r.hash == hash);
        std::thread::scope(|scope| {
            let looking: Vec<_> = plan
                .iter()
                .filter_map(found)
                .map(|r| {
                    (
                        r,
                        scope.spawn(|| tb.probe_release(r, &mine, look_at_picture)),
                    )
                })
                .collect();
            let mut read = 0;
            for (r, job) in looking {
                let Ok(seen) = job.join() else { continue };
                let (media, spot) = seen.map_or((None, None), |(m, s)| (Some(m), s));
                let spot = spot.map(|(ratio, at)| Spot {
                    ratio,
                    at: at as u64,
                });
                app.probes.put(&r.hash, media, spot);
                read += 1;
            }
            read
        })
    }
}

struct Advice {
    /// Its place in `releases`.
    pick: Option<usize>,
    keep_current: bool,
    reason: String,
    releases: Vec<Value>,
}

fn own_advice(ranked: &[Eval]) -> Advice {
    let (pick, reason) = rel::recommend(ranked);
    Advice {
        pick,
        keep_current: false,
        reason: rel::cap(&reason, rel::REASON_MAX),
        releases: ranked.iter().take(LISTED).map(Eval::to_json).collect(),
    }
}

/// In the AI's order, then the rest as this server ranks them.
fn ai_advice(ranked: &[Eval], ai: &AiReleaseChoice) -> Advice {
    let mut releases = Vec::new();
    let mut listed = HashSet::new();
    let mut pick = None;
    for &i in &ai.order {
        if i < ranked.len() && listed.insert(i) {
            if ai.recommended == Some(i) {
                pick = Some(releases.len());
            }
            releases.push(rel::apply_ai_to_json(&ranked[i], ai.items.get(&i)));
        }
    }
    for (i, eval) in ranked.iter().enumerate() {
        if releases.len() >= LISTED {
            break;
        }
        if listed.insert(i) {
            releases.push(eval.to_json());
        }
    }
    let reason = match (ai.reason.as_str(), ai.keep_current) {
        ("", true) => "Your current copy already matches your preferences.".into(),
        ("", false) => "Best match among available releases.".into(),
        (reason, _) => rel::cap(reason, rel::REASON_MAX),
    };
    Advice {
        pick,
        keep_current: ai.keep_current,
        reason,
        releases,
    }
}
