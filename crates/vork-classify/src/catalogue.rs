//! The catalogues asked: MusicBrainz for releases, the Cover Art Archive
//! for their covers. No other service.

use crate::score::{Release, ReleaseTrack};
use serde_json::Value;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Where releases are looked for.
pub trait Catalogue {
    /// Releases that may be this album: ids, best first.
    fn search(&self, artist: &str, title: &str, tracks: Option<usize>) -> Result<Vec<String>, String>;
    /// One release with its tracks.
    fn release(&self, id: &str) -> Result<Release, String>;
    /// A release's front cover; None when it has none.
    fn cover(&self, id: &str) -> Result<Option<Vec<u8>>, String>;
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

    /// A MusicBrainz answer, a second after the last request.
    fn get(&self, url: &str) -> Result<String, String> {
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
            Ok(r) => r.into_string().map_err(|e| format!("MusicBrainz: {e}")),
            Err(ureq::Error::Status(code, _)) => Err(format!("MusicBrainz answered {code}")),
            Err(e) => Err(format!("MusicBrainz: {e}")),
        }
    }
}

/// A value inside a Lucene phrase.
fn phrase(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl Catalogue for MusicBrainz {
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
    fn a_busy_answer_is_an_error() {
        assert!(parse_search(r#"{"error": "The MusicBrainz web server is currently busy."}"#).is_err());
    }
}
