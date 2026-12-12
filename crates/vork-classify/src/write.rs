//! What is decided for an album, and what is written for it.

use crate::album::Album;
use crate::catalogue::Catalogue;
use crate::score::{score, Release, ReleaseTrack};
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
    // A length not read yet: later. One the file hasn't got: it just
    // doesn't agree.
    if album.tracks.iter().any(|t| t.secs.is_none() && !t.extracted) {
        return Ok(Outcome::Wait);
    }
    if let Some(id) = album.tracks.iter().find_map(|t| t.mb_release.as_deref()) {
        match cat.release(id) {
            Ok(release) => return Ok(Outcome::Matched { release, score: 1.0 }),
            // An id MusicBrainz doesn't know falls back to searching.
            Err(e) if unknown(&e) => {}
            Err(e) => return Err(e),
        }
    }
    let count = match &album.whole {
        Some(parts) if !parts.is_empty() => Some(parts.len()),
        Some(_) => None,
        None => Some(album.tracks.len()),
    };
    let mut ids = cat.search(&album.artist, &album.title, count)?;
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

/// What a match is written as: the scraper's name and its release id.
pub fn source(cat: &str, release: &str) -> String {
    format!("{cat}:release/{release}")
}

/// The best release among several scrapers, and which one gave it. The
/// highest score wins; on a tie the scraper the album was matched with
/// stays, else the first. A scraper that fails doesn't hold the others
/// back; only when none matched and one failed is it an error.
pub fn decide_all(album: &Album, cats: &[std::sync::Arc<dyn Catalogue + Send + Sync>]) -> Result<(Outcome, usize), String> {
    let current = album.tracks.iter().find_map(|t| t.source.as_deref()).and_then(|s| s.split_once(':')).map(|(n, _)| n);
    let mut best: Option<(Release, f64, usize)> = None;
    let mut failed: Option<String> = None;
    for (i, cat) in cats.iter().enumerate() {
        match decide(album, cat.as_ref()) {
            Ok(Outcome::Wait) => return Ok((Outcome::Wait, 0)),
            Ok(Outcome::NotFound) => {}
            Ok(Outcome::Matched { release, score }) => {
                let better = match &best {
                    None => true,
                    Some((_, b, _)) if score > *b => true,
                    Some((_, b, j)) => score == *b && current == Some(cat.name()) && current != Some(cats[*j].name()),
                };
                if better {
                    best = Some((release, score, i));
                }
            }
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
    }
    match (best, failed) {
        (Some((release, score, i)), _) => Ok((Outcome::Matched { release, score }, i)),
        (None, Some(e)) => Err(e),
        (None, None) => Ok((Outcome::NotFound, 0)),
    }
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
    // A file's own release id the match disagrees with: at once.
    if open.iter().any(|t| t.mb_release.as_ref().is_some_and(|r| t.source.as_deref() != Some(&source("musicbrainz", r)))) {
        return true;
    }
    if open.iter().any(|t| t.source.is_none()) {
        return rested;
    }
    score.is_some_and(|s| s < SURE) && rested
}

/// An answer saying the thing asked for isn't there (not a refusal).
fn unknown(e: &str) -> bool {
    e.ends_with("answered 404") || e.ends_with("answered 400")
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// A record's blocks with `cover` as its `block:cover`: the content and
/// other programs' blocks kept, an older cover replaced.
fn with_cover(r: &RecordView, cover: &str) -> (Vec<String>, Vec<(String, AttrValue)>) {
    with_block(r, "block:cover", cover)
}

/// A record's blocks with `cap` as its `key` (`block:<name>`): the content
/// and other programs' blocks kept, an older one of that name replaced.
pub(crate) fn with_block(r: &RecordView, key: &str, cap: &str) -> (Vec<String>, Vec<(String, AttrValue)>) {
    let others: Vec<(String, AttrValue)> = r.attrs.iter().filter(|(k, _)| k != key).cloned().collect();
    let content = r.blocks.first().cloned().into_iter().collect();
    let (mut caps, mut set) = vork_extract::merge_blocks(&r.blocks, &others, content, &[]);
    caps.push(cap.to_string());
    set.push((key.into(), AttrValue::Int(caps.len() as i64 - 1)));
    (caps, set)
}

/// Each track's track in the release: the file's own recording id first;
/// then, when both have as many tracks, the same place (lengths were
/// scored so); else the same disc and number. None: it has none.
fn partners<'a>(album: &Album, release: &'a Release) -> Vec<Option<&'a ReleaseTrack>> {
    // A whole album in one file is none of its tracks.
    if album.whole.is_some() {
        return vec![None; album.tracks.len()];
    }
    let mut theirs: Vec<&ReleaseTrack> = release.tracks.iter().collect();
    theirs.sort_by_key(|t| (t.disc, t.number));
    let same_count = theirs.len() == album.tracks.len();
    album
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            t.mb_recording
                .as_deref()
                .and_then(|r| theirs.iter().find(|rt| rt.recording == r).copied())
                .or_else(|| if same_count { theirs.get(i).copied() } else { theirs.iter().find(|rt| (rt.disc, rt.number) == (t.disc, t.number)).copied() })
        })
        .collect()
}

