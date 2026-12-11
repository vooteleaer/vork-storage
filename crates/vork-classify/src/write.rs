//! What is decided for an album, and what is written for it.

use crate::album::Album;
use crate::catalogue::Catalogue;
use crate::score::{score, Release};
use libvork::{AttrValue, RecordView, TxStep};
use std::time::{SystemTime, UNIX_EPOCH};

/// How many search results are looked up and scored.
const LOOKED_UP: usize = 5;

/// What is known about an album now.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Some track's length isn't read yet: later.
    Wait,
    /// The catalogue knows nothing like it.
    NotFound,
    /// The best release, with how sure that is.
    Matched { release: Release, score: f64 },
}

/// The best release for an album. A file's own MusicBrainz release id
/// wins outright; otherwise the first results of a search are scored.
/// An error (the catalogue down or refusing) decides nothing.
pub fn decide(album: &Album, cat: &dyn Catalogue) -> Result<Outcome, String> {
    if album.tracks.iter().any(|t| t.secs.is_none()) {
        return Ok(Outcome::Wait);
    }
    if let Some(id) = album.tracks.iter().find_map(|t| t.mb_release.as_deref()) {
        // An id MusicBrainz no longer has falls back to searching.
        if let Ok(release) = cat.release(id) {
            return Ok(Outcome::Matched { release, score: 1.0 });
        }
    }
    let mut ids = cat.search(&album.artist, &album.title, Some(album.tracks.len()))?;
    if ids.is_empty() {
        // Part of an album, or tracks added: any edition, scored lower.
        ids = cat.search(&album.artist, &album.title, None)?;
    }
    let mut best: Option<(Release, f64)> = None;
    for id in ids.iter().take(LOOKED_UP) {
        let release = cat.release(id)?;
        let s = score(album, &release);
        if best.as_ref().is_none_or(|(_, b)| s > *b) {
            best = Some((release, s));
        }
        if s >= 1.0 {
            break;
        }
    }
    Ok(match best {
        Some((release, score)) => Outcome::Matched { release, score },
        None => Outcome::NotFound,
    })
}

/// A match this sure is not looked at again.
pub const SURE: f64 = 0.9;
/// How long an unsure match, or an album not found, rests before it is
/// looked for again.
pub const RETRY_MS: i64 = 30 * 86_400_000;

