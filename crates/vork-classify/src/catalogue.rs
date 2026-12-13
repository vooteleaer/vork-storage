//! The catalogues asked: MusicBrainz for releases, the Cover Art Archive
//! for their covers. No other service.

use crate::score::{Release, ReleaseTrack};
use serde_json::Value;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Where releases are looked for.
pub trait Catalogue {
    /// Its name in settings and in what it writes (`<name>:release/<id>`).
    fn name(&self) -> &'static str;
    /// Releases that may be this album: ids, best first.
    fn search(&self, artist: &str, title: &str, tracks: Option<usize>) -> Result<Vec<String>, String>;
    /// One release with its tracks.
    fn release(&self, id: &str) -> Result<Release, String>;
    /// A release's front cover; None when it has none.
    fn cover(&self, id: &str) -> Result<Option<Vec<u8>>, String>;
}

/// The scrapers this build has: (name in settings, what people see).
pub const SCRAPERS: &[(&str, &str)] = &[("musicbrainz", "MusicBrainz (music)"), ("tmdb", "TMDB (films and series)")];

/// A scraper by its name in settings; None for one this build hasn't.
pub fn scraper(name: &str, user_agent: &str) -> Option<std::sync::Arc<dyn Catalogue + Send + Sync>> {
    match name {
        "musicbrainz" => Some(std::sync::Arc::new(MusicBrainz::new(user_agent))),
        _ => None,
    }
}

const MUSICBRAINZ: &str = "https://musicbrainz.org/ws/2";
const COVER_ART: &str = "https://coverartarchive.org";
/// MusicBrainz asks for at most one request a second.
const SPACING: Duration = Duration::from_secs(1);
/// The largest cover taken.
const MAX_COVER: u64 = 8 << 20;

/// MusicBrainz and the Cover Art Archive.
pub struct MusicBrainz {
    agent: ureq::Agent,
    last: Mutex<Option<Instant>>,
}

impl MusicBrainz {
    pub fn new(user_agent: &str) -> Self {
        let agent = ureq::AgentBuilder::new().user_agent(user_agent).timeout(Duration::from_secs(30)).build();
        MusicBrainz { agent, last: Mutex::new(None) }
    }

    /// A MusicBrainz answer, a second after the last request; tried again
    /// a few times while MusicBrainz says it's busy.
    fn get(&self, url: &str) -> Result<String, String> {
        retrying(BUSY_WAIT, || {
            {
                let mut last = self.last.lock().unwrap();
                if let Some(at) = *last {
                    let wait = SPACING.saturating_sub(at.elapsed());
                    if !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
                }
                *last = Some(Instant::now());
            }
            match self.agent.get(url).call() {
                Ok(r) => r.into_string().map_err(|e| (None, format!("MusicBrainz: {e}"))),
                Err(ureq::Error::Status(code, _)) => Err((Some(code), format!("MusicBrainz answered {code}"))),
                Err(e) => Err((None, format!("MusicBrainz: {e}"))),
            }
        })
    }
}

/// The first wait after a busy answer; doubled each time.
pub(crate) const BUSY_WAIT: Duration = Duration::from_secs(2);
/// Tries after the first while busy (2 + 4 + … + 32 s: MusicBrainz's
/// global limiter refuses everyone for seconds at a time).
const BUSY_TRIES: u32 = 5;

/// A refusal for being busy, not a failure: worth waiting out.
pub fn busy(e: &str) -> bool {
    e.ends_with("answered 503") || e.ends_with("answered 429")
}

/// `f` until it isn't refused as busy (503) or rate-limited (429), at most
/// [`BUSY_TRIES`] more times, waiting `wait`, then twice that, and so on.
pub(crate) fn retrying<T>(wait: Duration, mut f: impl FnMut() -> Result<T, (Option<u16>, String)>) -> Result<T, String> {
    let mut tries = 0;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err((Some(503 | 429), e)) if tries < BUSY_TRIES => {
                std::thread::sleep(wait * 2u32.pow(tries));
                tries += 1;
                let _ = e;
            }
            Err((_, e)) => return Err(e),
        }
    }
}

