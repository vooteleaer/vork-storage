//! Films and episodes as records show them (ADR-0039, TMDB addendum).

use crate::album::{int, text};
use libvork::{AttrValue, RecordView};

/// What a video's path says it is.
#[derive(Debug, Clone, PartialEq)]
pub enum What {
    Film { title: String, year: Option<i64> },
    Episode { series: String, year: Option<i64>, season: u32, episode: u32, title: Option<String> },
}

/// One video as its record says.
#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    pub id: String,
    pub path: String,
    pub what: What,
    /// A person chose its match: left alone.
    pub by_person: bool,
    pub source: Option<String>,
    pub checked: Option<i64>,
    pub matched: Option<f64>,
}

/// Folders that hold series or films, not one of them.
const ROOTS: &[&str] = &["series", "tv", "tv shows", "shows", "movies", "films", "movie", "film", "videos"];

/// Words that start a release's quality tags: what follows isn't a name.
const TAGS: &[&str] = &["webdl", "web-dl", "webrip", "web", "bluray", "blu-ray", "brrip", "bdrip", "hdtv", "dvdrip", "remux", "x264", "x265", "h264", "h265", "hevc", "h.264", "h.265", "proper", "repack", "4k"];

fn is_tag(word: &str) -> bool {
    let w = word.trim_matches(|c: char| "[]()".contains(c)).to_lowercase();
    let resolution = w.len() >= 4 && w.ends_with('p') && w[..w.len() - 1].chars().all(|c| c.is_ascii_digit());
    resolution || TAGS.iter().any(|t| w == *t || w.starts_with(&format!("{t}-")) || (t.len() > 3 && w.starts_with(t)))
}

/// A name as words: dots and underscores are spaces when it has none.
fn words(s: &str) -> Vec<String> {
    let spaced = if s.contains(' ') { s.to_string() } else { s.replace(['.', '_'], " ") };
    spaced.split_whitespace().map(str::to_string).collect()
}

/// A name without the quality tags after it, and without dashes at its ends.
fn clean(s: &str) -> String {
    let w = words(s);
    let end = w.iter().position(|x| is_tag(x)).unwrap_or(w.len());
    w[..end].join(" ").trim_matches(|c: char| c == '-' || c.is_whitespace()).to_string()
}

fn year_of(s: &str) -> Option<i64> {
    let d = s.trim_matches(|c: char| "[]()".contains(c));
    (d.len() == 4).then(|| d.parse::<i64>().ok()).flatten().filter(|y| (1880..=2100).contains(y))
}

/// A name and the year after it: `Name (2024)`, `Name.2024`.
fn name_and_year(s: &str) -> (String, Option<i64>) {
    let c = clean(s);
    let w: Vec<&str> = c.split(' ').collect();
    match w.iter().rposition(|x| year_of(x).is_some()) {
        Some(i) if i > 0 => (w[..i].join(" ").trim_end_matches(|c: char| c == '-' || c.is_whitespace()).to_string(), year_of(w[i])),
        _ => (c, None),
    }
}

fn is_season_folder(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    n == "specials" || n.strip_prefix("season").map(str::trim).is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
}

/// `SnnEnn` in a name: (where it starts, where it ends, season, episode).
fn episode_mark(s: &str) -> Option<(usize, usize, u32, u32)> {
    let b = s.as_bytes();
    for i in 0..b.len() {
        if !(b[i] == b'S' || b[i] == b's') || (i > 0 && b[i - 1].is_ascii_alphanumeric()) {
            continue;
        }
        let mut j = i + 1;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j == i + 1 || j - i > 3 || j >= b.len() || !(b[j] == b'E' || b[j] == b'e') {
            continue;
        }
        let mut k = j + 1;
        while k < b.len() && b[k].is_ascii_digit() {
            k += 1;
        }
        if k == j + 1 || k - j > 4 {
            continue;
        }
        return Some((i, k, s[i + 1..j].parse().ok()?, s[j + 1..k].parse().ok()?));
    }
    None
}

/// What a path names; None for what isn't a film or an episode.
pub fn parse(path: &str) -> Option<What> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let (file, folders) = parts.split_last()?;
    let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
    if ext.eq_ignore_ascii_case("m4b") {
        return None;
    }
    let is_root = |f: &str| ROOTS.contains(&f.to_lowercase().as_str());
    if let Some((start, end, season, episode)) = episode_mark(stem) {
        let prefix = clean(&stem[..start]);
        let title = clean(&stem[end..]);
        // The series' own folder: under a known root, or above season folders.
        let mut i = folders.len();
        while i > 0 && is_season_folder(folders[i - 1]) {
            i -= 1;
        }
        let under_root = i >= 2 && is_root(folders[i - 2]);
        let folder = (i > 0 && (under_root || i < folders.len()) && !is_root(folders[i - 1])).then(|| folders[i - 1]);
        let (series, year) = match folder {
            Some(f) => name_and_year(f),
            None if !prefix.is_empty() => name_and_year(&prefix),
            None => name_and_year(folders.last()?),
        };
        return Some(What::Episode { series, year, season, episode, title: (!title.is_empty()).then_some(title) });
    }
    let named_by = match folders.last() {
        Some(f) if !is_root(f) => *f,
        _ => stem,
    };
    let (title, year) = name_and_year(named_by);
    (!title.is_empty()).then_some(What::Film { title, year })
}

