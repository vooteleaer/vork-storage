//! Tracks and albums as records show them.

use libvork::{AttrValue, RecordView};

/// One track as its record says.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub id: String,
    /// The file's path in the library.
    pub path: String,
    pub title: String,
    pub artist: String,
    /// The album's artist when the tags name one (a compilation's).
    pub album_artist: Option<String>,
    pub album: String,
    pub disc: u32,
    pub number: u32,
    /// Its length; None until vork-extractd has read it.
    pub secs: Option<u32>,
    pub mb_release: Option<String>,
    pub mb_recording: Option<String>,
    /// A person chose its match: left alone.
    pub by_person: bool,
    /// What it was matched with, if anything (`media.source`).
    pub source: Option<String>,
    /// When it was last matched (`media.checked`, ms since 1970).
    pub checked: Option<i64>,
}

/// One album: tracks sorted by disc, number and path.
#[derive(Debug, Clone, PartialEq)]
pub struct Album {
    /// Stable over runs: the album's folder (the parent of disc folders),
    /// `\0`, its normalized title.
    pub key: String,
    pub title: String,
    pub artist: String,
    pub tracks: Vec<Track>,
}

pub(crate) fn text<'a>(r: &'a RecordView, key: &str) -> Option<&'a str> {
    r.attrs.iter().find(|(k, _)| k == key).and_then(|(_, v)| match v {
        AttrValue::Str(s) if !s.trim().is_empty() => Some(s.as_str()),
        _ => None,
    })
}

pub(crate) fn int(r: &RecordView, key: &str) -> Option<i64> {
    r.attrs.iter().find(|(k, _)| k == key).and_then(|(_, v)| match v {
        AttrValue::Int(n) => Some(*n),
        AttrValue::Float(f) => Some(f.round() as i64),
        _ => None,
    })
}

/// A record as a track; None when its tags name no album.
pub fn track(r: &RecordView) -> Option<Track> {
    let album = text(r, "audio.album")?.trim().to_string();
    let path = text(r, "path").unwrap_or_default().to_string();
    let file = path.rsplit('/').next().unwrap_or_default();
    let title = text(r, "audio.title").map(str::to_string).unwrap_or_else(|| file.rsplit_once('.').map_or(file, |(n, _)| n).to_string());
    let positive = |k| int(r, k).filter(|n| *n > 0).map(|n| n as u32);
    Some(Track {
        id: r.id.clone(),
        title,
        artist: text(r, "audio.artist").unwrap_or_default().to_string(),
        album_artist: text(r, "audio.albumartist").map(str::to_string),
        album,
        disc: positive("audio.disc").unwrap_or(1),
        number: positive("audio.track").unwrap_or(1),
        secs: positive("duration"),
        mb_release: text(r, "audio.mb.release").map(str::to_string),
        mb_recording: text(r, "audio.mb.recording").map(str::to_string),
        by_person: text(r, "media.by") == Some("person"),
        source: text(r, "media.source").map(str::to_string),
        checked: int(r, "media.checked"),
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn rec(id: &str, attrs: &[(&str, AttrValue)]) -> RecordView {
        RecordView { id: id.into(), attrs: attrs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(), blocks: vec!["c".into()] }
    }
    pub(crate) fn s(v: &str) -> AttrValue {
        AttrValue::Str(v.into())
    }
    pub(crate) fn i(v: i64) -> AttrValue {
        AttrValue::Int(v)
    }

    #[test]
    fn a_record_becomes_a_track() {
        let r = rec("id1", &[("path", s("/Aphex Twin/SAW 85-92/01 Xtal.flac")), ("audio.album", s("Selected Ambient Works 85-92")),
            ("audio.artist", s("Aphex Twin")), ("audio.track", i(1)), ("duration", i(293)), ("audio.mb.release", s("abc"))]);
        let t = track(&r).unwrap();
        assert_eq!((t.number, t.disc, t.secs, t.mb_release.as_deref()), (1, 1, Some(293), Some("abc")));
        assert!(track(&rec("id2", &[("path", s("/x.flac"))])).is_none());
    }
}
