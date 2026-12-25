//! TMDB's answers about one film, show or season, turned into the details the apps show.

use super::{list, name_and_date, year_of, Note, Tmdb};
use crate::library::names::language_name;
use shared::json::Value;

/// What kept details are written as; older ones are looked up again.
pub(super) const FILM_VERSION: i64 = 5;
/// Shows also keep TMDB's season list and last aired episode (for missing episodes).
pub(super) const SHOW_VERSION: i64 = 6;

impl Tmdb {
    pub(super) fn film(&self, id: i64) -> Option<Value> {
        let v = self.ask(
            &format!("/movie/{id}"),
            &[
                ("append_to_response", "credits,release_dates,images"),
                ("include_image_language", "en,null"),
            ],
        )?;
        let mut m = describe(&v, id, false);
        m.push("v", FILM_VERSION);
        Some(m)
    }

    /// `now`: Unix seconds, kept to know how old this is.
    pub(super) fn show(&self, id: i64, now: f64) -> Option<Value> {
        let v = self.ask(
            &format!("/tv/{id}"),
            &[
                ("append_to_response", "credits,content_ratings,images"),
                ("include_image_language", "en,null"),
            ],
        )?;
        let mut m = describe(&v, id, true);
        m.text("status", v.s("status"));
        let seasons = list(&v, "seasons").iter().map(|s| {
            let mut o = Value::obj();
            o.push("n", s.n("season_number") as i64);
            o.push("eps", s.n("episode_count") as i64);
            o.text("date", s.s("air_date"));
            o
        });
        m.all("seasons_tmdb", seasons.collect());
        if let Some(last @ Value::Obj(_)) = v.get("last_episode_to_air") {
            let mut o = Value::obj();
            o.push("s", last.n("season_number") as i64);
            o.push("e", last.n("episode_number") as i64);
            m.push("last_aired", o);
        }
        m.push("at", now);
        m.push("v", SHOW_VERSION);
        Some(m)
    }

    pub(super) fn season(&self, show: i64, season: i32, now: f64) -> Option<Value> {
        let v = self.ask(&format!("/tv/{show}/season/{season}"), &[])?;
        let mut m = Value::obj();
        m.text("title", v.s("name"));
        m.text("overview", v.s("overview"));
        m.text("poster", v.s("poster_path"));
        m.text("date", v.s("air_date"));
        m.push("at", now);
        let mut episodes = Value::obj();
        for ep in list(&v, "episodes") {
            let n = ep.n("episode_number") as i64;
            if n <= 0 {
                continue;
            }
            let mut e = Value::obj();
            e.text("title", ep.s("name"));
            e.text("overview", ep.s("overview"));
            e.text("still", ep.s("still_path"));
            e.text("date", ep.s("air_date"));
            e.number("runtime", ep.n("runtime").trunc());
            e.number("rating", rating(ep));
            episodes.push(&n.to_string(), e);
        }
        m.push("episodes", episodes);
        Some(m)
    }

    /// What a title page shows about a film or show, in the library or not: also its original
    /// language, its IMDb id, and a show's seasons with their episode counts. `None` when TMDB
    /// couldn't be asked or doesn't know the id.
    pub fn details(&self, show: bool, id: i64) -> Option<Value> {
        if id <= 0 {
            return None;
        }
        let kind = if show { "tv" } else { "movie" };
        let path = format!("/{kind}/{id}");
        self.remembered(path.clone(), || {
            let more = [("append_to_response", "credits,external_ids")];
            let v = self.ask(&path, &more)?;
            if v.n("id") as i64 != id {
                return None;
            }
            let mut m = describe(&v, id, show);
            m.push("kind", if show { "show" } else { "movie" });
            m.text("language", language_name(v.s("original_language")));
            let imdb = v.get("external_ids").map_or("", |e| e.s("imdb_id")).trim();
            let digits = imdb.strip_prefix("tt").unwrap_or("");
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                m.push("imdb", imdb);
            }
            if show {
                let seasons = list(&v, "seasons").iter();
                let real = seasons.filter(|s| s.n("season_number") >= 1.0);
                let real = real.filter(|s| s.n("episode_count") >= 1.0).map(|s| {
                    let mut o = Value::obj();
                    o.push("season", s.n("season_number") as i64);
                    o.push("episodes", s.n("episode_count") as i64);
                    o.text("name", s.s("name"));
                    o
                });
                m.push("seasons", real.collect::<Vec<_>>());
            }
            Some(m)
        })
    }
}

