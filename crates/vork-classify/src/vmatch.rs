//! What is decided for a film or an episode, and what is written for it
//! (ADR-0039, TMDB addendum). Scores rest on names: video lengths aren't
//! read reliably yet.

use crate::tmdb::{Episode, Film, Season, Series, VideoCatalogue};
use crate::video::{Video, What};
use crate::write::{now_ms, RETRY_MS, SURE};
use libvork::{AttrValue, RecordView, TxStep};
use std::collections::HashMap;

/// How many search results are scored.
const LOOKED_UP: usize = 5;

#[derive(Debug, Clone, PartialEq)]
pub enum VOutcome {
    NotFound,
    Film { film: Film, score: f64 },
    Episode { series: Series, season: u32, episode: Episode, score: f64 },
}

/// What a pass has asked already: a series' search and its seasons.
#[derive(Default)]
pub struct Lookups {
    series: HashMap<(String, Option<i64>), Option<(Series, f64)>>,
    seasons: HashMap<(u64, u32), Option<Season>>,
}

/// How alike two names are, 0.0–1.0: the words they share.
pub fn likeness(a: &str, b: &str) -> f64 {
    let words = |s: &str| crate::score::normalize(s).split(' ').filter(|w| !w.is_empty()).map(str::to_string).collect::<std::collections::BTreeSet<_>>();
    let (a, b) = (words(a), words(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    2.0 * a.intersection(&b).count() as f64 / (a.len() + b.len()) as f64
}

pub fn year_score(ours: Option<i64>, theirs: Option<i64>) -> f64 {
    match (ours, theirs) {
        (Some(a), Some(b)) if a == b => 1.0,
        (Some(a), Some(b)) if (a - b).abs() == 1 => 0.5,
        (Some(_), Some(_)) => 0.0,
        _ => 0.5,
    }
}

pub fn film_score(title: &str, year: Option<i64>, film: &Film) -> f64 {
    0.7 * likeness(title, &film.title).max(likeness(title, &film.original_title)) + 0.3 * year_score(year, film.year)
}

pub fn series_score(name: &str, year: Option<i64>, series: &Series) -> f64 {
    0.7 * likeness(name, &series.name).max(likeness(name, &series.original_name)) + 0.3 * year_score(year, series.year)
}

/// Titles this alike are the same episode's.
const SAME_TITLE: f64 = 0.8;

/// The episode a file is, in its season, with how sure that is.
pub fn episode_pick<'a>(season: &'a Season, number: u32, title: Option<&str>) -> Option<(&'a Episode, f64)> {
    let numbered = season.episodes.iter().find(|e| e.number == number);
    let Some(title) = title else { return numbered.map(|e| (e, 0.75)) };
    if let Some(e) = numbered.filter(|e| likeness(title, &e.title) >= SAME_TITLE) {
        return Some((e, 1.0));
    }
    // Numbered otherwise (TVDB's numbering): the one with the file's title.
    let titled = season
        .episodes
        .iter()
        .map(|e| (e, likeness(title, &e.title)))
        .filter(|(_, l)| *l >= SAME_TITLE)
        .max_by(|a, b| a.1.total_cmp(&b.1));
    titled.map(|(e, _)| (e, 1.0)).or_else(|| numbered.map(|e| (e, 0.25)))
}

/// The best of scored candidates; the first of equals.
fn best<T>(found: Vec<T>, score: impl Fn(&T) -> f64) -> Option<(T, f64)> {
    let mut out: Option<(T, f64)> = None;
    for c in found.into_iter().take(LOOKED_UP) {
        let s = score(&c);
        if out.as_ref().is_none_or(|(_, b)| s > *b) {
            out = Some((c, s));
        }
    }
    out
}

/// The best film or episode for a video. An error decides nothing.
pub fn decide_video(v: &Video, cat: &dyn VideoCatalogue, l: &mut Lookups) -> Result<VOutcome, String> {
    match &v.what {
        What::Film { title, year } => {
            let Some((found, score)) = best(cat.search_films(title, *year)?, |f| film_score(title, *year, f)) else { return Ok(VOutcome::NotFound) };
            Ok(VOutcome::Film { film: cat.film(found.id)?, score })
        }
        What::Episode { series, year, season, episode, title } => {
            let key = (series.clone(), *year);
            if !l.series.contains_key(&key) {
                let found = best(cat.search_series(series, *year)?, |s| series_score(series, *year, s));
                l.series.insert(key.clone(), found);
            }
            let Some((s, series_sure)) = l.series[&key].clone() else { return Ok(VOutcome::NotFound) };
            if !l.seasons.contains_key(&(s.id, *season)) {
                let found = cat.season(s.id, *season)?;
                l.seasons.insert((s.id, *season), found);
            }
            let Some(found) = &l.seasons[&(s.id, *season)] else { return Ok(VOutcome::NotFound) };
            let Some((e, episode_sure)) = episode_pick(found, *episode, title.as_deref()) else { return Ok(VOutcome::NotFound) };
            Ok(VOutcome::Episode { score: 0.6 * series_sure + 0.4 * episode_sure, episode: e.clone(), season: *season, series: s })
        }
    }
}

/// Whether a video is to be matched now: never a person's; one never
/// matched unless looked for lately; an unsure match over 30 days old.
/// `again`: looked for lately or not.
pub fn video_needs_work(v: &Video, now: i64, again: bool) -> bool {
    if v.by_person {
        return false;
    }
    let rested = again || v.checked.is_none_or(|c| now - c > RETRY_MS);
    if v.source.is_none() {
        return rested;
    }
    v.matched.is_some_and(|m| m < SURE) && rested
}

/// Keys a match may write; one an outcome hasn't is taken away.
const OPTIONAL: &[&str] = &["media.year", "media.overview", "media.imdb", "media.series", "media.series.source", "media.season", "media.episode"];

/// The write for a video's match; `poster` a stored poster's cap.
pub fn video_step(catalogue: &str, o: &VOutcome, poster: Option<&str>, r: &RecordView, by_person: bool) -> Option<TxStep> {
    let s = |v: &str| AttrValue::Str(v.to_string());
    let mut attrs: Vec<(String, AttrValue)> = Vec::new();
    let score = match o {
        VOutcome::NotFound => return None,
        VOutcome::Film { film, score } => {
            attrs.push(("media.kind".into(), s("movie")));
            attrs.push(("media.title".into(), s(&film.title)));
            attrs.push(("media.source".into(), s(&format!("{catalogue}:movie/{}", film.id))));
            if let Some(y) = film.year {
                attrs.push(("media.year".into(), AttrValue::Int(y)));
            }
            if !film.overview.is_empty() {
                attrs.push(("media.overview".into(), s(&film.overview)));
            }
            if let Some(i) = &film.imdb {
                attrs.push(("media.imdb".into(), s(i)));
            }
            *score
        }
        VOutcome::Episode { series, season, episode, score } => {
            attrs.push(("media.kind".into(), s("episode")));
            attrs.push(("media.title".into(), s(&episode.title)));
            attrs.push(("media.source".into(), s(&format!("{catalogue}:tv/{}/season/{season}/episode/{}", series.id, episode.number))));
            attrs.push(("media.series".into(), s(&series.name)));
            attrs.push(("media.series.source".into(), s(&format!("{catalogue}:tv/{}", series.id))));
            attrs.push(("media.season".into(), AttrValue::Int(*season as i64)));
            attrs.push(("media.episode".into(), AttrValue::Int(episode.number as i64)));
            if let Some(y) = series.year {
                attrs.push(("media.year".into(), AttrValue::Int(y)));
            }
            if !episode.overview.is_empty() {
                attrs.push(("media.overview".into(), s(&episode.overview)));
            }
            *score
        }
    };
    attrs.push(("media.match".into(), AttrValue::Float(if by_person { 1.0 } else { score })));
    attrs.push(("media.checked".into(), AttrValue::Int(now_ms())));
    if by_person {
        attrs.push(("media.by".into(), s("person")));
    }
    let unset = OPTIONAL.iter().filter(|k| !attrs.iter().any(|(a, _)| a == *k)).map(|k| k.to_string()).collect();
    let blocks = poster.map(|p| {
        let (caps, set) = crate::write::with_block(r, "block:poster", p);
        attrs.extend(set);
        caps
    });
    Some(TxStep::Set { id: r.id.clone(), attrs, unset, data: None, blocks })
}

/// The write for a video nothing was found for: when it was looked for.
pub fn checked_step(v: &Video) -> TxStep {
    TxStep::Set { id: v.id.clone(), attrs: vec![("media.checked".into(), AttrValue::Int(now_ms()))], unset: vec![], data: None, blocks: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn film(id: u64, title: &str, year: i64) -> Film {
        Film { id, title: title.into(), original_title: title.into(), year: Some(year), overview: String::new(), poster: Some(format!("/p{id}.jpg")), imdb: None }
    }
    fn series(id: u64, name: &str, year: i64) -> Series {
        Series { id, name: name.into(), original_name: name.into(), year: Some(year), poster: Some(format!("/s{id}.jpg")) }
    }
    fn ep(n: u32, t: &str) -> Episode {
        Episode { number: n, title: t.into(), overview: format!("about {t}") }
    }
    fn specials() -> Season {
        Season { number: 0, episodes: vec![ep(14, "Happy Birthday Mr Bean"), ep(15, "The Chair")] }
    }

    struct Fake {
        films: Vec<Film>,
        series: Vec<Series>,
        seasons: Vec<(u64, Season)>,
        fail: bool,
        searches: Cell<usize>,
    }
    impl Fake {
        fn new() -> Fake {
            Fake {
                films: vec![film(1, "Slingshot", 1990), film(916728, "Slingshot", 2024)],
                series: vec![series(2530, "Mr. Bean: The Animated Series", 2002), series(4327, "Mr. Bean", 1990)],
                seasons: vec![(4327, Season { number: 1, episodes: vec![ep(3, "The Curse of Mr. Bean")] }), (4327, specials())],
                fail: false,
                searches: Cell::new(0),
            }
        }
    }
    impl VideoCatalogue for Fake {
        fn series(&self, id: u64) -> Result<Series, String> {
            Err(format!("no series {id} here"))
        }
        fn name(&self) -> &'static str {
            "tmdb"
        }
        fn search_films(&self, _: &str, _: Option<i64>) -> Result<Vec<Film>, String> {
            if self.fail {
                return Err("TMDB answered 500".into());
            }
            Ok(self.films.clone())
        }
        fn film(&self, id: u64) -> Result<Film, String> {
            let mut f = self.films.iter().find(|f| f.id == id).cloned().ok_or("none")?;
            f.overview = "An elite trio".into();
            f.imdb = Some("tt12616480".into());
            Ok(f)
        }
        fn search_series(&self, _: &str, _: Option<i64>) -> Result<Vec<Series>, String> {
            self.searches.set(self.searches.get() + 1);
            Ok(self.series.clone())
        }
        fn season(&self, s: u64, n: u32) -> Result<Option<Season>, String> {
            Ok(self.seasons.iter().find(|(id, x)| *id == s && x.number == n).map(|(_, x)| x.clone()))
        }
        fn image(&self, _: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
    }

    fn video(what: What) -> Video {
        Video { id: "v".into(), path: String::new(), what, by_person: false, source: None, checked: None, matched: None }
    }
    fn a_film(t: &str, y: Option<i64>) -> Video {
        video(What::Film { title: t.into(), year: y })
    }
    fn an_episode(season: u32, episode: u32, title: Option<&str>) -> Video {
        video(What::Episode { series: "Mr. Bean".into(), year: None, season, episode, title: title.map(str::to_string) })
    }

    #[test]
    fn names_alike_across_punctuation() {
        assert_eq!(likeness("Mr Bean", "Mr. Bean"), 1.0);
        assert!(likeness("Mr. Bean", "Mr. Bean: The Animated Series") < 0.7);
        assert_eq!(likeness("Heat", "Cold"), 0.0);
    }

    #[test]
    fn years_count_a_third() {
        assert_eq!(film_score("Slingshot", Some(2024), &film(1, "Slingshot", 2024)), 1.0);
        assert!((film_score("Slingshot", Some(2024), &film(1, "Slingshot", 2023)) - 0.85).abs() < 1e-9);
        assert!((film_score("Slingshot", None, &film(1, "Slingshot", 2024)) - 0.85).abs() < 1e-9);
        assert!((film_score("Slingshot", Some(2024), &film(1, "Slingshot", 1990)) - 0.7).abs() < 1e-9);
    }

    #[test]
    fn an_episode_by_number_and_title() {
        let s = Season { number: 1, episodes: vec![ep(3, "The Curse of Mr. Bean")] };
        assert_eq!(episode_pick(&s, 3, Some("The Curse of Mr. Bean")).map(|(e, x)| (e.number, x)), Some((3, 1.0)));
        assert_eq!(episode_pick(&s, 3, None).map(|(e, x)| (e.number, x)), Some((3, 0.75)));
        assert_eq!(episode_pick(&s, 3, Some("Something Else")).map(|(e, x)| (e.number, x)), Some((3, 0.25)));
        assert_eq!(episode_pick(&s, 9, None), None);
    }

    #[test]
    fn a_special_numbered_otherwise_is_found_by_its_title() {
        assert_eq!(episode_pick(&specials(), 15, Some("Happy Birthday Mr. Bean")).map(|(e, x)| (e.number, x)), Some((14, 1.0)));
    }

    #[test]
    fn the_film_of_the_right_year_wins_with_its_details() {
        let VOutcome::Film { film, score } = decide_video(&a_film("Slingshot", Some(2024)), &Fake::new(), &mut Lookups::default()).unwrap() else { panic!() };
        assert_eq!((film.id, score), (916728, 1.0));
        assert_eq!(film.imdb.as_deref(), Some("tt12616480"));
        assert_eq!(film.overview, "An elite trio");
    }

    #[test]
    fn an_episode_of_the_right_series() {
        let VOutcome::Episode { series, season, episode, score } = decide_video(&an_episode(1, 3, Some("The Curse of Mr. Bean")), &Fake::new(), &mut Lookups::default()).unwrap() else { panic!() };
        assert_eq!((series.id, season, episode.number), (4327, 1, 3));
        // The series without a year: 0.6 × (0.7 + 0.15) + 0.4 × 1.
        assert!((score - 0.91).abs() < 1e-9, "{score}");
    }

    #[test]
    fn a_series_is_searched_once_a_pass() {
        let (f, mut l) = (Fake::new(), Lookups::default());
        decide_video(&an_episode(1, 3, None), &f, &mut l).unwrap();
        decide_video(&an_episode(0, 15, Some("Happy Birthday Mr. Bean")), &f, &mut l).unwrap();
        assert_eq!(f.searches.get(), 1);
    }

    #[test]
    fn nothing_found_and_failures() {
        let mut f = Fake::new();
        f.films.clear();
        assert_eq!(decide_video(&a_film("Nothing", None), &f, &mut Lookups::default()), Ok(VOutcome::NotFound));
        assert_eq!(decide_video(&an_episode(7, 1, None), &Fake::new(), &mut Lookups::default()), Ok(VOutcome::NotFound));
        let mut f = Fake::new();
        f.fail = true;
        assert!(decide_video(&a_film("Slingshot", None), &f, &mut Lookups::default()).is_err());
    }

    #[test]
    fn a_persons_choice_is_left_alone_and_unsure_matches_rest() {
        let now = 100 * 86_400_000;
        let mut v = a_film("X", None);
        assert!(video_needs_work(&v, now, false));
        v.checked = Some(now - 1000);
        assert!(!video_needs_work(&v, now, false));
        assert!(video_needs_work(&v, now, true));
        v.source = Some("tmdb:movie/1".into());
        v.matched = Some(1.0);
        assert!(!video_needs_work(&v, now, true));
        v.matched = Some(0.5);
        v.checked = Some(now - RETRY_MS - 1);
        assert!(video_needs_work(&v, now, false));
        v.by_person = true;
        assert!(!video_needs_work(&v, now, true));
    }

    fn rec() -> RecordView {
        RecordView { id: "v".into(), attrs: vec![("type".into(), AttrValue::Str("video/x-matroska".into())), ("block:thumb".into(), AttrValue::Int(1))], blocks: vec!["content".into(), "thumb".into()] }
    }
    fn attrs(s: &TxStep) -> HashMap<String, AttrValue> {
        let TxStep::Set { attrs, .. } = s else { panic!() };
        attrs.iter().cloned().collect()
    }

    #[test]
    fn a_film_is_written_with_its_poster() {
        let mut f = film(916728, "Slingshot", 2024);
        f.imdb = Some("tt12616480".into());
        f.overview = "An elite trio".into();
        let step = video_step("tmdb", &VOutcome::Film { film: f, score: 1.0 }, Some("poster"), &rec(), false).unwrap();
        let a = attrs(&step);
        assert_eq!(a["media.kind"], AttrValue::Str("movie".into()));
        assert_eq!(a["media.title"], AttrValue::Str("Slingshot".into()));
        assert_eq!(a["media.year"], AttrValue::Int(2024));
        assert_eq!(a["media.overview"], AttrValue::Str("An elite trio".into()));
        assert_eq!(a["media.source"], AttrValue::Str("tmdb:movie/916728".into()));
        assert_eq!(a["media.imdb"], AttrValue::Str("tt12616480".into()));
        assert_eq!(a["media.match"], AttrValue::Float(1.0));
        let TxStep::Set { blocks: Some(b), .. } = &step else { panic!() };
        assert_eq!(b[0], "content");
        assert!(b.contains(&"thumb".to_string()));
        assert_eq!(a["block:poster"], AttrValue::Int(b.iter().position(|c| c == "poster").unwrap() as i64));
    }

    #[test]
    fn an_episode_is_written_with_its_series() {
        let o = VOutcome::Episode { series: series(4327, "Mr. Bean", 1990), season: 0, episode: ep(14, "Happy Birthday Mr Bean"), score: 0.91 };
        let a = attrs(&video_step("tmdb", &o, None, &rec(), false).unwrap());
        assert_eq!(a["media.kind"], AttrValue::Str("episode".into()));
        assert_eq!(a["media.title"], AttrValue::Str("Happy Birthday Mr Bean".into()));
        assert_eq!(a["media.series"], AttrValue::Str("Mr. Bean".into()));
        assert_eq!(a["media.series.source"], AttrValue::Str("tmdb:tv/4327".into()));
        assert_eq!((a["media.season"].clone(), a["media.episode"].clone()), (AttrValue::Int(0), AttrValue::Int(14)));
        assert_eq!(a["media.source"], AttrValue::Str("tmdb:tv/4327/season/0/episode/14".into()));
        assert!(!a.contains_key("block:poster"));
    }

    #[test]
    fn a_persons_choice_is_marked_sure_and_theirs() {
        let a = attrs(&video_step("tmdb", &VOutcome::Film { film: film(1, "X", 2000), score: 0.3 }, None, &rec(), true).unwrap());
        assert_eq!(a["media.match"], AttrValue::Float(1.0));
        assert_eq!(a["media.by"], AttrValue::Str("person".into()));
    }
}
