//! Finding a title at TMDB by its name.

use super::{list, name_and_date, year_of, Note, Tmdb};
use crate::library::names::norm_title;
use crate::library::TitleKind;
use shared::json::Value;

impl Tmdb {
    /// The film or show that really is this title: its name matches and its year is within
    /// one. 0 when TMDB has none, None when it didn't answer: an outage says nothing about a
    /// title.
    pub(super) fn find(&self, kind: TitleKind, title: &str, year: i32) -> Option<i64> {
        let mut found = pick(&self.search_for(kind, title, year)?, title, year);
        if found.is_none() && year > 0 {
            // Release years differ by country; a wider look still needs the name to match.
            found = pick(&self.search_for(kind, title, 0)?, title, year);
        }
        Some(found.unwrap_or(0))
    }

    fn search_for(&self, kind: TitleKind, title: &str, year: i32) -> Option<Vec<Value>> {
        let (path, year_key) = match kind {
            TitleKind::Movie => ("/search/movie", "year"),
            _ => ("/search/tv", "first_air_date_year"),
        };
        let year = year.max(0).to_string();
        let params = [("query", title.trim()), (year_key, &year)];
        let given = if year == "0" { 1 } else { 2 };
        Some(list(&self.ask(path, &params[..given])?, "results").to_vec())
    }

    /// Candidates for a person to choose from. `None` when TMDB couldn't be asked.
    pub fn search(&self, kind: TitleKind, query: &str, year: i32) -> Option<Vec<Value>> {
        let found = self.search_for(kind, query, year)?;
        let titles = found.iter().filter(|r| r.n("id") > 0.0);
        Some(titles.take(12).map(candidate).collect())
    }

    /// `search` across films and shows, each saying which it is.
    pub fn search_multi(&self, query: &str) -> Option<Vec<Value>> {
        let ask = || {
            let v = self.ask("/search/multi", &[("query", query.trim())])?;
            let titles = list(&v, "results").iter().filter(|r| r.n("id") > 0.0);
            let of_kind = |r: &Value| {
                let kind = match r.s("media_type") {
                    "movie" => TitleKind::Movie,
                    "tv" => TitleKind::Show,
                    _ => return None,
                };
                Some(with_kind(candidate(r), kind))
            };
            Some(Value::from(
                titles.filter_map(of_kind).take(16).collect::<Vec<_>>(),
            ))
        };
        let found = self.remembered(format!("multi:{}", plain(query)), ask)?;
        Some(found.arr().to_vec())
    }

    /// The titles a guesser means by `query`, those that TMDB has, in the guesser's order.
    /// `guess` answers `{titles: [{title, kind, year}]}`.
    pub fn resolve_search(&self, query: &str, guess: impl FnOnce() -> Option<Value>) -> Vec<Value> {
        let look = || {
            let guessed = guess()?;
            let guesses = list(&guessed, "titles").iter().take(8);
            let mut found: Vec<Value> = Vec::new();
            std::thread::scope(|scope| {
                let jobs: Vec<_> = guesses
                    .map(|g| scope.spawn(move || self.verify(g)))
                    .collect();
                for title in jobs.into_iter().filter_map(|j| j.join().ok().flatten()) {
                    let same = |t: &Value| {
                        t.s("kind") == title.s("kind") && t.n("tmdb") == title.n("tmdb")
                    };
                    if !found.iter().any(same) {
                        found.push(title);
                    }
                }
            });
            (!found.is_empty()).then(|| Value::from(found))
        };
        let found = self.remembered(format!("smart:{}", plain(query)), look);
        found.map_or(Vec::new(), |f| f.arr().to_vec())
    }

    /// The title a guess names, as TMDB has it.
    fn verify(&self, guess: &Value) -> Option<Value> {
        let kind = match guess.s("kind") {
            "movie" => TitleKind::Movie,
            "show" => TitleKind::Show,
            _ => return None,
        };
        let title = guess.s("title").trim();
        if title.is_empty() || title.len() > 512 {
            return None;
        }
        let found = self.search(kind, title, guess.n("year") as i32)?;
        let exactly = |t: &&Value| norm_title(t.s("title")) == norm_title(title);
        let nearly = |t: &&Value| same_title(t.s("title"), title);
        let hit = found
            .iter()
            .find(exactly)
            .or_else(|| found.iter().find(nearly));
        Some(with_kind(hit?.clone(), kind))
    }
}

/// A query as it is remembered: capitals and spaces make no difference.
fn plain(query: &str) -> String {
    let words: Vec<&str> = query.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

fn candidate(r: &Value) -> Value {
    let (name, date) = name_and_date(r);
    let mut o = Value::obj();
    o.push("tmdb", r.n("id") as i64);
    o.push("title", name);
    if let Some(y) = year_of(date) {
        o.push("year", y);
    }
    o.text("poster", r.s("poster_path"));
    let overview: String = r.s("overview").chars().take(280).collect();
    o.text("overview", &overview);
    o
}

fn with_kind(mut title: Value, kind: TitleKind) -> Value {
    title.push("kind", kind.as_str());
    title
}

/// Whether two names are the same title: equal once lower-cased and stripped of
/// punctuation, or one holds all the other's words with most of its own.
fn same_title(a: &str, b: &str) -> bool {
    let (a, b) = (norm_title(a), norm_title(b));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let wa: Vec<&str> = a.split(' ').collect();
    let wb: Vec<&str> = b.split(' ').collect();
    let common = wa.iter().filter(|w| wb.contains(w)).count();
    let (small, big) = (wa.len().min(wb.len()), wa.len().max(wb.len()));
    common == small && common * 3 >= big * 2
}

/// The first of TMDB's top results that is this title, from this year (±1).
fn pick(results: &[Value], title: &str, year: i32) -> Option<i64> {
    let is_it = |r: &&Value| {
        let (name, date) = name_and_date(r);
        let original = match r.s("original_title") {
            "" => r.s("original_name"),
            title => title,
        };
        // Nothing to judge by: take TMDB's word for it.
        let unnamed = name.is_empty() && original.is_empty();
        let named = unnamed || same_title(name, title) || same_title(original, title);
        let from = year_of(date).unwrap_or(0) as i32;
        let dated = year == 0 || from == 0 || (from - year).abs() <= 1;
        r.n("id") > 0.0 && named && dated
    };
    let found = results.iter().take(8).find(is_it)?;
    Some(found.n("id") as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_that_are_the_same() {
        assert!(same_title("Dune: Part Two", "Dune Part Two"));
        assert!(same_title("The Office (US)", "The Office US"));
        assert!(same_title("Severance", "severance"));
        assert!(!same_title("Dune", "Dune Part Two"));
        assert!(!same_title("ghost of the", "Ghost"));
        assert!(!same_title("", "x"));
    }

    #[test]
    fn picks_only_a_real_match() {
        let r = |id: i64, title: &str, date: &str| {
            let mut o = Value::obj();
            o.push("id", id);
            o.push("title", title);
            o.push("release_date", date);
            o
        };
        let results = vec![r(1, "Dune", "1984-12-14"), r(2, "Dune", "2021-09-15")];
        assert_eq!(pick(&results, "Dune", 2021), Some(2));
        assert_eq!(pick(&results, "Dune", 0), Some(1));
        assert_eq!(pick(&results, "Dune", 1999), None);
        assert_eq!(pick(&results, "Some Home Video", 0), None);
        let mut bare = Value::obj();
        bare.push("id", 7);
        assert_eq!(pick(&[bare], "Anything", 2020), Some(7));
    }
}
