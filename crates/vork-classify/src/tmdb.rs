//! TMDB: films, series and their seasons; posters from its image server
//! (ADR-0039, TMDB addendum). Estonian where TMDB has it, else English.

use serde_json::Value;

/// A film as TMDB knows it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Film {
    pub id: u64,
    pub title: String,
    pub original_title: String,
    pub year: Option<i64>,
    pub overview: String,
    /// The poster's path on TMDB's image server.
    pub poster: Option<String>,
    pub imdb: Option<String>,
}

/// A series as TMDB knows it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Series {
    pub id: u64,
    pub name: String,
    pub original_name: String,
    pub year: Option<i64>,
    pub poster: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Episode {
    pub number: u32,
    pub title: String,
    pub overview: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Season {
    pub number: u32,
    pub episodes: Vec<Episode>,
}

/// Where films and series are looked for.
pub trait VideoCatalogue {
    /// Its name in settings and in what it writes.
    fn name(&self) -> &'static str;
    /// Films that may be this one, best first.
    fn search_films(&self, title: &str, year: Option<i64>) -> Result<Vec<Film>, String>;
    /// One film with its overview and IMDb id.
    fn film(&self, id: u64) -> Result<Film, String>;
    /// Series that may be this one, best first.
    fn search_series(&self, name: &str, year: Option<i64>) -> Result<Vec<Series>, String>;
    /// One series by its id, named in English as searches name it.
    fn series(&self, id: u64) -> Result<Series, String>;
    /// A series' season; None when it hasn't that season.
    fn season(&self, series: u64, number: u32) -> Result<Option<Season>, String>;
    /// An image by its path; None when there is none.
    fn image(&self, path: &str) -> Result<Option<Vec<u8>>, String>;
}

/// TMDB's placeholder for an episode it has no name for in a language.
fn placeholder(name: &str) -> bool {
    let n = name.trim();
    n.is_empty() || n.strip_prefix("Episode ").is_some_and(|d| d.chars().all(|c| c.is_ascii_digit()))
}

fn json(s: &str) -> Result<Value, String> {
    serde_json::from_str(s).map_err(|e| format!("TMDB: {e}"))
}

fn string(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().trim().to_string()
}

fn year(v: &Value, k: &str) -> Option<i64> {
    v[k].as_str().and_then(|d| d.get(..4)).and_then(|y| y.parse().ok())
}

fn path(v: &Value, k: &str) -> Option<String> {
    v[k].as_str().filter(|p| !p.is_empty()).map(str::to_string)
}

fn film_of(v: &Value) -> Film {
    Film {
        id: v["id"].as_u64().unwrap_or_default(),
        title: string(v, "title"),
        original_title: string(v, "original_title"),
        year: year(v, "release_date"),
        overview: string(v, "overview"),
        poster: path(v, "poster_path"),
        imdb: v["imdb_id"].as_str().or_else(|| v["external_ids"]["imdb_id"].as_str()).filter(|s| !s.is_empty()).map(str::to_string),
    }
}

pub fn parse_film_search(json_text: &str) -> Result<Vec<Film>, String> {
    Ok(json(json_text)?["results"].as_array().map(|r| r.iter().map(film_of).collect()).unwrap_or_default())
}

/// A film's details in Estonian, English filling what Estonian lacks.
pub fn parse_film(local: &str, english: Option<&str>) -> Result<Film, String> {
    let v = json(local)?;
    let mut f = film_of(&v);
    // Without an Estonian title TMDB gives the original's: English then,
    // unless the film is Estonian.
    let untranslated = f.title == f.original_title && v["original_language"].as_str() != Some("et");
    if let Some(en) = english {
        let e = film_of(&json(en)?);
        if f.overview.is_empty() {
            f.overview = e.overview;
        }
        if (f.title.is_empty() || untranslated) && !e.title.is_empty() {
            f.title = e.title;
        }
        // Its poster then in English too, not in the original's language.
        if untranslated && e.poster.is_some() {
            f.poster = e.poster.clone();
        }
        f.imdb = f.imdb.or(e.imdb);
        f.poster = f.poster.or(e.poster);
    }
    Ok(f)
}

fn one_series(s: &Value) -> Series {
    Series { id: s["id"].as_u64().unwrap_or_default(), name: string(s, "name"), original_name: string(s, "original_name"), year: year(s, "first_air_date"), poster: path(s, "poster_path") }
}

/// One series (`/tv/{id}`).
pub fn parse_series(json_text: &str) -> Result<Series, String> {
    let s = json(json_text)?;
    Ok(one_series(&s))
}

pub fn parse_series_search(json_text: &str) -> Result<Vec<Series>, String> {
    let v = json(json_text)?;
    Ok(v["results"]
        .as_array()
        .map(|r| {
            r.iter()
                .map(one_series)
                .collect()
        })
        .unwrap_or_default())
}

fn episodes(v: &Value) -> Vec<Episode> {
    v["episodes"]
        .as_array()
        .map(|e| e.iter().map(|e| Episode { number: e["episode_number"].as_u64().unwrap_or_default() as u32, title: string(e, "name"), overview: string(e, "overview") }).collect())
        .unwrap_or_default()
}

/// A season in Estonian, English names and overviews filling the gaps.
pub fn parse_season(local: &str, english: Option<&str>) -> Result<Season, String> {
    let v = json(local)?;
    let mut s = Season { number: v["season_number"].as_u64().unwrap_or_default() as u32, episodes: episodes(&v) };
    if let Some(en) = english {
        let en = episodes(&json(en)?);
        for e in s.episodes.iter_mut() {
            let Some(o) = en.iter().find(|o| o.number == e.number) else { continue };
            if placeholder(&e.title) && !placeholder(&o.title) {
                e.title = o.title.clone();
            }
            if e.overview.is_empty() {
                e.overview = o.overview.clone();
            }
        }
    }
    Ok(s)
}

const API: &str = "https://api.themoviedb.org/3";
const IMAGES: &str = "https://image.tmdb.org/t/p/w500";
/// At most four requests a second.
const SPACING: std::time::Duration = std::time::Duration::from_millis(250);
const MAX_IMAGE: u64 = 8 << 20;

/// TMDB with the owner's API key.
pub struct Tmdb {
    agent: ureq::Agent,
    key: String,
    last: std::sync::Mutex<Option<std::time::Instant>>,
}

impl Tmdb {
    pub fn new(user_agent: &str, key: &str) -> Self {
        let agent = ureq::AgentBuilder::new().user_agent(user_agent).timeout(std::time::Duration::from_secs(30)).build();
        Tmdb { agent, key: key.trim().to_string(), last: std::sync::Mutex::new(None) }
    }

    fn wait_turn(&self) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = *last {
            let wait = SPACING.saturating_sub(at.elapsed());
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
        *last = Some(std::time::Instant::now());
    }

    /// An API answer; a 404 is None. The key never appears in errors.
    fn get(&self, what: &str, query: &str) -> Result<Option<String>, String> {
        let url = format!("{API}/{what}?api_key={}{query}", self.key);
        let r = crate::catalogue::retrying(crate::catalogue::BUSY_WAIT, || {
            self.wait_turn();
            match self.agent.get(&url).call() {
                Ok(r) => r.into_string().map(Some).map_err(|e| (None, format!("TMDB: {e}"))),
                Err(ureq::Error::Status(404, _)) => Ok(None),
                Err(ureq::Error::Status(code, _)) => Err((Some(code), format!("TMDB answered {code}"))),
                Err(ureq::Error::Transport(e)) => Err((None, format!("TMDB: {}", e.kind()))),
            }
        });
        r
    }

    fn both(&self, what: &str, extra: &str) -> Result<Option<(String, String)>, String> {
        let Some(local) = self.get(what, &format!("&language=et-EE{extra}"))? else { return Ok(None) };
        let english = self.get(what, "&language=en-US")?.unwrap_or_default();
        Ok(Some((local, english)))
    }
}

/// A search's query: in English, as files are mostly named, so its
/// titles can be compared with theirs.
fn search_query(text: &str, year: Option<i64>, year_key: &str) -> String {
    let mut q = format!("&query={}&language=en-US", crate::catalogue::encode(text));
    if let Some(y) = year {
        q += &format!("&{year_key}={y}");
    }
    q
}

impl VideoCatalogue for Tmdb {
    fn name(&self) -> &'static str {
        "tmdb"
    }
    fn search_films(&self, title: &str, year: Option<i64>) -> Result<Vec<Film>, String> {
        let found = parse_film_search(&self.get("search/movie", &search_query(title, year, "year"))?.unwrap_or_default())?;
        if found.is_empty() && year.is_some() {
            return self.search_films(title, None);
        }
        Ok(found)
    }
    fn film(&self, id: u64) -> Result<Film, String> {
        let (local, english) = self.both(&format!("movie/{id}"), "&append_to_response=external_ids")?.ok_or_else(|| format!("TMDB has no film {id}"))?;
        parse_film(&local, Some(&english))
    }
    fn search_series(&self, name: &str, year: Option<i64>) -> Result<Vec<Series>, String> {
        let found = parse_series_search(&self.get("search/tv", &search_query(name, year, "first_air_date_year"))?.unwrap_or_default())?;
        if found.is_empty() && year.is_some() {
            return self.search_series(name, None);
        }
        Ok(found)
    }
    fn series(&self, id: u64) -> Result<Series, String> {
        parse_series(&self.get(&format!("tv/{id}"), "&language=en-US")?.ok_or_else(|| format!("TMDB has no series {id}"))?)
    }
    fn season(&self, series: u64, number: u32) -> Result<Option<Season>, String> {
        match self.both(&format!("tv/{series}/season/{number}"), "")? {
            Some((local, english)) => parse_season(&local, Some(&english)).map(Some),
            None => Ok(None),
        }
    }
    fn image(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
        use std::io::Read;
        self.wait_turn();
        match self.agent.get(&format!("{IMAGES}{path}")).call() {
            Ok(r) => {
                let mut data = Vec::new();
                r.into_reader().take(MAX_IMAGE + 1).read_to_end(&mut data).map_err(|e| format!("TMDB image: {e}"))?;
                Ok((data.len() as u64 <= MAX_IMAGE).then_some(data))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(code, _)) => Err(format!("TMDB image answered {code}")),
            Err(ureq::Error::Transport(e)) => Err(format!("TMDB image: {}", e.kind())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn film_search_reads_results() {
        let f = parse_film_search(&fixture("tmdb-search-movie.json")).unwrap();
        assert_eq!(f[0].id, 916728);
        assert_eq!(f[0].title, "Slingshot");
        assert_eq!(f[0].year, Some(2024));
        assert_eq!(f[0].poster.as_deref(), Some("/e6cCBe7DQOn9OFdFJ0eyVwSC8hR.jpg"));
    }

    #[test]
    fn a_film_without_an_estonian_overview_takes_the_english() {
        let f = parse_film(&fixture("tmdb-movie-et.json"), Some(&fixture("tmdb-movie-en.json"))).unwrap();
        assert!(f.overview.starts_with("An elite trio of astronauts"), "{}", f.overview);
        assert_eq!(f.imdb.as_deref(), Some("tt12616480"));
        assert_eq!(f.year, Some(2024));
    }

    #[test]
    fn a_film_without_an_estonian_title_takes_the_english_not_the_original() {
        let f = parse_film(&fixture("tmdb-movie-snow-et.json"), Some(&fixture("tmdb-movie-snow-en.json"))).unwrap();
        assert_eq!(f.title, "Society of the Snow");
        assert_eq!(f.original_title, "La sociedad de la nieve");
        assert_eq!(f.poster.as_deref(), Some("/2e853FDVSIso600RqAMunPxiZjq.jpg"), "the English poster, not the original's");
    }

    #[test]
    fn an_estonian_film_keeps_its_estonian_title() {
        let f = parse_film(&fixture("tmdb-movie-jan-et.json"), Some(&fixture("tmdb-movie-jan-en.json"))).unwrap();
        assert_eq!(f.title, "Jan Uuspõld läheb koju");
    }

    #[test]
    fn searches_are_in_english() {
        assert!(search_query("Society of the Snow", Some(2023), "year").contains("&language=en-US"));
        assert!(search_query("Society of the Snow", Some(2023), "year").contains("&year=2023"));
    }

    #[test]
    fn series_search_reads_results() {
        let s = parse_series_search(&fixture("tmdb-search-tv.json")).unwrap();
        assert_eq!((s[0].id, s[0].name.as_str(), s[0].year), (4327, "Mr. Bean", Some(1990)));
        assert_eq!(s[0].poster.as_deref(), Some("/pUNQV35kDaKuejnXGNiUeEBurNE.jpg"));
    }

    #[test]
    fn placeholder_episode_names_take_the_english() {
        let s = parse_season(&fixture("tmdb-season1-et.json"), Some(&fixture("tmdb-season1-en.json"))).unwrap();
        let e = s.episodes.iter().find(|e| e.number == 3).unwrap();
        assert_eq!(e.title, "The Curse of Mr. Bean");
        assert!(e.overview.contains("swimming pool"), "{}", e.overview);
    }

    #[test]
    fn specials_are_read_too() {
        let s = parse_season(&fixture("tmdb-season0-et.json"), Some(&fixture("tmdb-season0-en.json"))).unwrap();
        assert_eq!(s.number, 0);
        assert_eq!(s.episodes.iter().find(|e| e.number == 14).unwrap().title, "Happy Birthday Mr Bean");
    }

    #[test]
    fn parses_one_series() {
        let s = parse_series(r#"{"id": 77, "name": "The Real Name", "original_name": "Päris nimi", "first_air_date": "2001-05-02", "poster_path": "/r.jpg"}"#).unwrap();
        assert_eq!((s.id, s.name.as_str(), s.original_name.as_str(), s.year, s.poster.as_deref()), (77, "The Real Name", "Päris nimi", Some(2001), Some("/r.jpg")));
    }
}
