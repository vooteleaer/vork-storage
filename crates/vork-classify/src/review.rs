//! What a person is asked to look at: matches under `SURE` and albums
//! or videos nothing was found for, the least sure first (ADR-0039).

use crate::album::Album;
use crate::tmdb::VideoCatalogue;
use crate::video::{Video, What};
use crate::vmatch::{episode_pick, film_score, series_score, VOutcome};
use crate::write::SURE;
use libvork::{AttrValue, TxStep};
use serde_json::{json, Value};

/// The albums and videos to review, as the page lists them.
pub fn review(albums: &[Album], videos: &[Video]) -> Vec<Value> {
    let mut out: Vec<(Option<f64>, String, Value)> = Vec::new();
    for a in albums {
        let open: Vec<_> = a.tracks.iter().filter(|t| !t.by_person).collect();
        let Some(first) = open.first() else { continue };
        let matched = open.iter().find(|t| t.source.is_some());
        let (source, score) = match matched {
            Some(t) => (t.source.clone(), t.matched),
            // Not found: only once it was looked for.
            None if open.iter().any(|t| t.checked.is_some()) => (None, None),
            None => continue,
        };
        if score.is_some_and(|s| s >= SURE) {
            continue;
        }
        let path = first.path.rsplit_once('/').map_or("", |(f, _)| f).to_string();
        out.push((score, path.clone(), json!({"kind": "album", "key": a.key, "path": path, "title": a.title, "artist": a.artist, "tracks": open.len(), "score": score, "source": source})));
    }
    for v in videos.iter().filter(|v| !v.by_person) {
        let listed = match (&v.source, v.matched) {
            (Some(_), Some(m)) => m < SURE,
            (Some(_), None) => false,
            (None, _) => v.checked.is_some(),
        };
        if !listed {
            continue;
        }
        let score = v.source.as_ref().and(v.matched);
        let title = match &v.what {
            What::Film { title, .. } => title.clone(),
            What::Episode { series, season, episode, .. } => format!("{series} S{season:02}E{episode:02}"),
        };
        out.push((score, v.path.clone(), json!({"kind": "video", "key": v.id, "path": v.path, "title": title, "artist": "", "tracks": 1, "score": score, "source": v.source})));
    }
    // Not found first, then the least sure; by path within.
    out.sort_by(|a, b| a.0.unwrap_or(-1.0).total_cmp(&b.0.unwrap_or(-1.0)).then_with(|| a.1.cmp(&b.1)));
    out.into_iter().map(|(_, _, v)| v).collect()
}

/// A person saying the current match is right: each open track, or the
/// video, with a match becomes theirs.
pub fn confirm_steps(albums: &[Album], videos: &[Video], kind: &str, key: &str, source: &str) -> Result<Vec<TxStep>, String> {
    let mark = |id: &str| TxStep::Set {
        id: id.to_string(),
        attrs: vec![("media.by".into(), AttrValue::Str("person".into())), ("media.match".into(), AttrValue::Float(1.0))],
        unset: vec![],
        data: None,
        blocks: None,
    };
    let ids: Vec<&str> = match kind {
        "album" => {
            let a = albums.iter().find(|a| a.key == key).ok_or("no such item")?;
            let open: Vec<_> = a.tracks.iter().filter(|t| !t.by_person && t.source.is_some()).collect();
            // Only the match the person saw, on every open track.
            if open.iter().any(|t| t.source.as_deref() != Some(source)) {
                return Err("changed meanwhile, reload".into());
            }
            open.iter().map(|t| t.id.as_str()).collect()
        }
        "video" => {
            let v = videos.iter().find(|v| v.id == key).ok_or("no such item")?;
            match v.source.as_deref() {
                _ if v.by_person => vec![],
                None => vec![],
                Some(s) if s != source => return Err("changed meanwhile, reload".into()),
                Some(_) => vec![v.id.as_str()],
            }
        }
        _ => return Err("no such item".into()),
    };
    if ids.is_empty() {
        return Err("no match to confirm".into());
    }
    Ok(ids.into_iter().map(mark).collect())
}

