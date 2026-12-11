//! How well an album fits a catalogue's release: the confidence written
//! as `media.match`.

use crate::album::Album;
use serde::{Deserialize, Serialize};

/// One release in a catalogue: one edition of an album.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Release {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub year: Option<i64>,
    pub tracks: Vec<ReleaseTrack>,
}

/// One track of a release.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseTrack {
    pub recording: String,
    pub title: String,
    pub disc: u32,
    pub number: u32,
    pub secs: Option<u32>,
}

/// A name for comparing: lower case, one kind of dash, no other
/// punctuation, single spaces, no leading "the" nor trailing ", the".
pub fn normalize(s: &str) -> String {
    let lower: String = s.to_lowercase().chars().map(|c| if matches!(c, '\u{2010}'..='\u{2015}' | '\u{2212}') { '-' } else { c }).collect();
    let mut t = lower.trim();
    t = t.strip_suffix(", the").unwrap_or(t);
    t = t.strip_prefix("the ").unwrap_or(t);
    let kept: String = t.chars().filter(|c| c.is_alphanumeric() || c.is_whitespace() || *c == '-').collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether two lengths are the same track's: within 3 s or 2 %.
fn lengths_agree(a: u32, b: u32) -> bool {
    let diff = a.abs_diff(b) as f64;
    diff <= 3f64.max(a.max(b) as f64 * 0.02)
}

/// How well an album fits a release, 0.0–1.0: a fifth for the names,
/// the rest for the tracks' lengths, position by position.
pub fn score(album: &Album, release: &Release) -> f64 {
    let name = (normalize(&album.title) == normalize(&release.title)) as u8 as f64 * 0.5
        + (normalize(&album.artist) == normalize(&release.artist)) as u8 as f64 * 0.5;
    let lengths = if album.tracks.is_empty() || album.tracks.len() != release.tracks.len() {
        0.0
    } else {
        let mut theirs: Vec<&ReleaseTrack> = release.tracks.iter().collect();
        theirs.sort_by_key(|t| (t.disc, t.number));
        let agree = album.tracks.iter().zip(theirs).filter(|(a, b)| matches!((a.secs, b.secs), (Some(x), Some(y)) if lengths_agree(x, y))).count();
        agree as f64 / album.tracks.len() as f64
    };
    0.2 * name + 0.8 * lengths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::album::Track;

    fn ten_track_album() -> Album {
        let tracks = (1..=10)
            .map(|n| Track {
                id: format!("r{n}"),
                path: format!("/A/Album/{n:02}.flac"),
                title: format!("Song {n}"),
                artist: "Artist".into(),
                album_artist: None,
                album: "Album".into(),
                disc: 1,
                number: n,
                secs: Some(180 + n * 10),
                mb_release: None,
                mb_recording: None,
                by_person: false,
                source: None,
                checked: None,
                matched: None,
                extracted: true,
            })
            .collect();
        Album { key: "/A/Album\0album".into(), title: "Album".into(), artist: "Artist".into(), tracks }
    }

    fn release(count: u32, longer: Option<u32>) -> Release {
        Release {
            id: "rel".into(),
            title: "Album".into(),
            artist: "Artist".into(),
            year: Some(1999),
            tracks: (1..=count)
                .map(|n| ReleaseTrack { recording: format!("rec{n}"), title: format!("Song {n}"), disc: 1, number: n, secs: Some(180 + n * 10 + if Some(n) == longer { 30 } else { 0 }) })
                .collect(),
        }
    }

    fn matching_release() -> Release {
        release(10, None)
    }
    fn release_with_one_track_30s_longer() -> Release {
        release(10, Some(4))
    }
    fn eleven_track_deluxe() -> Release {
        release(11, None)
    }

    #[test]
    fn exact_release_scores_one() {
        assert_eq!(score(&ten_track_album(), &matching_release()), 1.0);
    }

    #[test]
    fn one_length_off_in_ten() {
        assert!((score(&ten_track_album(), &release_with_one_track_30s_longer()) - 0.92).abs() < 1e-9);
    }

    #[test]
    fn other_track_count_keeps_only_the_name() {
        assert!((score(&ten_track_album(), &eleven_track_deluxe()) - 0.2).abs() < 1e-9);
    }

    #[test]
    fn names_match_across_punctuation() {
        assert_eq!(normalize("Selected Ambient Works 85–92"), normalize("Selected Ambient Works 85-92"));
        assert_eq!(normalize("The Beatles"), normalize("Beatles, The"));
    }

    #[test]
    fn a_track_without_a_length_does_not_agree() {
        let mut a = ten_track_album();
        a.tracks[0].secs = None;
        assert!((score(&a, &matching_release()) - 0.92).abs() < 1e-9);
    }
}