/// A value inside a Lucene phrase.
fn phrase(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

pub(crate) fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl Catalogue for MusicBrainz {
    fn name(&self) -> &'static str {
        "musicbrainz"
    }
    fn search(&self, artist: &str, title: &str, tracks: Option<usize>) -> Result<Vec<String>, String> {
        let mut q = format!("release:\"{}\"", phrase(title));
        if !artist.is_empty() {
            q += &format!(" AND artist:\"{}\"", phrase(artist));
        }
        if let Some(n) = tracks {
            q += &format!(" AND tracks:{n}");
        }
        parse_search(&self.get(&format!("{MUSICBRAINZ}/release?query={}&fmt=json&limit=10", encode(&q)))?)
    }

    fn release(&self, id: &str) -> Result<Release, String> {
        parse_release(&self.get(&format!("{MUSICBRAINZ}/release/{}?inc=recordings+artist-credits&fmt=json", encode(id)))?)
    }

    fn cover(&self, id: &str) -> Result<Option<Vec<u8>>, String> {
        match self.agent.get(&format!("{COVER_ART}/release/{}/front-500", encode(id))).call() {
            Ok(r) => {
                let mut data = Vec::new();
                r.into_reader().take(MAX_COVER).read_to_end(&mut data).map_err(|e| format!("Cover Art Archive: {e}"))?;
                Ok(Some(data))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(code, _)) => Err(format!("Cover Art Archive answered {code}")),
            Err(e) => Err(format!("Cover Art Archive: {e}")),
        }
    }
}

fn answer(json: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("MusicBrainz's answer: {e}"))?;
    match v.get("error").and_then(Value::as_str) {
        Some(e) => Err(format!("MusicBrainz: {e}")),
        None => Ok(v),
    }
}

/// A search's release ids, best first.
pub fn parse_search(json: &str) -> Result<Vec<String>, String> {
    let v = answer(json)?;
    let list = v.get("releases").and_then(Value::as_array).ok_or("MusicBrainz's answer lists no releases")?;
    Ok(list.iter().filter_map(|r| r.get("id")?.as_str().map(str::to_string)).collect())
}

/// An artist credit as one name: "A feat. B".
fn credit(v: &Value) -> String {
    v.get("artist-credit")
        .and_then(Value::as_array)
        .map(|c| c.iter().map(|a| format!("{}{}", a.get("name").and_then(Value::as_str).unwrap_or_default(), a.get("joinphrase").and_then(Value::as_str).unwrap_or_default())).collect())
        .unwrap_or_default()
}

