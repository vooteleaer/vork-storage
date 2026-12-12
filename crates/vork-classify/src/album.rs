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
    /// How sure its match is (`media.match`).
    pub matched: Option<f64>,
    /// vork-extractd has read the file (its `extracted` marker is set).
    pub extracted: bool,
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
    /// A whole album in its one file: its tracks as a cue sheet or the
    /// file's name says them (matched as these, written to the file).
    pub whole: Option<Vec<Part>>,
}

/// One track of a whole album in one file.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub title: Option<String>,
    pub secs: Option<u32>,
}

/// Albums that are one file found as whole albums: by a cue sheet beside
/// the file (`cue.tracks`, from vork-extractd), or by the file's name
/// listing several tracks (`… - 01 - A + B + C.flac`) or its length (20
/// minutes or more). Their title and artist then come from the sheet, or
/// else from the folders (`Artist/Title (1999)/`), not the file's tags.
pub fn find_wholes(albums: &mut [Album], cues: &[RecordView]) {
    let stem = |f: &str| f.rsplit_once('.').map_or(f, |(s, _)| s).to_lowercase();
    for a in albums.iter_mut().filter(|a| a.tracks.len() == 1) {
        let t = &a.tracks[0];
        let Some((folder, file)) = t.path.rsplit_once('/') else { continue };
        // Sheets in its folder, with their tracks; one whose tracks start past the file's end isn't its.
        let here: Vec<(&RecordView, Vec<(String, u64)>)> = cues
            .iter()
            .filter(|c| text(c, "path").and_then(|p| p.rsplit_once('/')).is_some_and(|(f, _)| f == folder))
            .map(|c| (c, sheet_tracks(c)))
            .filter(|(_, st)| st.len() >= 2 && t.secs.is_none_or(|s| st.last().is_some_and(|(_, at)| *at < s as u64 * 1000)))
            .collect();
        let own_name = |c: &RecordView| text(c, "path").and_then(|p| p.rsplit('/').next()).map(stem).unwrap_or_default();
        // The sheet naming this file (or named as it), the folder's only one,
        // or the one whose name is most like the file's (files renamed since).
        let sheet = here
            .iter()
            .find(|(c, _)| text(c, "cue.file").is_some_and(|f| stem(f) == stem(file)) || own_name(c) == stem(file))
            .or(if here.len() == 1 { here.first() } else { None })
            .or_else(|| {
                here.iter()
                    .map(|h| (crate::vmatch::likeness(&own_name(h.0), &stem(file)), h))
                    .filter(|(l, _)| *l > 0.0)
                    .max_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(_, h)| h)
            });
        if let Some((c, starts)) = sheet {
            if starts.len() >= 2 {
                let end = t.secs.map(|s| s as u64 * 1000);
                let parts = starts
                    .iter()
                    .enumerate()
                    .map(|(i, (title, start))| {
                        let next = starts.get(i + 1).map(|(_, s)| *s).or(end);
                        Part { title: Some(title.clone()).filter(|t| !t.trim().is_empty()), secs: next.filter(|n| n > start).map(|n| ((n - start + 500) / 1000) as u32) }
                    })
                    .collect();
                let (title, artist) = (text(c, "cue.title").map(str::to_string), text(c, "cue.performer").map(str::to_string));
                a.whole = Some(parts);
                a.title = title.unwrap_or_else(|| folder_title(folder));
                if let Some(p) = artist {
                    a.artist = p;
                }
                continue;
            }
        }
        let listed = listed_parts(file);
        if listed.len() >= 2 || t.secs.is_some_and(|s| s >= 20 * 60) {
            a.whole = Some(listed.into_iter().map(|title| Part { title: Some(title), secs: None }).collect());
            a.title = folder_title(folder);
            if let Some(artist) = folder.rsplit_once('/').and_then(|(parent, _)| parent.rsplit('/').next()).filter(|n| !n.is_empty()) {
                a.artist = artist.to_string();
            }
        }
    }
}

/// A cue sheet's tracks: (title, start in ms).
fn sheet_tracks(c: &RecordView) -> Vec<(String, u64)> {
    text(c, "cue.tracks")
        .and_then(|j| serde_json::from_str::<Vec<serde_json::Value>>(j).ok())
        .unwrap_or_default()
        .iter()
        .map(|v| (v["title"].as_str().unwrap_or_default().to_string(), v["start"].as_u64().unwrap_or_default()))
        .collect()
}

