//! What a person is asked to look at: matches under `SURE` and albums
//! or videos nothing was found for, the least sure first (ADR-0039).

use crate::album::Album;
use crate::video::{Video, What};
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
pub fn confirm_steps(albums: &[Album], videos: &[Video], kind: &str, key: &str) -> Result<Vec<TxStep>, String> {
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
            a.tracks.iter().filter(|t| !t.by_person && t.source.is_some()).map(|t| t.id.as_str()).collect()
        }
        "video" => {
            let v = videos.iter().find(|v| v.id == key).ok_or("no such item")?;
            if v.by_person || v.source.is_none() { vec![] } else { vec![v.id.as_str()] }
        }
        _ => return Err("no such item".into()),
    };
    if ids.is_empty() {
        return Err("no match to confirm".into());
    }
    Ok(ids.into_iter().map(mark).collect())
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
        Album { key: key.into(), title: key.into(), artist: "A".into(), tracks }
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
        let steps = confirm_steps(&albums, &[], "album", "half").unwrap();
        let ids: Vec<String> = steps.iter().map(|s| set_keys(s).0).collect();
        assert_eq!(ids, ["h2", "h3"]);
        for s in &steps {
            assert_eq!(set_keys(s).1, vec![("media.by".to_string(), libvork::AttrValue::Str("person".into())), ("media.match".to_string(), libvork::AttrValue::Float(1.0))]);
        }
    }

    #[test]
    fn confirm_refuses_without_a_match() {
        let albums = vec![album("lost", vec![track("l1", "/m/lost", None, None, Some(1), false)])];
        assert_eq!(confirm_steps(&albums, &[], "album", "lost").unwrap_err(), "no match to confirm");
        assert_eq!(confirm_steps(&albums, &[], "album", "nope").unwrap_err(), "no such item");
    }

    #[test]
    fn confirm_a_video() {
        let videos = vec![video("Bean", Some(0.61), Some("tmdb:movie/1"))];
        let steps = confirm_steps(&[], &videos, "video", "Bean").unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(set_keys(&steps[0]).0, "Bean");
    }
}