/// A release lookup with its recordings.
pub fn parse_release(json: &str) -> Result<Release, String> {
    let v = answer(json)?;
    let id = v.get("id").and_then(Value::as_str).ok_or("MusicBrainz's release has no id")?.to_string();
    let mut tracks = Vec::new();
    for (i, m) in v.get("media").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let disc = m.get("position").and_then(Value::as_u64).unwrap_or(i as u64 + 1) as u32;
        for (j, t) in m.get("tracks").and_then(Value::as_array).into_iter().flatten().enumerate() {
            let length = t.get("length").and_then(Value::as_u64).or_else(|| t.get("recording")?.get("length")?.as_u64());
            tracks.push(ReleaseTrack {
                recording: t.get("recording").and_then(|r| r.get("id")).and_then(Value::as_str).unwrap_or_default().to_string(),
                title: t.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
                disc,
                number: t.get("position").and_then(Value::as_u64).unwrap_or(j as u64 + 1) as u32,
                secs: length.map(|ms| ((ms + 500) / 1000) as u32),
            });
        }
    }
    Ok(Release {
        id,
        title: v.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
        artist: credit(&v),
        year: v.get("date").and_then(Value::as_str).and_then(|d| d.get(..4)?.parse().ok()),
        tracks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::score::normalize;

    #[test]
    fn release_from_musicbrainz_json() {
        let r = parse_release(include_str!("../tests/fixtures/mb-release.json")).unwrap();
        assert_eq!(normalize(&r.artist), "aphex twin");
        assert_eq!(r.year, Some(2013));
        assert_eq!(r.tracks.len(), 13);
        assert!(r.tracks.iter().all(|t| t.secs.is_some() && t.recording.len() == 36));
        assert_eq!((r.tracks[0].disc, r.tracks[0].number, r.tracks[0].secs), (1, 1, Some(291)));
    }

    #[test]
    fn search_lists_ids() {
        let ids = parse_search(include_str!("../tests/fixtures/mb-search.json")).unwrap();
        assert_eq!(ids.len(), 10);
        assert_eq!(ids[0], "1e0f2bf5-25b3-4c77-924b-fe5728f88161");
    }

    #[test]
    fn busy_is_tried_again_and_missing_is_not() {
        let mut calls = 0;
        let r = retrying(Duration::ZERO, || {
            calls += 1;
            if calls < 3 { Err((Some(503), "busy".into())) } else { Ok(7) }
        });
        assert_eq!((r, calls), (Ok(7), 3));
        let mut calls = 0;
        let r: Result<u8, String> = retrying(Duration::ZERO, || {
            calls += 1;
            Err((Some(404), "gone".into()))
        });
        assert_eq!((r.is_err(), calls), (true, 1));
        let mut calls = 0;
        let r: Result<u8, String> = retrying(Duration::ZERO, || {
            calls += 1;
            Err((Some(503), "busy".into()))
        });
        assert_eq!((r.is_err(), calls), (true, 6));
        assert!(busy("MusicBrainz answered 503") && busy("MusicBrainz answered 429") && !busy("MusicBrainz: connection refused"));
    }

    #[test]
    fn a_busy_answer_is_an_error() {
        assert!(parse_search(r#"{"error": "The MusicBrainz web server is currently busy."}"#).is_err());
    }

    #[test]
    fn scrapers_are_found_by_name() {
        assert_eq!(scraper("musicbrainz", "test").map(|c| c.name()), Some("musicbrainz"));
        assert!(scraper("discogs", "test").is_none());
        // Every scraper is music's or films' and series'.
        assert!(SCRAPERS.iter().all(|(n, _)| scraper(n, "test").is_some() || *n == "tmdb"));
        assert!(SCRAPERS.iter().any(|(n, _)| *n == "tmdb"));
    }
}

const WIKIDATA: &str = "https://www.wikidata.org/wiki/Special:EntityData";
/// An artist's photo is asked for this wide.
const PHOTO_WIDTH: u32 = 600;

impl MusicBrainz {
    /// Bytes from another service (Wikidata, Commons): no MusicBrainz spacing.
    fn fetch(&self, url: &str, what: &str) -> Result<Option<Vec<u8>>, String> {
        retrying(BUSY_WAIT, || match self.agent.get(url).call() {
            Ok(r) => {
                let mut data = Vec::new();
                r.into_reader().take(MAX_COVER).read_to_end(&mut data).map_err(|e| (None, format!("{what}: {e}")))?;
                Ok(Some(data))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(code, _)) => Err((Some(code), format!("{what} answered {code}"))),
            Err(e) => Err((None, format!("{what}: {e}"))),
        })
    }
}

impl crate::artist::Photos for MusicBrainz {
    fn release_artist(&self, release: &str) -> Result<Option<String>, String> {
        Ok(crate::artist::parse_release_artist(&self.get(&format!("{MUSICBRAINZ}/release/{}?inc=artist-credits&fmt=json", encode(release)))?))
    }

    fn photo(&self, artist: &str) -> Result<Option<Vec<u8>>, String> {
        let Some(item) = crate::artist::parse_wikidata(&self.get(&format!("{MUSICBRAINZ}/artist/{}?inc=url-rels&fmt=json", encode(artist)))?) else { return Ok(None) };
        let Some(json) = self.fetch(&format!("{WIKIDATA}/{item}.json"), "Wikidata")? else { return Ok(None) };
        let Some(file) = crate::artist::parse_image(&String::from_utf8_lossy(&json), &item) else { return Ok(None) };
        self.fetch(&crate::artist::commons_url(&file, PHOTO_WIDTH), "Wikimedia Commons")
    }
}