/// An album folder's name without its year: `Title (1999)` → `Title`.
fn folder_title(folder: &str) -> String {
    let name = folder.rsplit('/').next().unwrap_or_default().trim();
    let bare = name.strip_suffix(')').and_then(|n| n.rsplit_once(" (")).or_else(|| name.strip_suffix(']').and_then(|n| n.rsplit_once(" [")));
    match bare {
        Some((title, year)) if year.len() == 4 && year.chars().all(|c| c.is_ascii_digit()) => title.trim().to_string(),
        _ => name.to_string(),
    }
}

/// The tracks a file's name lists: `… - 01 - A + B + C.flac` → A, B, C.
fn listed_parts(file: &str) -> Vec<String> {
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    let pieces: Vec<&str> = stem.split(" - ").collect();
    let Some(at) = pieces.iter().rposition(|p| !p.is_empty() && p.len() <= 3 && p.chars().all(|c| c.is_ascii_digit())) else { return vec![] };
    let rest = pieces[at + 1..].join(" - ");
    let titles: Vec<String> = rest.split(" + ").map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    if titles.len() >= 2 { titles } else { vec![] }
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
        disc: positive("audio.disc").or_else(|| disc_of_folder(&path)).unwrap_or(1),
        number: positive("audio.track").unwrap_or(1),
        secs: positive("duration"),
        mb_release: text(r, "audio.mb.release").map(str::to_string),
        mb_recording: text(r, "audio.mb.recording").map(str::to_string),
        by_person: text(r, "media.by") == Some("person"),
        source: text(r, "media.source").map(str::to_string),
        checked: int(r, "media.checked"),
        extracted: text(r, "extracted").is_some(),
        matched: r.attrs.iter().find(|(k, _)| k == "media.match").and_then(|(_, v)| match v {
            AttrValue::Float(f) => Some(*f),
            AttrValue::Int(n) => Some(*n as f64),
            _ => None,
        }),
        path,
    })
}

/// A name folded for comparing: lower case, letters and digits only.
pub(crate) fn fold(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// A disc's own folder: `CD1`, `Disc 2`, `disk3`.
fn is_disc_folder(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    ["cd", "disc", "disk"].iter().any(|p| n.strip_prefix(p).map(str::trim_start).is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit())))
}

/// The disc a track's folder names (`CD2` → 2), when it is a disc's.
fn disc_of_folder(path: &str) -> Option<u32> {
    let folder = path.rsplit_once('/')?.0.rsplit('/').next()?;
    if !is_disc_folder(folder) {
        return None;
    }
    folder.trim_start_matches(|c: char| !c.is_ascii_digit()).parse().ok()
}

/// The album's folder: the track's folder, or its parent when the track's
/// folder is a disc's.
fn album_folder(path: &str) -> &str {
    let folder = path.rsplit_once('/').map_or("", |(f, _)| f);
    match folder.rsplit_once('/') {
        Some((parent, name)) if is_disc_folder(name) => parent,
        _ => folder,
    }
}