/// Writes go one album at a time, a search's and a person's alike, so a
/// choice made meanwhile is seen before the scan writes over it.
pub static WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The writes for a release, checked against the records as they are
/// now (`fresh`, read under [`WRITES`]): a track whose file changed since
/// `snapshot` is left out (its old content isn't put back), and one a
/// person matched meanwhile is left alone.
pub fn write_release(catalogue: &str, album: &Album, release: &Release, score: f64, cover: Option<&str>, snapshot: &[RecordView], fresh: &mut dyn FnMut(&str) -> Option<RecordView>, by_person: bool) -> Vec<TxStep> {
    let mut album = album.clone();
    let mut now = Vec::new();
    for t in album.tracks.iter_mut() {
        let Some(r) = fresh(&t.id) else { continue };
        let before = snapshot.iter().find(|s| s.id == t.id).and_then(|s| s.blocks.first());
        if r.blocks.first() != before {
            continue;
        }
        t.by_person = crate::album::text(&r, "media.by") == Some("person");
        now.push(r);
    }
    steps(catalogue, &album, release, score, cover, &now, by_person)
}

/// A release's cover stored, as a block's cap: None when there is none,
/// or it can't be had or stored (the match is written without it).
pub fn cover_cap(cat: &dyn Catalogue, release: &str, store: &mut dyn FnMut(Vec<u8>) -> Result<String, String>) -> Option<String> {
    store(cat.cover(release).ok()??).ok()
}