/// What films and shows both have, as far as `v` says it.
fn describe(v: &Value, id: i64, show: bool) -> Value {
    let (name, date) = name_and_date(v);
    let mut m = Value::obj();
    m.push("tmdb", id);
    m.text("title", name);
    if let Some(y) = year_of(date) {
        m.push("year", y);
    }
    m.text("overview", v.s("overview"));
    m.text("tagline", v.s("tagline"));
    m.text("poster", v.s("poster_path"));
    m.text("backdrop", v.s("backdrop_path"));
    m.text("logo", logo(v));
    m.number("rating", rating(v));
    m.all("genres", names(list(v, "genres")));
    if let Some(credits) = v.get("credits") {
        m.all("cast", cast(credits));
        if !show {
            m.all("director", crew(credits, "Director"));
            m.all("cinematography", crew(credits, "Director of Photography"));
        }
        m.all("music", crew(credits, "Original Music Composer"));
    }
    m.all("creator", names(list(v, "created_by")));
    let minutes = match show {
        true => list(v, "episode_run_time").first().and_then(Value::num),
        false => v.get("runtime").and_then(Value::num),
    };
    m.number("runtime", minutes.unwrap_or(0.0).trunc());
    m.text("cert", certificate(v));
    m.text("date", date);
    let maker = if show {
        "networks"
    } else {
        "production_companies"
    };
    m.text("studio", list(v, maker).first().map_or("", |c| c.s("name")));
    m
}

/// To one decimal.
fn rating(v: &Value) -> f64 {
    (v.n("vote_average") * 10.0).round() / 10.0
}

fn names(of: &[Value]) -> Vec<Value> {
    let names = of.iter().map(|e| e.s("name")).filter(|n| !n.is_empty());
    names.map(Value::from).collect()
}

fn cast(credits: &Value) -> Vec<Value> {
    let named = list(credits, "cast").iter().take(12);
    let named = named.filter(|c| !c.s("name").is_empty());
    let actor = |c: &Value| {
        let mut p = Value::obj();
        p.push("name", c.s("name"));
        p.text("role", c.s("character"));
        p.text("photo", c.s("profile_path"));
        p
    };
    named.map(actor).collect()
}

fn crew(credits: &Value, job: &str) -> Vec<Value> {
    let mut out: Vec<&str> = Vec::new();
    for c in list(credits, "crew").iter().filter(|c| c.s("job") == job) {
        let name = c.s("name");
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out.into_iter().map(Value::from).collect()
}

/// The title's name as a picture, in English if there is one.
fn logo(v: &Value) -> &str {
    let logos = v.get("images").map(|i| list(i, "logos"));
    let logos = logos.unwrap_or_default().iter();
    let there = logos.filter(|l| !l.s("file_path").is_empty());
    let best = there.min_by_key(|l| l.s("iso_639_1") != "en");
    best.map_or("", |l| l.s("file_path"))
}

/// From what age it is for, by the first country that says.
fn certificate(v: &Value) -> &str {
    let by_country = |key| v.get(key).map(|r| list(r, "results")).unwrap_or_default();
    let (films, shows) = (by_country("release_dates"), by_country("content_ratings"));
    for country in ["IN", "US", "GB"] {
        let here = |r: &&Value| r.s("iso_3166_1") == country;
        let releases = films.iter().find(here).map(|r| list(r, "release_dates"));
        let releases = releases.unwrap_or_default().iter();
        let film = releases.map(|r| r.s("certification").trim());
        let show = shows.iter().find(here).map(|r| r.s("rating").trim());
        if let Some(said) = film.chain(show).find(|c| !c.is_empty()) {
            return said;
        }
    }
    ""
}