/// Films or series that may be video `v`, scored against it, best first
/// (at most 10). `as_`: "film", "series", or "" for what its path says;
/// `q`, when not blank, is searched for instead of the parsed name.
pub fn video_search_answer(v: &Video, cat: &dyn VideoCatalogue, q: &str, as_: &str) -> Result<Value, String> {
    let (film_name, series_name, year) = names(v);
    let q = q.trim();
    let series = match as_ {
        "film" => false,
        "series" => true,
        _ => matches!(v.what, What::Episode { .. }),
    };
    let mut found: Vec<(f64, Value)> = if series {
        let name = if q.is_empty() { series_name } else { q.to_string() };
        cat.search_series(&name, year)?
            .into_iter()
            .take(ANSWERED)
            .map(|s| (series_score(&name, year, &s), json!({"source": format!("{}:tv/{}", cat.name(), s.id), "title": s.name, "year": s.year})))
            .collect()
    } else {
        let name = if q.is_empty() { film_name } else { q.to_string() };
        cat.search_films(&name, year)?
            .into_iter()
            .take(ANSWERED)
            .map(|f| (film_score(&name, year, &f), json!({"source": format!("{}:movie/{}", cat.name(), f.id), "title": f.title, "year": f.year})))
            .collect()
    };
    found.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(Value::Array(found.into_iter().map(|(score, mut v)| { v["score"] = json!(score); v }).collect()))
}

/// The match a person chose for video `v` from a search's `source`.
pub fn video_choice(v: &Video, cat: &dyn VideoCatalogue, source: &str) -> Result<VOutcome, String> {
    let (film_name, series_name, year) = names(v);
    let rest = source.strip_prefix(cat.name()).and_then(|r| r.strip_prefix(':')).ok_or("not a source of this scraper")?;
    if let Some(id) = rest.strip_prefix("movie/") {
        let film = cat.film(id.parse().map_err(|_| "a bad id")?)?;
        let score = film_score(&film_name, year, &film);
        return Ok(VOutcome::Film { film, score });
    }
    let id: u64 = rest.strip_prefix("tv/").ok_or("not a film or a series")?.parse().map_err(|_| "a bad id")?;
    let What::Episode { season, episode, title, .. } = &v.what else { return Err("not an episode".into()) };
    let series = cat.series(id)?;
    let found = cat.season(id, *season)?.ok_or("the series has no such season")?;
    let (e, sure) = episode_pick(&found, *episode, title.as_deref()).ok_or("the season has no such episode")?;
    Ok(VOutcome::Episode { score: 0.6 * series_score(&series_name, year, &series) + 0.4 * sure, episode: e.clone(), season: *season, series })
}

/// How many results a search answers with.
const ANSWERED: usize = 10;