/// Records grouped into albums: by the album's folder, its title and its
/// album artist. Records whose tags name no album are left out.
pub fn albums(records: &[RecordView]) -> Vec<Album> {
    let mut groups: std::collections::BTreeMap<String, Vec<Track>> = Default::default();
    for t in records.iter().filter_map(track) {
        let key = format!("{}\0{}\0{}", album_folder(&t.path), fold(&t.album), t.album_artist.as_deref().map(fold).unwrap_or_default());
        groups.entry(key).or_default().push(t);
    }
    groups
        .into_iter()
        .map(|(key, mut tracks)| {
            tracks.sort_by(|a, b| (a.disc, a.number, &a.path).cmp(&(b.disc, b.number, &b.path)));
            let first = &tracks[0];
            // Without an album artist: the artist of most of its tracks
            // (a guest on one doesn't make it a compilation).
            let artist = first.album_artist.clone().unwrap_or_else(|| {
                let mut counts: Vec<(String, usize, &str)> = Vec::new();
                for t in &tracks {
                    match counts.iter_mut().find(|(k, _, _)| *k == fold(&t.artist)) {
                        Some(c) => c.1 += 1,
                        None => counts.push((fold(&t.artist), 1, &t.artist)),
                    }
                }
                counts.sort_by(|a, b| b.1.cmp(&a.1));
                match counts.first() {
                    Some((_, n, name)) if *n * 2 > tracks.len() => name.to_string(),
                    _ => "Various Artists".into(),
                }
            });
            // The key without the album artist: stable if tags gain one.
            let key = key.rsplit_once('\0').map_or(key.clone(), |(k, _)| k.to_string());
            Album { key, title: first.album.clone(), artist, tracks, whole: None }
        })
        .collect()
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

    fn track_rec(id: &str, path: &str, album: &str, artist: &str, disc: i64, n: i64) -> RecordView {
        rec(id, &[("path", s(path)), ("audio.album", s(album)), ("audio.artist", s(artist)), ("audio.disc", i(disc)), ("audio.track", i(n)), ("duration", i(200))])
    }

    fn compilation_records() -> Vec<RecordView> {
        let mut a = track_rec("1", "/Comp/Hits/01.flac", "Hits", "X", 1, 1);
        let mut b = track_rec("2", "/Comp/Hits/02.flac", "Hits", "Y", 1, 2);
        a.attrs.push(("audio.albumartist".into(), s("Various Artists")));
        b.attrs.push(("audio.albumartist".into(), s("Various Artists")));
        vec![a, b]
    }

    fn two_greatest_hits() -> Vec<RecordView> {
        vec![track_rec("1", "/A/Greatest Hits/01.flac", "Greatest Hits", "A", 1, 1), track_rec("2", "/B/Greatest Hits/01.flac", "Greatest Hits", "B", 1, 1)]
    }

    #[test]
    fn discs_in_sibling_folders_are_one_album() {
        let a = albums(&[track_rec("1", "/A/Album/CD1/01.flac", "Album", "A", 1, 1), track_rec("2", "/A/Album/CD2/01.flac", "Album", "A", 2, 1)]);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].tracks.len(), 2);
    }

    #[test]
    fn compilation_is_one_album() {
        let a = albums(&compilation_records());
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].artist, "Various Artists");
    }

    #[test]
    fn compilation_without_album_artist_is_one_album() {
        let a = albums(&[track_rec("1", "/Comp/Hits/01.flac", "Hits", "X", 1, 1), track_rec("2", "/Comp/Hits/02.flac", "Hits", "Y", 1, 2)]);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].artist, "Various Artists");
    }

    #[test]
    fn same_title_in_two_folders_is_two_albums() {
        assert_eq!(albums(&two_greatest_hits()).len(), 2);
    }

    #[test]
    fn disc_from_folder_name() {
        let a = albums(&[
            rec("1", &[("path", s("/A/Album/CD1/01.flac")), ("audio.album", s("Album")), ("audio.artist", s("A")), ("audio.track", i(1)), ("duration", i(100))]),
            rec("2", &[("path", s("/A/Album/CD2/01.flac")), ("audio.album", s("Album")), ("audio.artist", s("A")), ("audio.track", i(1)), ("duration", i(200))]),
            rec("3", &[("path", s("/A/Album/CD1/02.flac")), ("audio.album", s("Album")), ("audio.artist", s("A")), ("audio.track", i(2)), ("duration", i(300))]),
        ]);
        let order: Vec<&str> = a[0].tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(order, vec!["1", "3", "2"]);
        assert_eq!(a[0].tracks[2].disc, 2);
    }

    #[test]
    fn one_featured_track_keeps_the_albums_artist() {
        let mut list: Vec<RecordView> = (1..=9).map(|n| track_rec(&n.to_string(), &format!("/A/Album/{n:02}.flac"), "Album", "Artist", 1, n)).collect();
        list.push(track_rec("10", "/A/Album/10.flac", "Album", "Artist feat. Guest", 1, 10));
        assert_eq!(albums(&list)[0].artist, "Artist");
    }

    #[test]
    fn a_track_knows_whether_it_was_read() {
        assert!(!track(&rec("1", &[("path", s("/a.flac")), ("audio.album", s("X"))])).unwrap().extracted);
        assert!(track(&rec("1", &[("path", s("/a.flac")), ("audio.album", s("X")), ("extracted", s("ab-a2"))])).unwrap().extracted);
    }

    #[test]
    fn a_record_becomes_a_track() {
        let r = rec("id1", &[("path", s("/Aphex Twin/SAW 85-92/01 Xtal.flac")), ("audio.album", s("Selected Ambient Works 85-92")),
            ("audio.artist", s("Aphex Twin")), ("audio.track", i(1)), ("duration", i(293)), ("audio.mb.release", s("abc"))]);
        let t = track(&r).unwrap();
        assert_eq!((t.number, t.disc, t.secs, t.mb_release.as_deref()), (1, 1, Some(293), Some("abc")));
        assert!(track(&rec("id2", &[("path", s("/x.flac"))])).is_none());
    }

    fn cue_rec(id: &str, path: &str, file: &str, starts: &[u64]) -> RecordView {
        let tracks: Vec<String> = starts.iter().enumerate().map(|(i, s)| format!(r#"{{"n":{},"title":"Part {}","performer":"Band","start":{s}}}"#, i + 1, i + 1)).collect();
        rec(id, &[("path", s(path)), ("cue.file", s(file)), ("cue.title", s("Real Title")), ("cue.performer", s("Band")), ("cue.tracks", s(&format!("[{}]", tracks.join(","))))])
    }
    fn one_file(path: &str, secs: i64) -> RecordView {
        rec("f", &[("path", s(path)), ("audio.album", s("Sony Music Japan Mini LP)")), ("audio.artist", s("Band")), ("duration", i(secs)), ("extracted", s("x"))])
    }

    #[test]
    fn whole_album_from_its_cue() {
        let mut a = albums(&[one_file("/Band/Real Title (1999)/Band - Real Title.flac", 600)]);
        find_wholes(&mut a, &[cue_rec("c", "/Band/Real Title (1999)/Band - Real Title.cue", "Band - Real Title.wav", &[0, 200_000, 410_000])]);
        let parts = a[0].whole.as_ref().expect("a whole album");
        assert_eq!(parts.iter().map(|p| p.secs).collect::<Vec<_>>(), [Some(200), Some(210), Some(190)]);
        assert_eq!(parts[1].title.as_deref(), Some("Part 2"));
        assert_eq!((a[0].title.as_str(), a[0].artist.as_str()), ("Real Title", "Band"));
    }

    #[test]
    fn whole_album_without_a_cue_from_its_name() {
        let mut a = albums(&[one_file("/Beggars Opera/Get Your Dog Off Me! (1973)/Beggars Opera - Get Your Dog Off Me! - 01 - Get Your Dog Off Me + Working Man + La Di-Da.flac", 2831)]);
        find_wholes(&mut a, &[]);
        let parts = a[0].whole.as_ref().expect("a whole album");
        assert_eq!(parts.iter().map(|p| p.title.as_deref()).collect::<Vec<_>>(), [Some("Get Your Dog Off Me"), Some("Working Man"), Some("La Di-Da")]);
        assert!(parts.iter().all(|p| p.secs.is_none()));
        assert_eq!((a[0].title.as_str(), a[0].artist.as_str()), ("Get Your Dog Off Me!", "Beggars Opera"));
        // Long, its name not a list: a whole album with nothing known of its tracks.
        let mut a = albums(&[one_file("/Kansas/Leftoverture (1976)/Kansas - Leftoverture - 01 - Opus Insert...Carry On Wayward Son.mp3", 3531)]);
        find_wholes(&mut a, &[]);
        assert_eq!(a[0].whole, Some(vec![]));
        assert_eq!(a[0].title, "Leftoverture");
    }

    #[test]
    fn a_lone_short_track_is_not_a_whole_album() {
        let mut a = albums(&[one_file("/Band/Single (2001)/01 Song.flac", 240)]);
        find_wholes(&mut a, &[cue_rec("c", "/Other/Album/x.cue", "x.wav", &[0, 1000])]);
        assert_eq!(a[0].whole, None);
        assert_eq!(a[0].title, "Sony Music Japan Mini LP)");
    }

    #[test]
    fn a_renamed_file_finds_its_sheet() {
        // Lidarr renamed the files; the sheets still name the rip's.
        let file = one_file("/Band/Live (2001)/Band - Live - 02 - Second Night.flac", 600);
        let cues = [
            cue_rec("c1", "/Band/Live (2001)/Band Live CD1 First Night.cue", "CDImage.wav", &[0, 200_000]),
            cue_rec("c2", "/Band/Live (2001)/Band Live CD2 Second Night.cue", "CDImage.wav", &[0, 300_000, 400_000]),
        ];
        let mut a = albums(&[file]);
        find_wholes(&mut a, &cues);
        assert_eq!(a[0].whole.as_ref().map(Vec::len), Some(3), "the sheet whose name is most like the file's");
        // A sheet whose tracks start past the file's end isn't its.
        let mut a = albums(&[one_file("/Band/Live (2001)/Band - Live - 02 - Second Night.flac", 350)]);
        find_wholes(&mut a, &cues);
        assert_eq!(a[0].whole.as_ref().map(Vec::len), Some(2));
    }
}