/// A record as a video; None for other records, home videos and audiobooks.
pub fn video(r: &RecordView) -> Option<Video> {
    let is_video = |k| text(r, k).is_some_and(|t| t.starts_with("video/"));
    if !(is_video("type") || is_video("mime")) || text(r, "media.kind") == Some("personal") {
        return None;
    }
    let path = text(r, "path")?.to_string();
    Some(Video {
        id: r.id.clone(),
        what: parse(&path)?,
        path,
        by_person: text(r, "media.by") == Some("person"),
        source: text(r, "media.source").map(str::to_string),
        checked: int(r, "media.checked"),
        matched: r.attrs.iter().find(|(k, _)| k == "media.match").and_then(|(_, v)| match v {
            AttrValue::Float(f) => Some(*f),
            AttrValue::Int(n) => Some(*n as f64),
            _ => None,
        }),
    })
}

/// The videos among records.
pub fn videos(records: &[RecordView]) -> Vec<Video> {
    records.iter().filter_map(video).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn film(t: &str, y: Option<i64>) -> Option<What> {
        Some(What::Film { title: t.into(), year: y })
    }
    fn ep(s: &str, y: Option<i64>, season: u32, episode: u32, t: Option<&str>) -> Option<What> {
        Some(What::Episode { series: s.into(), year: y, season, episode, title: t.map(str::to_string) })
    }

    #[test]
    fn a_film_in_its_own_folder() {
        assert_eq!(parse("/Movies/Slingshot (2024)/Slingshot (2024) WEBDL-2160p.mkv"), film("Slingshot", Some(2024)));
    }

    #[test]
    fn a_loose_film_file() {
        assert_eq!(parse("/Movies/Heat.1995.1080p.BluRay.x264.mkv"), film("Heat", Some(1995)));
    }

    #[test]
    fn an_episode_with_its_title() {
        assert_eq!(
            parse("/Series/Mr. Bean/Season 1/Mr. Bean - S01E03 - The Curse of Mr. Bean WEBDL-1080p.mkv"),
            ep("Mr. Bean", None, 1, 3, Some("The Curse of Mr. Bean"))
        );
    }

    #[test]
    fn a_special_in_its_folder() {
        assert_eq!(
            parse("/Series/Mr. Bean/Specials/Mr. Bean - S00E15 - Happy Birthday Mr. Bean WEBRip-1080p.mp4"),
            ep("Mr. Bean", None, 0, 15, Some("Happy Birthday Mr. Bean"))
        );
    }

    #[test]
    fn an_episode_without_a_title_and_a_series_year() {
        assert_eq!(parse("/TV/Show (2010)/Season 02/S02E05.mkv"), ep("Show", Some(2010), 2, 5, None));
    }

    #[test]
    fn an_episode_named_only_by_its_file() {
        assert_eq!(parse("/Downloads/Some.Show.S01E02.720p.HDTV.x264.mkv"), ep("Some Show", None, 1, 2, None));
    }

    #[test]
    fn an_audiobook_is_no_video() {
        assert_eq!(parse("/Books/Richard Ayoade/The Grip of Film/Richard Ayoade - The Grip of Film.m4b"), None);
    }

    fn rec(id: &str, attrs: &[(&str, AttrValue)]) -> RecordView {
        RecordView { id: id.into(), attrs: attrs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(), blocks: vec![] }
    }

    #[test]
    fn home_videos_and_music_are_left_out() {
        let s = |v: &str| AttrValue::Str(v.into());
        let records = vec![
            rec("a", &[("type", s("video/x-matroska")), ("path", s("/Movies/Slingshot (2024)/Slingshot (2024).mkv"))]),
            rec("b", &[("type", s("video/mp4")), ("media.kind", s("personal")), ("path", s("/2020/12/VID_20201216.mp4"))]),
            rec("c", &[("type", s("audio/mpeg")), ("path", s("/Music/A/01.mp3"))]),
            rec("d", &[("mime", s("video/mp4")), ("path", s("/Series/X/Season 1/X - S01E01.mp4")), ("media.by", s("person")), ("media.match", AttrValue::Float(1.0))]),
        ];
        let v = videos(&records);
        assert_eq!(v.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(), ["a", "d"]);
        assert!(v[1].by_person);
        assert_eq!(v[1].matched, Some(1.0));
    }
}