/// Whether an album is to be matched now: never when a person chose for
/// all of it; when it has tracks never matched, unless they were looked
/// for lately; when its match is unsure and was made over 30 days ago.
pub fn needs_work(album: &Album, checked_ms: Option<i64>, now_ms: i64, score: Option<f64>) -> bool {
    let open: Vec<_> = album.tracks.iter().filter(|t| !t.by_person).collect();
    if open.is_empty() {
        return false;
    }
    let rested = checked_ms.is_none_or(|c| now_ms - c > RETRY_MS);
    if open.iter().any(|t| t.source.is_none()) {
        return rested;
    }
    score.is_some_and(|s| s < SURE) && rested
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// A record's blocks with `cover` as its `block:cover`: the content and
/// other programs' blocks kept, an older cover replaced.
fn with_cover(r: &RecordView, cover: &str) -> (Vec<String>, Vec<(String, AttrValue)>) {
    let others: Vec<(String, AttrValue)> = r.attrs.iter().filter(|(k, _)| k != "block:cover").cloned().collect();
    let content = r.blocks.first().cloned().into_iter().collect();
    let (mut caps, mut set) = vork_extract::merge_blocks(&r.blocks, &others, content, &[]);
    caps.push(cover.to_string());
    set.push(("block:cover".into(), AttrValue::Int(caps.len() as i64 - 1)));
    (caps, set)
}

/// The writes for an album matched with `release`: one step per track.
/// Tracks a person matched are left alone, unless this is a person's
/// choice, which is then marked as theirs and sure.
pub fn steps(album: &Album, release: &Release, score: f64, cover: Option<&str>, records: &[RecordView], by_person: bool) -> Vec<TxStep> {
    let mut theirs: Vec<_> = release.tracks.iter().collect();
    theirs.sort_by_key(|t| (t.disc, t.number));
    let checked = now_ms();
    let mut out = Vec::new();
    for (i, t) in album.tracks.iter().enumerate() {
        if t.by_person && !by_person {
            continue;
        }
        let Some(r) = records.iter().find(|r| r.id == t.id) else { continue };
        let mut attrs = vec![
            ("media.kind".to_string(), AttrValue::Str("track".into())),
            ("media.source".into(), AttrValue::Str(format!("musicbrainz:release/{}", release.id))),
            ("media.match".into(), AttrValue::Float(if by_person { 1.0 } else { score })),
            ("media.checked".into(), AttrValue::Int(checked)),
        ];
        if let Some(y) = release.year {
            attrs.push(("media.year".into(), AttrValue::Int(y)));
        }
        let mut unset = Vec::new();
        match theirs.get(i) {
            Some(rt) => {
                attrs.push(("media.title".into(), AttrValue::Str(rt.title.clone())));
                attrs.push(("media.recording".into(), AttrValue::Str(format!("musicbrainz:recording/{}", rt.recording))));
            }
            None => unset.extend(["media.title".to_string(), "media.recording".to_string()]),
        }
        if by_person {
            attrs.push(("media.by".into(), AttrValue::Str("person".into())));
        }
        let blocks = cover.map(|c| {
            let (caps, set) = with_cover(r, c);
            attrs.extend(set);
            caps
        });
        out.push(TxStep::Set { id: t.id.clone(), attrs, unset, data: None, blocks });
    }
    out
}

/// The writes for an album nothing was found for: only when it was
/// looked for, so it isn't asked about again at once.
pub fn checked_steps(album: &Album) -> Vec<TxStep> {
    let checked = now_ms();
    album
        .tracks
        .iter()
        .filter(|t| !t.by_person)
        .map(|t| TxStep::Set { id: t.id.clone(), attrs: vec![("media.checked".into(), AttrValue::Int(checked))], unset: vec![], data: None, blocks: None })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::album::Track;
    use crate::score::ReleaseTrack;

    struct Fake {
        releases: Vec<Release>,
        fail: bool,
    }

    impl Fake {
        fn with(releases: Vec<Release>) -> Self {
            Fake { releases, fail: false }
        }
        fn failing() -> Self {
            Fake { releases: vec![], fail: true }
        }
    }

    impl Catalogue for Fake {
        fn search(&self, _: &str, _: &str, _: Option<usize>) -> Result<Vec<String>, String> {
            if self.fail { Err("503".into()) } else { Ok(self.releases.iter().map(|r| r.id.clone()).collect()) }
        }
        fn release(&self, id: &str) -> Result<Release, String> {
            if self.fail {
                return Err("503".into());
            }
            self.releases.iter().find(|r| r.id == id).cloned().ok_or_else(|| "404".into())
        }
        fn cover(&self, _: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
    }

    fn ten_track_album() -> Album {
        let tracks = (1..=10)
            .map(|n| Track {
                id: format!("{n:032x}"),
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
            })
            .collect();
        Album { key: "/A/Album\0album".into(), title: "Album".into(), artist: "Artist".into(), tracks }
    }

    fn release(id: &str, count: u32) -> Release {
        Release {
            id: id.into(),
            title: "Album".into(),
            artist: "Artist".into(),
            year: Some(1999),
            tracks: (1..=count).map(|n| ReleaseTrack { recording: format!("rec{n}"), title: format!("Song {n}"), disc: 1, number: n, secs: Some(180 + n * 10) }).collect(),
        }
    }

    fn release_ok() -> Vec<Release> {
        vec![release("rel-ok", 10)]
    }
    fn matching_release() -> Release {
        release("rel-ok", 10)
    }
    fn eleven_track_deluxe() -> Release {
        release("rel-deluxe", 11)
    }
    fn other_release_first() -> Vec<Release> {
        let mut other = release("rel-other", 10);
        other.title = "Something else".into();
        vec![other, release("rel-1", 9)]
    }

    fn album_missing_a_length() -> Album {
        let mut a = ten_track_album();
        a.tracks[3].secs = None;
        a
    }
    fn album_with_mb_ids(id: &str) -> Album {
        let mut a = ten_track_album();
        a.tracks.iter_mut().for_each(|t| t.mb_release = Some(id.into()));
        a
    }
    fn album_with_one_person_track() -> Album {
        let mut a = ten_track_album();
        a.tracks[2].by_person = true;
        a
    }
    fn records() -> Vec<RecordView> {
        ten_track_album().tracks.iter().map(|t| RecordView { id: t.id.clone(), attrs: vec![], blocks: vec!["content".into()] }).collect()
    }

    fn set_attr(step: &TxStep, key: &str) -> Option<AttrValue> {
        match step {
            TxStep::Set { attrs, .. } => attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()),
            _ => None,
        }
    }

    #[test]
    fn album_needs_work() {
        const DAY: i64 = 86_400_000;
        let now = 100 * DAY;
        let fresh = ten_track_album();
        assert!(needs_work(&fresh, None, now, None));
        let mut matched = ten_track_album();
        matched.tracks.iter_mut().for_each(|t| t.source = Some("musicbrainz:release/x".into()));
        assert!(!needs_work(&matched, Some(now - 31 * DAY), now, Some(1.0)));
        assert!(needs_work(&matched, Some(now - 31 * DAY), now, Some(0.4)));
        assert!(!needs_work(&matched, Some(now - DAY), now, Some(0.4)));
        let mut person = ten_track_album();
        person.tracks.iter_mut().for_each(|t| t.by_person = true);
        assert!(!needs_work(&person, None, now, None));
        // Looked for and not found a day ago: not asked again yet.
        assert!(!needs_work(&fresh, Some(now - DAY), now, None));
    }

    #[test]
    fn album_without_lengths_waits() {
        assert!(matches!(decide(&album_missing_a_length(), &Fake::with(release_ok())).unwrap(), Outcome::Wait));
    }

    #[test]
    fn catalogue_error_writes_nothing() {
        assert!(decide(&ten_track_album(), &Fake::failing()).is_err());
    }

    #[test]
    fn files_own_release_id_wins() {
        let Outcome::Matched { score, release } = decide(&album_with_mb_ids("rel-1"), &Fake::with(other_release_first())).unwrap() else { panic!() };
        assert_eq!((score, release.id.as_str()), (1.0, "rel-1"));
    }

    #[test]
    fn the_best_scoring_release_is_taken() {
        let mut list = vec![eleven_track_deluxe()];
        list.extend(release_ok());
        let Outcome::Matched { score, release } = decide(&ten_track_album(), &Fake::with(list)).unwrap() else { panic!() };
        assert_eq!((score, release.id.as_str()), (1.0, "rel-ok"));
    }

    /// A catalogue whose search finds nothing when told the track count.
    struct Strict(Release);

    impl Catalogue for Strict {
        fn search(&self, _: &str, _: &str, tracks: Option<usize>) -> Result<Vec<String>, String> {
            Ok(if tracks.is_some() { vec![] } else { vec![self.0.id.clone()] })
        }
        fn release(&self, _: &str) -> Result<Release, String> {
            Ok(self.0.clone())
        }
        fn cover(&self, _: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
    }

    #[test]
    fn a_partial_album_is_searched_without_its_count() {
        let Outcome::Matched { release, score } = decide(&ten_track_album(), &Strict(eleven_track_deluxe())).unwrap() else { panic!() };
        assert_eq!(release.id, "rel-deluxe");
        assert!((score - 0.2).abs() < 1e-9);
    }

    #[test]
    fn nothing_found_is_said() {
        assert!(matches!(decide(&ten_track_album(), &Fake::with(vec![])).unwrap(), Outcome::NotFound));
    }

    #[test]
    fn persons_choice_is_not_overwritten() {
        let steps = steps(&album_with_one_person_track(), &matching_release(), 1.0, None, &records(), false);
        assert_eq!(steps.len(), album_with_one_person_track().tracks.len() - 1);
    }

    #[test]
    fn a_low_score_is_still_written() {
        let steps = steps(&ten_track_album(), &eleven_track_deluxe(), 0.2, None, &records(), false);
        assert!(set_attr(&steps[0], "media.match") == Some(AttrValue::Float(0.2)));
        assert_eq!(set_attr(&steps[0], "media.source"), Some(AttrValue::Str("musicbrainz:release/rel-deluxe".into())));
        assert_eq!(set_attr(&steps[0], "media.recording"), Some(AttrValue::Str("musicbrainz:recording/rec1".into())));
        assert_eq!(set_attr(&steps[0], "media.kind"), Some(AttrValue::Str("track".into())));
        assert_eq!(set_attr(&steps[0], "media.year"), Some(AttrValue::Int(1999)));
        assert!(matches!(set_attr(&steps[0], "media.checked"), Some(AttrValue::Int(_))));
    }

    #[test]
    fn a_persons_choice_is_marked_sure() {
        let steps = steps(&album_with_one_person_track(), &matching_release(), 0.3, None, &records(), true);
        assert_eq!(steps.len(), 10);
        assert_eq!(set_attr(&steps[0], "media.by"), Some(AttrValue::Str("person".into())));
        assert_eq!(set_attr(&steps[0], "media.match"), Some(AttrValue::Float(1.0)));
    }

    #[test]
    fn a_cover_is_a_block_after_the_content() {
        let steps = steps(&ten_track_album(), &matching_release(), 1.0, Some("covercap"), &records(), false);
        let TxStep::Set { blocks, .. } = &steps[0] else { panic!() };
        assert_eq!(blocks.as_deref(), Some(&["content".to_string(), "covercap".to_string()][..]));
        assert_eq!(set_attr(&steps[0], "block:cover"), Some(AttrValue::Int(1)));
    }
}