/// The writes for an album matched with `release`: one step per track.
/// Tracks a person matched are left alone, unless this is a person's
/// choice, which is then marked as theirs and sure.
pub fn steps(catalogue: &str, album: &Album, release: &Release, score: f64, cover: Option<&str>, records: &[RecordView], by_person: bool) -> Vec<TxStep> {
    let partners = partners(album, release);
    let checked = now_ms();
    let mut out = Vec::new();
    for (i, t) in album.tracks.iter().enumerate() {
        if t.by_person && !by_person {
            continue;
        }
        let Some(r) = records.iter().find(|r| r.id == t.id) else { continue };
        let mut attrs = vec![
            ("media.kind".to_string(), AttrValue::Str("track".into())),
            ("media.source".into(), AttrValue::Str(source(catalogue, &release.id))),
            ("media.match".into(), AttrValue::Float(if by_person { 1.0 } else { score })),
            ("media.checked".into(), AttrValue::Int(checked)),
        ];
        if let Some(y) = release.year {
            attrs.push(("media.year".into(), AttrValue::Int(y)));
        }
        let mut unset = Vec::new();
        match partners[i] {
            Some(rt) => {
                attrs.push(("media.title".into(), AttrValue::Str(rt.title.clone())));
                attrs.push(("media.recording".into(), AttrValue::Str(format!("{catalogue}:recording/{}", rt.recording))));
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
        name: &'static str,
        releases: Vec<Release>,
        fail: bool,
    }

    impl Fake {
        fn with(releases: Vec<Release>) -> Self {
            Fake { name: "musicbrainz", releases, fail: false }
        }
        fn failing() -> Self {
            Fake { name: "musicbrainz", releases: vec![], fail: true }
        }
        fn named(name: &'static str, releases: Vec<Release>) -> std::sync::Arc<dyn Catalogue + Send + Sync> {
            std::sync::Arc::new(Fake { name, releases, fail: false })
        }
        fn named_failing(name: &'static str) -> std::sync::Arc<dyn Catalogue + Send + Sync> {
            std::sync::Arc::new(Fake { name, releases: vec![], fail: true })
        }
    }

    impl Catalogue for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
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
                extracted: true,
            })
            .collect();
        Album { key: "/A/Album\0album".into(), title: "Album".into(), artist: "Artist".into(), tracks, whole: None }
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
        a.tracks[3].extracted = false;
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

    fn title_of(step: &TxStep) -> Option<String> {
        match set_attr(step, "media.title") {
            Some(AttrValue::Str(t)) => Some(t),
            _ => None,
        }
    }
    fn id_of(step: &TxStep) -> &str {
        match step {
            TxStep::Set { id, .. } => id,
            _ => "",
        }
    }

    #[test]
    fn a_partial_album_pairs_by_track_number() {
        let mut a = ten_track_album();
        a.tracks.retain(|t| [1, 2, 3, 7, 9].contains(&t.number));
        let st = steps("musicbrainz", &a, &matching_release(), 0.2, None, &records(), false);
        let seven = st.iter().find(|s| id_of(s) == format!("{:032x}", 7)).unwrap();
        assert_eq!(title_of(seven).as_deref(), Some("Song 7"));
    }

    #[test]
    fn a_files_own_recording_wins() {
        let mut a = ten_track_album();
        a.tracks[8].mb_recording = Some("rec4".into());
        let st = steps("musicbrainz", &a, &matching_release(), 1.0, None, &records(), false);
        assert_eq!(set_attr(&st[8], "media.recording"), Some(AttrValue::Str("musicbrainz:recording/rec4".into())));
        assert_eq!(title_of(&st[8]).as_deref(), Some("Song 4"));
    }

    #[test]
    fn equal_counts_pair_in_order_across_discs() {
        let mut two_discs = matching_release();
        for t in two_discs.tracks.iter_mut().skip(6) {
            t.disc = 2;
            t.number -= 6;
        }
        let st = steps("musicbrainz", &ten_track_album(), &two_discs, 1.0, None, &records(), false);
        assert_eq!(title_of(&st[7]).as_deref(), Some("Song 8"));
    }

    #[test]
    fn a_track_without_a_partner_gets_no_title() {
        let mut a = ten_track_album();
        a.tracks.retain(|t| t.number != 2);
        a.tracks[8].number = 12;
        let st = steps("musicbrainz", &a, &matching_release(), 0.2, None, &records(), false);
        assert_eq!(title_of(&st[8]), None);
        let TxStep::Set { unset, .. } = &st[8] else { panic!() };
        assert!(unset.contains(&"media.title".to_string()));
    }

    #[test]
    fn a_changed_file_is_not_written() {
        let snapshot = records();
        let mut fresh = |id: &str| {
            let mut r = snapshot.iter().find(|r| r.id == id).cloned()?;
            if id == format!("{:032x}", 3) {
                r.blocks[0] = "new content".into();
            }
            Some(r)
        };
        let st = write_release("musicbrainz", &ten_track_album(), &matching_release(), 1.0, Some("cover"), &snapshot, &mut fresh, false);
        assert_eq!(st.len(), 9);
        assert!(st.iter().all(|s| id_of(s) != format!("{:032x}", 3)));
    }

    #[test]
    fn a_choice_made_meanwhile_is_kept() {
        let snapshot = records();
        let mut fresh = |id: &str| {
            let mut r = snapshot.iter().find(|r| r.id == id).cloned()?;
            if id == format!("{:032x}", 5) {
                r.attrs.push(("media.by".into(), AttrValue::Str("person".into())));
            }
            Some(r)
        };
        let st = write_release("musicbrainz", &ten_track_album(), &matching_release(), 1.0, None, &snapshot, &mut fresh, false);
        assert!(st.iter().all(|s| id_of(s) != format!("{:032x}", 5)));
    }

    #[test]
    fn a_cover_that_cannot_be_stored_still_writes_the_match() {
        let cap = cover_cap(&Fake::with(release_ok()), "rel-ok", &mut |_| Err("may not write content".into()));
        assert_eq!(cap, None);
        struct Covered;
        impl Catalogue for Covered {
            fn name(&self) -> &'static str { "musicbrainz" }
            fn search(&self, _: &str, _: &str, _: Option<usize>) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn release(&self, _: &str) -> Result<Release, String> { Err("x".into()) }
            fn cover(&self, _: &str) -> Result<Option<Vec<u8>>, String> { Ok(Some(vec![1, 2, 3])) }
        }
        assert_eq!(cover_cap(&Covered, "r", &mut |d| Ok(format!("cap{}", d.len()))), Some("cap3".into()));
        assert_eq!(cover_cap(&Covered, "r", &mut |_| Err("no".into())), None);
    }

    #[test]
    fn own_id_newer_than_the_match_is_looked_at() {
        let mut a = ten_track_album();
        a.tracks.iter_mut().for_each(|t| {
            t.source = Some("musicbrainz:release/remaster".into());
            t.mb_release = Some("original".into());
        });
        assert!(needs_work(&a, Some(0), 1, Some(1.0)));
        a.tracks.iter_mut().for_each(|t| t.mb_release = Some("remaster".into()));
        assert!(!needs_work(&a, Some(0), 1, Some(1.0)));
    }

    #[test]
    fn an_outage_while_looking_up_the_files_own_id_is_an_error() {
        struct Down;
        impl Catalogue for Down {
            fn name(&self) -> &'static str { "musicbrainz" }
            fn search(&self, _: &str, _: &str, _: Option<usize>) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn release(&self, _: &str) -> Result<Release, String> { Err("MusicBrainz answered 503".into()) }
            fn cover(&self, _: &str) -> Result<Option<Vec<u8>>, String> { Ok(None) }
        }
        assert!(decide(&album_with_mb_ids("rel-1"), &Down).is_err());
        struct Gone;
        impl Catalogue for Gone {
            fn name(&self) -> &'static str { "musicbrainz" }
            fn search(&self, _: &str, _: &str, _: Option<usize>) -> Result<Vec<String>, String> { Ok(vec!["rel-ok".into()]) }
            fn release(&self, id: &str) -> Result<Release, String> {
                if id == "rel-ok" { Ok(release("rel-ok", 10)) } else { Err("MusicBrainz answered 404".into()) }
            }
            fn cover(&self, _: &str) -> Result<Option<Vec<u8>>, String> { Ok(None) }
        }
        let Outcome::Matched { release, .. } = decide(&album_with_mb_ids("stale"), &Gone).unwrap() else { panic!() };
        assert_eq!(release.id, "rel-ok");
    }

    #[test]
    fn a_length_never_read_does_not_wait() {
        let mut a = album_missing_a_length();
        a.tracks[3].extracted = true;
        assert!(matches!(decide(&a, &Fake::with(release_ok())).unwrap(), Outcome::Matched { .. }));
        a.tracks[3].extracted = false;
        assert!(matches!(decide(&a, &Fake::with(release_ok())).unwrap(), Outcome::Wait));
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
            fn name(&self) -> &'static str { "musicbrainz" }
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
        let steps = steps("musicbrainz", &album_with_one_person_track(), &matching_release(), 1.0, None, &records(), false);
        assert_eq!(steps.len(), album_with_one_person_track().tracks.len() - 1);
    }

    #[test]
    fn a_low_score_is_still_written() {
        let steps = steps("musicbrainz", &ten_track_album(), &eleven_track_deluxe(), 0.2, None, &records(), false);
        assert!(set_attr(&steps[0], "media.match") == Some(AttrValue::Float(0.2)));
        assert_eq!(set_attr(&steps[0], "media.source"), Some(AttrValue::Str("musicbrainz:release/rel-deluxe".into())));
        assert_eq!(set_attr(&steps[0], "media.recording"), Some(AttrValue::Str("musicbrainz:recording/rec1".into())));
        assert_eq!(set_attr(&steps[0], "media.kind"), Some(AttrValue::Str("track".into())));
        assert_eq!(set_attr(&steps[0], "media.year"), Some(AttrValue::Int(1999)));
        assert!(matches!(set_attr(&steps[0], "media.checked"), Some(AttrValue::Int(_))));
    }

    #[test]
    fn a_persons_choice_is_marked_sure() {
        let steps = steps("musicbrainz", &album_with_one_person_track(), &matching_release(), 0.3, None, &records(), true);
        assert_eq!(steps.len(), 10);
        assert_eq!(set_attr(&steps[0], "media.by"), Some(AttrValue::Str("person".into())));
        assert_eq!(set_attr(&steps[0], "media.match"), Some(AttrValue::Float(1.0)));
    }

    #[test]
    fn a_cover_is_a_block_after_the_content() {
        let steps = steps("musicbrainz", &ten_track_album(), &matching_release(), 1.0, Some("covercap"), &records(), false);
        let TxStep::Set { blocks, .. } = &steps[0] else { panic!() };
        assert_eq!(blocks.as_deref(), Some(&["content".to_string(), "covercap".to_string()][..]));
        assert_eq!(set_attr(&steps[0], "block:cover"), Some(AttrValue::Int(1)));
    }

    #[test]
    fn the_highest_score_wins() {
        let cats = vec![Fake::named("a", vec![eleven_track_deluxe()]), Fake::named("b", vec![matching_release()])];
        let (outcome, i) = decide_all(&ten_track_album(), &cats).unwrap();
        assert_eq!(i, 1);
        assert!(matches!(outcome, Outcome::Matched { score, .. } if score == 1.0));
    }

    #[test]
    fn a_tie_keeps_the_current_source() {
        let cats = vec![Fake::named("a", vec![matching_release()]), Fake::named("b", vec![matching_release()])];
        let mut album = ten_track_album();
        album.tracks.iter_mut().for_each(|t| t.source = Some("b:release/x".into()));
        assert_eq!(decide_all(&album, &cats).unwrap().1, 1);
    }

    #[test]
    fn a_tie_without_a_source_takes_the_first() {
        let cats = vec![Fake::named("a", vec![matching_release()]), Fake::named("b", vec![matching_release()])];
        assert_eq!(decide_all(&ten_track_album(), &cats).unwrap().1, 0);
    }

    #[test]
    fn a_failing_scraper_doesnt_hold_back_the_others() {
        let cats = vec![Fake::named_failing("a"), Fake::named("b", vec![eleven_track_deluxe()])];
        let (outcome, i) = decide_all(&ten_track_album(), &cats).unwrap();
        assert_eq!(i, 1);
        assert!(matches!(outcome, Outcome::Matched { score, .. } if score < SURE));
    }

    #[test]
    fn a_failure_without_any_match_is_an_error() {
        let cats = vec![Fake::named_failing("a"), Fake::named("b", vec![])];
        assert!(decide_all(&ten_track_album(), &cats).is_err());
    }

    #[test]
    fn sources_name_the_scraper() {
        let st = steps("discogs", &ten_track_album(), &matching_release(), 1.0, None, &records(), false);
        assert_eq!(set_attr(&st[0], "media.source"), Some(AttrValue::Str("discogs:release/rel-ok".into())));
        assert_eq!(set_attr(&st[0], "media.recording"), Some(AttrValue::Str("discogs:recording/rec1".into())));
        assert_eq!(source("musicbrainz", "x"), "musicbrainz:release/x");
    }

    #[test]
    fn a_whole_album_file_gets_no_tracks_title() {
        let mut a = ten_track_album();
        a.tracks.truncate(1);
        a.whole = Some(vec![]);
        let r = release("rel", 10);
        let recs: Vec<RecordView> = a.tracks.iter().map(|t| RecordView { id: t.id.clone(), attrs: vec![], blocks: vec!["c".into()] }).collect();
        let st = steps("musicbrainz", &a, &r, 0.8, None, &recs, false);
        let TxStep::Set { attrs, unset, .. } = &st[0] else { panic!() };
        assert!(!attrs.iter().any(|(k, _)| k == "media.title"));
        assert!(unset.contains(&"media.title".to_string()));
    }
}
