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
    if let Some(parts) = &album.whole {
        return 0.2 * name + 0.8 * whole_lengths(album, parts, release);
    }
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

/// How a whole album in one file fits a release: its cue sheet's tracks
/// position by position; without one, its length against the release's
/// (and the titles its name lists, if it lists them).
fn whole_lengths(album: &Album, parts: &[crate::album::Part], release: &Release) -> f64 {
    let mut theirs: Vec<&ReleaseTrack> = release.tracks.iter().collect();
    theirs.sort_by_key(|t| (t.disc, t.number));
    if !parts.is_empty() && parts.iter().all(|p| p.secs.is_some()) {
        if parts.len() != theirs.len() {
            return 0.0;
        }
        let agree = parts.iter().zip(&theirs).filter(|(p, t)| matches!((p.secs, t.secs), (Some(x), Some(y)) if lengths_agree(x, y))).count();
        return agree as f64 / parts.len() as f64;
    }
    let total: Option<u32> = theirs.iter().map(|t| t.secs).sum();
    match (album.tracks.first().and_then(|t| t.secs), total) {
        (Some(ours), Some(all)) if lengths_agree(ours, all) => {
            let titled: Vec<String> = parts.iter().filter_map(|p| p.title.as_deref()).map(normalize).collect();
            if titled.is_empty() {
                0.75
            } else {
                let hits = theirs.iter().filter(|t| titled.contains(&normalize(&t.title))).count();
                0.5 + 0.5 * hits as f64 / theirs.len().max(titled.len()) as f64
            }
        }
        _ => 0.0,
    }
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
        Album { key: "/A/Album\0album".into(), title: "Album".into(), artist: "Artist".into(), tracks, whole: None }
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

    fn whole(parts: Vec<crate::album::Part>, total: u32) -> Album {
        let mut a = ten_track_album();
        a.tracks.truncate(1);
        a.tracks[0].secs = Some(total);
        a.whole = Some(parts);
        a
    }

    #[test]
    fn whole_album_scored_by_its_cue_parts() {
        let r = release(3, None);
        let parts = r.tracks.iter().map(|t| crate::album::Part { title: Some(t.title.clone()), secs: t.secs }).collect();
        assert!((score(&whole(parts, 630), &r) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn whole_album_without_cue_by_its_length_and_titles() {
        let r = release(3, None); // 190 + 200 + 210 = 600 s
        let titled = |t: &[&str]| t.iter().map(|t| crate::album::Part { title: Some(t.to_string()), secs: None }).collect::<Vec<_>>();
        assert!((score(&whole(titled(&["Song 1", "Song 2", "Song 3"]), 601), &r) - 1.0).abs() < 1e-9, "length and titles agree");
        assert!((score(&whole(vec![], 601), &r) - 0.8).abs() < 1e-9, "length alone: unsure");
        assert!((score(&whole(titled(&["Song 1", "Other", "Song 3"]), 601), &r) - (0.2 + 0.8 * (0.5 + 0.5 * 2.0 / 3.0))).abs() < 1e-9);
        assert!((score(&whole(vec![], 900), &r) - 0.2).abs() < 1e-9, "another length: names only");
    }
}