/// A video's name as a film, as a series, and its year.
fn names(v: &Video) -> (String, String, Option<i64>) {
    match &v.what {
        What::Film { title, year } => (title.clone(), title.clone(), *year),
        What::Episode { series, year, title, .. } => (title.clone().unwrap_or_else(|| series.clone()), series.clone(), *year),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::album::Track;

    fn track(id: &str, folder: &str, source: Option<&str>, matched: Option<f64>, checked: Option<i64>, by_person: bool) -> Track {
        Track {
            id: id.into(),
            path: format!("{folder}/{id}.flac"),
            title: id.into(),
            artist: "A".into(),
            album_artist: None,
            album: folder.into(),
            disc: 1,
            number: 1,
            secs: Some(200),
            mb_release: None,
            mb_recording: None,
            by_person,
            source: source.map(str::to_string),
            checked,
            matched,
            extracted: true,
        }
    }
    fn album(key: &str, tracks: Vec<Track>) -> Album {
        Album { key: key.into(), title: key.into(), artist: "A".into(), tracks, whole: None }
    }
    fn video(id: &str, matched: Option<f64>, source: Option<&str>) -> Video {
        Video { id: id.into(), path: format!("/Movies/{id}.mkv"), what: What::Film { title: id.into(), year: None }, by_person: false, source: source.map(str::to_string), checked: Some(1), matched }
    }
    fn keys(v: &[Value]) -> Vec<String> {
        v.iter().map(|i| i["key"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn lists_unsure_and_not_found_lowest_first() {
        let albums = vec![
            album("sure", vec![track("s1", "/m/sure", Some("musicbrainz:release/1"), Some(1.0), Some(1), false)]),
            album("unsure", vec![track("u1", "/m/unsure", Some("musicbrainz:release/2"), Some(0.2), Some(1), false)]),
            album("lost", vec![track("l1", "/m/lost", None, None, Some(1), false)]),
            album("new", vec![track("n1", "/m/new", None, None, None, false)]),
        ];
        let r = review(&albums, &[]);
        assert_eq!(keys(&r), ["lost", "unsure"]);
        assert!(r[0]["score"].is_null() && r[0]["source"].is_null());
        assert_eq!(r[1]["score"], 0.2);
        assert_eq!(r[1]["source"], "musicbrainz:release/2");
        assert_eq!(r[1]["kind"], "album");
        assert_eq!(r[1]["path"], "/m/unsure");
    }

    #[test]
    fn a_persons_choice_is_not_listed() {
        let albums = vec![
            album("theirs", vec![track("t1", "/m/t", Some("musicbrainz:release/1"), Some(1.0), Some(1), true)]),
            album("half", vec![
                track("h1", "/m/h", Some("musicbrainz:release/3"), Some(1.0), Some(1), true),
                track("h2", "/m/h", Some("musicbrainz:release/3"), Some(0.5), Some(1), false),
                track("h3", "/m/h", Some("musicbrainz:release/3"), Some(0.5), Some(1), false),
            ]),
        ];
        let r = review(&albums, &[]);
        assert_eq!(keys(&r), ["half"]);
        assert_eq!(r[0]["tracks"], 2);
        assert_eq!(r[0]["score"], 0.5);
    }

    #[test]
    fn videos_are_listed_like_albums() {
        let videos = vec![video("Bean", Some(0.61), Some("tmdb:tv/4327/season/0/episode/8")), video("Heat", Some(0.95), Some("tmdb:movie/949"))];
        let r = review(&[], &videos);
        assert_eq!(keys(&r), ["Bean"]);
        assert_eq!(r[0]["kind"], "video");
        assert_eq!(r[0]["tracks"], 1);
        assert_eq!(r[0]["path"], "/Movies/Bean.mkv");
    }

    fn set_keys(step: &TxStep) -> (String, Vec<(String, libvork::AttrValue)>) {
        match step {
            TxStep::Set { id, attrs, unset, data, blocks } => {
                assert!(unset.is_empty() && data.is_none() && blocks.is_none());
                (id.clone(), attrs.clone())
            }
            other => panic!("not a set: {other:?}"),
        }
    }

    #[test]
    fn confirm_marks_open_tracks_as_the_persons() {
        let albums = vec![album("half", vec![
            track("h1", "/m/h", Some("musicbrainz:release/3"), Some(1.0), Some(1), true),
            track("h2", "/m/h", Some("musicbrainz:release/3"), Some(0.5), Some(1), false),
            track("h3", "/m/h", Some("musicbrainz:release/3"), Some(0.5), Some(1), false),
        ])];
        let steps = confirm_steps(&albums, &[], "album", "half", "musicbrainz:release/3").unwrap();
        let ids: Vec<String> = steps.iter().map(|s| set_keys(s).0).collect();
        assert_eq!(ids, ["h2", "h3"]);
        for s in &steps {
            assert_eq!(set_keys(s).1, vec![("media.by".to_string(), libvork::AttrValue::Str("person".into())), ("media.match".to_string(), libvork::AttrValue::Float(1.0))]);
        }
    }

    #[test]
    fn confirm_refuses_without_a_match() {
        let albums = vec![album("lost", vec![track("l1", "/m/lost", None, None, Some(1), false)])];
        assert_eq!(confirm_steps(&albums, &[], "album", "lost", "").unwrap_err(), "no match to confirm");
        assert_eq!(confirm_steps(&albums, &[], "album", "nope", "").unwrap_err(), "no such item");
    }

    #[test]
    fn confirm_a_video() {
        let videos = vec![video("Bean", Some(0.61), Some("tmdb:movie/1"))];
        let steps = confirm_steps(&[], &videos, "video", "Bean", "tmdb:movie/1").unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(set_keys(&steps[0]).0, "Bean");
    }

    use crate::tmdb::{Episode, Film, Season, Series};

    struct FakeTmdb;
    impl VideoCatalogue for FakeTmdb {
        fn name(&self) -> &'static str { "tmdb" }
        fn search_films(&self, title: &str, _: Option<i64>) -> Result<Vec<Film>, String> {
            let f = |id, t: &str, y| Film { id, title: t.into(), original_title: t.into(), year: Some(y), overview: String::new(), poster: None, imdb: None };
            Ok(match title { "Bean" => vec![f(2, "Bean: The Movie", 1997), f(1, "Bean", 1997)], _ => vec![] })
        }
        fn film(&self, id: u64) -> Result<Film, String> {
            Ok(Film { id, title: "Bean".into(), original_title: "Bean".into(), year: Some(1997), overview: "Mr. Bean in America".into(), poster: Some("/b.jpg".into()), imdb: Some("tt0118689".into()) })
        }
        fn search_series(&self, name: &str, _: Option<i64>) -> Result<Vec<Series>, String> {
            Ok(match name { "Mr. Bean" | "Bean" => vec![Series { id: 4327, name: "Mr. Bean".into(), original_name: "Mr. Bean".into(), year: Some(1990), poster: None }], _ => vec![] })
        }
        fn series(&self, id: u64) -> Result<Series, String> {
            Ok(match id { 77 => Series { id, name: "The Real Name".into(), original_name: "The Real Name".into(), year: Some(2001), poster: Some("/r.jpg".into()) }, _ => Series { id, name: "Mr. Bean".into(), original_name: "Mr. Bean".into(), year: Some(1990), poster: None } })
        }
        fn season(&self, series: u64, number: u32) -> Result<Option<Season>, String> {
            Ok(((series == 4327 || series == 77) && number == 1).then(|| Season { number: 1, episodes: vec![Episode { number: 3, title: "The Curse of Mr. Bean".into(), overview: String::new() }] }))
        }
        fn image(&self, _: &str) -> Result<Option<Vec<u8>>, String> { Ok(None) }
    }
    fn episode_video() -> Video {
        Video { id: "e".into(), path: "/Series/Mr. Bean/Season 1/S01E03.mkv".into(), what: What::Episode { series: "Mr. Bean".into(), year: None, season: 1, episode: 3, title: None }, by_person: false, source: None, checked: Some(1), matched: None }
    }

    #[test]
    fn video_search_ranks_films() {
        let r = video_search_answer(&video("Bean", None, None), &FakeTmdb, "", "").unwrap();
        let r = r.as_array().unwrap();
        assert_eq!(r[0]["source"], "tmdb:movie/1", "the exact title first");
        assert_eq!(r[0]["title"], "Bean");
        assert!(r[0]["score"].as_f64().unwrap() > r[1]["score"].as_f64().unwrap());
    }

    #[test]
    fn video_search_as_film_for_an_episode_path() {
        let r = video_search_answer(&episode_video(), &FakeTmdb, "Bean", "film").unwrap();
        assert!(r.as_array().unwrap().iter().all(|i| i["source"].as_str().unwrap().starts_with("tmdb:movie/")));
        assert!(!r.as_array().unwrap().is_empty());
        let r = video_search_answer(&episode_video(), &FakeTmdb, "", "").unwrap();
        assert_eq!(r[0]["source"], "tmdb:tv/4327");
    }

    #[test]
    fn video_choice_film() {
        match video_choice(&episode_video(), &FakeTmdb, "tmdb:movie/1").unwrap() {
            VOutcome::Film { film, .. } => assert_eq!(film.imdb.as_deref(), Some("tt0118689")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn video_choice_episode_takes_the_files_numbers() {
        match video_choice(&episode_video(), &FakeTmdb, "tmdb:tv/4327").unwrap() {
            VOutcome::Episode { series, season, episode, .. } => {
                assert_eq!((series.id, season, episode.number), (4327, 1, 3));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn video_choice_series_for_a_film_path_is_refused() {
        assert_eq!(video_choice(&video("Bean", None, None), &FakeTmdb, "tmdb:tv/4327").unwrap_err(), "not an episode");
        assert!(video_choice(&video("Bean", None, None), &FakeTmdb, "musicbrainz:release/x").is_err());
    }

    #[test]
    fn confirm_refuses_a_match_changed_meanwhile() {
        let albums = vec![
            album("a", vec![track("a1", "/m/a", Some("musicbrainz:release/3"), Some(0.5), Some(1), false)]),
            album("mixed", vec![
                track("m1", "/m/m", Some("musicbrainz:release/3"), Some(0.5), Some(1), false),
                track("m2", "/m/m", Some("musicbrainz:release/4"), Some(0.5), Some(1), false),
            ]),
        ];
        assert_eq!(confirm_steps(&albums, &[], "album", "a", "musicbrainz:release/9").unwrap_err(), "changed meanwhile, reload");
        assert_eq!(confirm_steps(&albums, &[], "album", "mixed", "musicbrainz:release/3").unwrap_err(), "changed meanwhile, reload");
        let videos = vec![video("Bean", Some(0.61), Some("tmdb:movie/1"))];
        assert_eq!(confirm_steps(&[], &videos, "video", "Bean", "tmdb:movie/2").unwrap_err(), "changed meanwhile, reload");
    }

    #[test]
    fn video_choice_series_takes_the_chosen_series() {
        let mut v = episode_video();
        v.what = What::Episode { series: "Some Show".into(), year: None, season: 1, episode: 3, title: None };
        match video_choice(&v, &FakeTmdb, "tmdb:tv/77").unwrap() {
            VOutcome::Episode { series, .. } => {
                assert_eq!(series.name, "The Real Name");
                assert_eq!(series.year, Some(2001));
                assert_eq!(series.poster.as_deref(), Some("/r.jpg"));
            }
            other => panic!("{other:?}"),
        }
    }
}
