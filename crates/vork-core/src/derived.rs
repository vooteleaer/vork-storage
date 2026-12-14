//! Derived keys (ADR-0041 decisions 4 and 5): the keys a library owner's extractor
//! writes into records so views can group, order and search by them.
//!
//! Their rules are part of the record format, so they live here and are fixed by
//! test vectors (`test-vectors/derived-v1.json`). `derive` reads only the record's
//! own attributes and the optional sheet, and gives only keys in [`DERIVED_KEYS`].
//! A key whose value can't be derived is absent, never an empty string or list.
//! These are the v1 rules; a rule changed later is v2, never an edit of v1.
//!
//! # Reading attributes
//! - A **string** attribute is its `Str`, or the first `Str` of a `List` that isn't
//!   blank, trimmed. An empty or whitespace-only string counts as absent everywhere,
//!   so the next source applies (an empty `media.title` gives way to `file.title`,
//!   an empty `audio.albumartist` to the next artist source). The sheet's title and
//!   performer are read the same way.
//! - A **number** attribute is its `Int`, a `Float` truncated, or a `Str` that
//!   parses as an integer once trimmed (`"3/12"` is not a number).
//!
//! # Text forms
//! - [`fold`]: canonical decomposition (NFD) with every combining mark removed, then
//!   lowercase, then `ß`→`ss`, `ł`→`l`, `ø`→`o`, `ı`→`i`, `đ`→`d`, `æ`→`ae`,
//!   `œ`→`oe` (letters with no decomposition). `İzmir` folds to `izmir`.
//! - [`words`]: the text lowercased, split on every character that is neither
//!   alphanumeric nor a combining mark; words of 2 or more characters, combining
//!   marks not counted; in order, as written (not folded).
//! - [`sort_form`]: trimmed, lowercased, inner whitespace runs as one space, one
//!   leading `the `, `a ` or `an ` dropped if something follows. `sort.name` uses
//!   the same form without dropping an article (`An Nguyen` → `an nguyen`).
//!
//! # Years
//! A year is a year only in 1800-2199: `when`, `file.year` from a name's `(year)`,
//! from `audio.year` or from `when`; outside it the key's next fallback applies. A
//! name's out-of-range `(1750)` is still stripped from the title, it only gives no
//! year.
//!
//! # General keys
//! - `when` (`YYYY-MM-DDTHH:MM:SS`): from `taken` if it is a `Str` starting
//!   `YYYY-MM-DD`, then `T` or a space, then `HH:MM`, optionally `:SS` (anything
//!   after: a zone or a fraction, dropped), naming a real date and time (month 1-12,
//!   day within that month, leap years counted, hour < 24, minute and second < 60);
//!   such a `taken` is kept as written (local time, its zone dropped). Else from
//!   `taken`, else `mtime`, as a number: milliseconds above 100 000 000 000, else
//!   seconds since 1970, as UTC. Absent if nothing gives a date in 1800-2199.
//! - `sort.title`: [`sort_form`] of the first present of `media.title`,
//!   `file.title`, `audio.title`, `title`.
//! - `sort.name`: the plain form (no article dropped) of `name`, else of `given`
//!   and `family` joined by a space (either alone if one is missing).
//! - `sort.artist`, `sort.album`: [`sort_form`] of `file.artist`, `file.album`.
//! - `find`: the [`words`] of `title`, `name`, `given`, `family`, `org`,
//!   `audio.title`, `audio.artist`, `audio.albumartist`, `audio.album`,
//!   `media.title`, `media.series`, `file.title`, `file.series`, `file.artist`,
//!   `file.album` and the path's file stem, in that order, each word followed by
//!   its [`fold`]; the first 64 distinct of them are kept, then sorted.
//! - `cell.Z` (Z = 4, 8, 12, 16; `"Z/X/Y"`): the Web Mercator tile of `geo`
//!   (`[lat, lon]` as numbers, lat in -90..90, lon in -180..180; lat clamped to
//!   ±85.05).
//! - `phone.norm`: of every `Str` of `phone` and `phone:*`, its ASCII digits if
//!   there are 6 or more, the last 8. `email.norm`: of `email` and `email:*`,
//!   trimmed and lowercased, kept if it has an `@`.
//! - `derived` = [`VERSION`] on every record given any other key.
//!
//! # Paths
//! `path` is split on both `/` and `\`, empty parts dropped. A path ending in `/`
//! or `\` names no file. The file is the last part, the folders the parts before
//! it. Its extension is what follows the last `.` of the file name, unless that
//! dot is the name's first character (`.mp3` has none); its stem is what precedes
//! that dot (the whole name without an extension). `file.*` are derived only for
//! a file whose extension, lowercased, is a video (`mkv mp4 m4v avi mov webm ts
//! m2ts wmv mpg mpeg ogv 3gp`), audio (`mp3 flac m4a ogg oga opus wav aac wma alac
//! aif aiff ape wv mka dsf`) or book (`m4b`) one. `media.*` is never read for them.
//!
//! `title_year(s)`: a quality suffix (`WEBRip`, `1080p`, …) removed, trimmed, then
//! a trailing `(YYYY)` split off.
//!
//! # Videos
//! - **personal** if any of `camera`, `geo`, `immich.id` is present, the stem is a
//!   camera file name (`VID_…`, `IMG_…`, `20230501_101010`, …) or a folder is four
//!   digits starting `19` or `20`: `file.title` is the stem unless it is a camera
//!   file name or an id (UUID); `file.year` is `when`'s year.
//! - **episode** if the stem has `SxxEyy`: `file.season`, `file.episode` from it;
//!   the series is named by the folder before the last season folder (`Season 1`,
//!   `S01`, `Specials`) if that isn't the first folder; else, with no season folder,
//!   by the last folder. When no folder names it (the episode is at the library's
//!   root, or its last season folder is the first folder, whatever follows), the series
//!   is the stem's text before `SxxEyy`, trimmed of ` -._`; if that is empty, the
//!   last folder, else the stem. `file.series`, `file.year` = `title_year` of it.
//!   `file.title` = `title_year` of the stem after `SxxEyy`, leading ` -._` trimmed.
//! - **movie** otherwise: named by the stem if `title_year(stem)` finds a year or
//!   there are fewer than two folders, else by the last folder; `file.title`,
//!   `file.year` from `title_year` of that name.
//!
//! # Audiobooks
//! An `m4b`, or an audio file whose first folder is `books` (any case). With the
//! folders after `books`: none → title the stem; one and `m4b` → title the stem,
//! author that folder; one otherwise → title that folder; more → title the last,
//! author the one before. The author falls back to `audio.artist`; a title
//! starting `<author> - ` loses that prefix. `file.title`, `file.year` from
//! `title_year(title)`, `file.year` else `audio.year`; `file.artist` = author.
//!
//! # Music
//! Every other audio file. These are vork-music's rules (`core/src/lib.rs`:
//! `from_path`, `track_prefix`, `Track::of`, `Track::album_artist`,
//! `first_artist`), with the cue sheet first as vork-music's `Track::parts` has it:
//! - **Folders**: if the last folder is `cd`, `disc` or `disk` (any case) followed
//!   by digits (spaces between allowed: `CD 1`, `Disc2`), it gives the disc number
//!   and is not the album's folder. The album's folder is then the last folder, the
//!   artist's folder the one before it (two folders are enough).
//! - **Album names** (from any source) lose a trailing `(YYYY)` or `[YYYY]`, which
//!   is the name's year (when in range).
//! - `file.album`: the sheet's title, else `audio.album`, else the album folder.
//! - `file.artist` (the album's artist): the sheet's performer, else
//!   `audio.albumartist`, else the artist's folder, else the first artist
//!   `audio.artist` names (`A; B` and `A / B` → `A`), else, if there is an album,
//!   `Various Artists`.
//! - `file.year`: the album name's year, else `audio.year`.
//! - The file name: up to three digits, optionally a disc of up to two digits and
//!   `-` or `.` before them (`1-04`, `1.04`), then at least one of ` -._`, then the
//!   rest (not blank): the track, disc and title (`01-02 Death on Two Legs`; `01`
//!   alone is a title, not a track).
//! - `file.title`: `audio.title`, else the file name's title, else the stem.
//!   `file.track`: `audio.track`, else the file name's. `file.disc`: `audio.disc`,
//!   else the file name's, else the disc folder's.
//! - `audio.albumkey` (when there is an album): `fold(sort_form(file.artist))`,
//!   `fold(sort_form(file.album))` and the key's year, joined by U+001F. The key's
//!   year is the album name's year; else the album folder's year when the folder's
//!   name (with its year split off as above) folds the same (`fold(sort_form(…))`)
//!   as the album's, so tagged and untagged tracks in `Aqua (1992)/` share 1992;
//!   else empty. `audio.year` never goes into the key, so tracks of one album with
//!   differing year tags stay one album.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

use crate::record::Value;

/// The rules' version; bump it when any rule changes.
pub const VERSION: i64 = 1;

/// Every key `derive` may give, in this order.
pub const DERIVED_KEYS: &[&str] = &[
    "derived",
    "when",
    "find",
    "sort.title",
    "sort.name",
    "sort.artist",
    "sort.album",
    "file.kind",
    "file.title",
    "file.year",
    "file.series",
    "file.season",
    "file.episode",
    "file.artist",
    "file.album",
    "file.track",
    "file.disc",
    "audio.albumkey",
    "cell.4",
    "cell.8",
    "cell.12",
    "cell.16",
    "phone.norm",
    "email.norm",
];

/// A cue sheet's album-level fields (used by the music keys).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sheet {
    pub title: Option<String>,
    pub performer: Option<String>,
}

/// NFD with combining marks removed, lowercased, and the letters that don't
/// decompose to their base (see the module doc).
pub fn fold(s: &str) -> String {
    let bare: String = s.nfd().filter(|c| !is_combining_mark(*c)).collect();
    let mut out = String::with_capacity(bare.len());
    for c in bare.to_lowercase().chars() {
        match c {
            'ß' => out.push_str("ss"),
            'ł' => out.push('l'),
            'ø' => out.push('o'),
            'ı' => out.push('i'),
            'đ' => out.push('d'),
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            other => out.push(other),
        }
    }
    out
}

/// Lowercased words of 2 or more characters (combining marks not counted),
/// split on anything neither alphanumeric nor a combining mark.
pub fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || is_combining_mark(c)))
        .filter(|w| w.chars().filter(|c| !is_combining_mark(*c)).count() >= 2)
        .map(String::from)
        .collect()
}

/// Trimmed, lowercased, single spaces.
fn plain_form(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Sort form: trimmed, lowercased, single spaces, one leading article dropped.
pub fn sort_form(s: &str) -> String {
    let joined = plain_form(s);
    for article in ["the ", "a ", "an "] {
        if let Some(rest) = joined.strip_prefix(article) {
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    joined
}

/// A string as the rules read it: trimmed, blank as absent.
fn clean(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.is_empty() { None } else { Some(t) }
}

fn text(v: &Value) -> Option<&str> {
    match v {
        Value::Str(s) => clean(s),
        Value::List(l) => l.iter().find_map(|x| match x {
            Value::Str(s) => clean(s),
            _ => None,
        }),
        _ => None,
    }
}

fn number(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        Value::Float(f) if f.is_finite() => Some(f.trunc() as i64),
        Value::Str(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian (Hinnant).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn digits(b: &[u8]) -> Option<i64> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(b.iter().fold(0i64, |n, d| n * 10 + (d - b'0') as i64))
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn fmt_when(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<String> {
    valid_year(y)?;
    Some(format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}"))
}

/// `YYYY-MM-DD` then `T` or space, `HH:MM`, optional `:SS`; the rest is dropped.
fn when_from_str(s: &str) -> Option<String> {
    let b = s.trim().as_bytes();
    if b.len() < 16 || b[4] != b'-' || b[7] != b'-' || !(b[10] == b'T' || b[10] == b' ') || b[13] != b':' {
        return None;
    }
    let (y, mo, d) = (digits(&b[0..4])?, digits(&b[5..7])?, digits(&b[8..10])?);
    let (h, mi) = (digits(&b[11..13])?, digits(&b[14..16])?);
    let sec = if b.len() >= 19 && b[16] == b':' { digits(&b[17..19])? } else { 0 };
    if !(1..=12).contains(&mo) || d < 1 || d > days_in_month(y, mo) || h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    fmt_when(y, mo, d, h, mi, sec)
}

fn when_from_int(n: i64) -> Option<String> {
    let secs = if n > 100_000_000_000 { n.div_euclid(1000) } else { n };
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    fmt_when(y, mo, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

fn when(attrs: &BTreeMap<String, Value>) -> Option<String> {
    let taken = attrs.get("taken");
    if let Some(Value::Str(s)) = taken {
        if let Some(w) = when_from_str(s) {
            return Some(w);
        }
    }
    let n = taken.and_then(number).or_else(|| attrs.get("mtime").and_then(number))?;
    when_from_int(n)
}

fn cells(attrs: &BTreeMap<String, Value>, out: &mut BTreeMap<String, Value>) {
    let Some(Value::List(g)) = attrs.get("geo") else { return };
    let num = |v: &Value| match v {
        Value::Float(f) => Some(*f),
        Value::Int(i) => Some(*i as f64),
        _ => None,
    };
    let [lat, lon] = g.as_slice() else { return };
    let (Some(lat), Some(lon)) = (num(lat), num(lon)) else { return };
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return;
    }
    let phi = lat.clamp(-85.05, 85.05).to_radians();
    for z in [4u32, 8, 12, 16] {
        let n = (1u64 << z) as f64;
        let x = (((lon + 180.0) / 360.0 * n).floor()).clamp(0.0, n - 1.0) as u64;
        let ymerc = (1.0 - (phi.tan() + 1.0 / phi.cos()).ln() / std::f64::consts::PI) / 2.0 * n;
        let y = ymerc.floor().clamp(0.0, n - 1.0) as u64;
        out.insert(format!("cell.{z}"), Value::Str(format!("{z}/{x}/{y}")));
    }
}

/// A path as the rules read it (module doc, Paths).
struct FilePath<'a> {
    dirs: Vec<&'a str>,
    stem: &'a str,
    ext: Option<String>,
}

/// The one path splitter: on `/` and `\`, empty parts dropped; `None` when the
/// path names no file.
fn split_path(path: &str) -> Option<FilePath<'_>> {
    if path.ends_with(['/', '\\']) {
        return None;
    }
    let mut dirs: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let file = dirs.pop()?;
    let (stem, ext) = match file.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e.to_lowercase())),
        _ => (file, None),
    };
    Some(FilePath { dirs, stem, ext })
}

fn str_list(items: BTreeSet<String>) -> Value {
    Value::List(items.into_iter().map(Value::Str).collect())
}

const VIDEO: &[&str] = &["mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "wmv", "mpg", "mpeg", "ogv", "3gp"];
const AUDIO: &[&str] = &["mp3", "flac", "m4a", "ogg", "oga", "opus", "wav", "aac", "wma", "alac", "aif", "aiff", "ape", "wv", "mka", "dsf"];

struct Patterns {
    episode: Regex,
    year: Regex,
    album_year: Regex,
    quality: Regex,
    season_dir: Regex,
    camera_file: Regex,
    uuid: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    episode: Regex::new(r"(?i)\bS(\d{1,2})\s?E(\d{1,3})(?:-?E\d{1,3})?\b").unwrap(),
    year: Regex::new(r"^(.*?)\s*\((\d{4})\)\s*$").unwrap(),
    album_year: Regex::new(r"^(.*?)\s*[(\[]([0-9]{4})[)\]]$").unwrap(),
    quality: Regex::new(r"(?i)\s+(?:[\[(]?(?:WEB-?Rip|WEB-?DL|Blu-?Ray|BDRip|BRRip|HDTV|DVDRip|Remux|\d{3,4}p)\b).*$").unwrap(),
    season_dir: Regex::new(r"(?i)^(?:season\s*(\d+)|specials|s(\d+))$").unwrap(),
    camera_file: Regex::new(r"(?i)^(?:(?:VID|IMG|PXL|MOV|MVI|DSC|DJI|GOPR|GX\d{2}|Screen[_ ]?Recording)[_-]?\d|\d{8}[_-]\d{6})").unwrap(),
    uuid: Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap(),
});

/// A year only within 1800-2199.
fn valid_year(y: i64) -> Option<i64> {
    (1800..=2199).contains(&y).then_some(y)
}

/// `Title (2023) WEBRip-1080p` gives (`Title`, 2023): quality suffix removed,
/// then a trailing `(year)` split off.
fn title_year(s: &str) -> (String, Option<i64>) {
    let p = &*PATTERNS;
    let s = p.quality.replace(s, "").trim().to_string();
    match p.year.captures(&s) {
        Some(c) => (c[1].trim().to_string(), c[2].parse().ok().and_then(valid_year)),
        None => (s, None),
    }
}

/// An album name: trimmed, a trailing `(YYYY)` or `[YYYY]` split off (vork-music's
/// `from_path`).
fn album_year(s: &str) -> (String, Option<i64>) {
    let s = s.trim();
    match PATTERNS.album_year.captures(s) {
        Some(c) => (c[1].trim().to_string(), c[2].parse().ok().and_then(valid_year)),
        None => (s.to_string(), None),
    }
}

/// `(disc, track, title)` from the start of a music file's stem (vork-music's
/// `track_prefix`).
fn track_prefix(stem: &str) -> Option<(Option<i64>, i64, &str)> {
    let s = stem.trim_start();
    let count = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let n = count(s);
    if n == 0 || n > 3 {
        return None;
    }
    let (mut disc, mut track, mut rest) = (None, s[..n].parse().ok()?, &s[n..]);
    if n <= 2 && (rest.starts_with('-') || rest.starts_with('.')) {
        let m = count(&rest[1..]);
        if (1..=3).contains(&m) {
            disc = Some(track);
            track = rest[1..1 + m].parse().ok()?;
            rest = &rest[1 + m..];
        }
    }
    let after = rest.trim_start_matches(['-', '.', '_', ' ']);
    if after.len() == rest.len() || after.trim().is_empty() {
        return None;
    }
    Some((disc, track, after.trim()))
}

/// The first artist a tag names: `A; B` and `A / B` give `A` (vork-music's
/// `first_artist`).
fn first_artist(s: &str) -> Option<String> {
    s.replace(" / ", ";").split(';').map(str::trim).find(|a| !a.is_empty()).map(String::from)
}

/// A disc folder (`CD 1`, `disc2`, `Disk 3`): its number, if it is one.
fn disc_folder(d: &str) -> Option<Option<i64>> {
    let l = d.to_lowercase();
    let w = ["cd", "disc", "disk"].into_iter().find(|w| l.starts_with(w))?;
    let n = l[w.len()..].trim();
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| n.parse().ok())
}

fn put_str(out: &mut BTreeMap<String, Value>, key: &str, v: impl Into<String>) {
    let v = v.into();
    if !v.is_empty() {
        out.insert(key.into(), Value::Str(v));
    }
}

fn put_int(out: &mut BTreeMap<String, Value>, key: &str, v: Option<i64>) {
    if let Some(v) = v {
        out.insert(key.into(), Value::Int(v));
    }
}

/// Whether a video is the owner's own: by its attributes or by how it is named
/// and where it lies (`media.kind` is not read).
fn personal(attrs: &BTreeMap<String, Value>, dirs: &[&str], stem: &str) -> bool {
    attrs.contains_key("camera")
        || attrs.contains_key("geo")
        || attrs.contains_key("immich.id")
        || PATTERNS.camera_file.is_match(stem)
        || dirs.iter().any(|d| d.len() == 4 && (d.starts_with("19") || d.starts_with("20")) && d.bytes().all(|b| b.is_ascii_digit()))
}

/// `file.*` and `audio.albumkey`, for records whose `path` is a video, audio or audiobook file.
fn file_keys(attrs: &BTreeMap<String, Value>, sheet: Option<&Sheet>, when: Option<&str>, out: &mut BTreeMap<String, Value>) {
    let p = &*PATTERNS;
    let Some(Value::Str(path)) = attrs.get("path") else { return };
    let Some(FilePath { dirs, stem, ext }) = split_path(path) else { return };
    let Some(ext) = ext else { return };
    let dirs = dirs.as_slice();
    let books = dirs.first().is_some_and(|d| d.to_lowercase() == "books");
    let attr_text = |k: &str| attrs.get(k).and_then(text).map(String::from);

    if VIDEO.contains(&ext.as_str()) {
        if personal(attrs, dirs, stem) {
            put_str(out, "file.kind", "personal");
            if !(p.camera_file.is_match(stem) || p.uuid.is_match(stem)) {
                put_str(out, "file.title", stem.trim());
            }
            put_int(out, "file.year", when.and_then(|w| w.get(..4)).and_then(|y| y.parse().ok()).and_then(valid_year));
        } else if let Some(ep) = p.episode.captures(stem) {
            let whole = ep.get(0).unwrap();
            put_str(out, "file.kind", "episode");
            put_int(out, "file.season", ep[1].parse().ok());
            put_int(out, "file.episode", ep[2].parse().ok());
            let series_name = match dirs.iter().rposition(|d| p.season_dir.is_match(d)) {
                Some(i) if i > 0 => dirs[i - 1],
                None if !dirs.is_empty() => dirs[dirs.len() - 1],
                // No folder but a season folder names the series: the stem's text before SxxEyy.
                _ => match stem[..whole.start()].trim_matches([' ', '-', '.', '_']) {
                    "" => dirs.last().copied().unwrap_or(stem),
                    before => before,
                },
            };
            let (series, year) = title_year(series_name);
            put_str(out, "file.series", series);
            put_int(out, "file.year", year);
            let after = stem[whole.end()..].trim_start_matches([' ', '-', '.', '_']);
            put_str(out, "file.title", title_year(after).0);
        } else {
            put_str(out, "file.kind", "movie");
            let name = if dirs.len() < 2 || title_year(stem).1.is_some() { stem } else { dirs[dirs.len() - 1] };
            let (title, year) = title_year(name);
            put_str(out, "file.title", title);
            put_int(out, "file.year", year);
        }
    } else if ext == "m4b" || (AUDIO.contains(&ext.as_str()) && books) {
        put_str(out, "file.kind", "audiobook");
        let inner = &dirs[usize::from(books)..];
        let (name, folder_author) = match inner.len() {
            0 => (stem, None),
            1 if ext == "m4b" => (stem, Some(inner[0])),
            1 => (inner[0], None),
            n => (inner[n - 1], Some(inner[n - 2])),
        };
        let author = folder_author.and_then(clean).map(String::from).or_else(|| attr_text("audio.artist"));
        let name = match &author {
            Some(a) => name.strip_prefix(&format!("{a} - ")).unwrap_or(name),
            None => name,
        };
        let (title, year) = title_year(name);
        put_str(out, "file.title", title);
        put_int(out, "file.year", year.or_else(|| attrs.get("audio.year").and_then(number).and_then(valid_year)));
        if let Some(a) = author {
            put_str(out, "file.artist", a);
        }
    } else if AUDIO.contains(&ext.as_str()) {
        put_str(out, "file.kind", "music");
        // A disc folder last is not the album's folder.
        let (dirs, folder_disc) = match dirs.split_last().and_then(|(last, rest)| Some((rest, disc_folder(last)?))) {
            Some((rest, disc)) => (rest, disc),
            None => (dirs, None),
        };
        let album_folder = dirs.last().copied().and_then(clean);
        let artist_folder = if dirs.len() >= 2 { clean(dirs[dirs.len() - 2]) } else { None };
        let sheet_title = sheet.and_then(|s| s.title.as_deref()).and_then(clean).map(String::from);
        let sheet_performer = sheet.and_then(|s| s.performer.as_deref()).and_then(clean).map(String::from);

        let album = sheet_title
            .or_else(|| attr_text("audio.album"))
            .or_else(|| album_folder.map(String::from))
            .map(|n| album_year(&n))
            .filter(|(name, _)| !name.is_empty());
        let artist = sheet_performer
            .or_else(|| attr_text("audio.albumartist"))
            .or_else(|| artist_folder.map(String::from))
            .or_else(|| attr_text("audio.artist").and_then(|a| first_artist(&a)))
            .or_else(|| album.as_ref().map(|_| "Various Artists".to_string()));
        if let Some(a) = &artist {
            put_str(out, "file.artist", a.as_str());
        }
        let name_year = album.as_ref().and_then(|(_, y)| *y);
        if let Some((name, _)) = &album {
            put_str(out, "file.album", name.as_str());
        }
        put_int(out, "file.year", name_year.or_else(|| attrs.get("audio.year").and_then(number).and_then(valid_year)));

        let tr = track_prefix(stem);
        let title = attr_text("audio.title").or_else(|| tr.map(|(_, _, t)| t.to_string())).unwrap_or_else(|| stem.trim().to_string());
        put_str(out, "file.title", title);
        put_int(out, "file.track", attrs.get("audio.track").and_then(number).or(tr.map(|(_, t, _)| t)));
        put_int(out, "file.disc", attrs.get("audio.disc").and_then(number).or(tr.and_then(|(d, _, _)| d)).or(folder_disc));

        if let Some((name, _)) = &album {
            let norm = |s: &str| fold(&sort_form(s));
            let key_year = name_year.or_else(|| {
                let (folder, y) = album_year(album_folder?);
                if norm(&folder) == norm(name) { y } else { None }
            });
            let y = key_year.map(|y| y.to_string()).unwrap_or_default();
            let key = format!("{}\u{1f}{}\u{1f}{}", norm(artist.as_deref().unwrap_or("")), norm(name), y);
            out.insert("audio.albumkey".into(), Value::Str(key));
        }
    }
}

/// Derives the keys of [`DERIVED_KEYS`] from a record's attributes.
pub fn derive(attrs: &BTreeMap<String, Value>, sheet: Option<&Sheet>) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();

    let when_value = when(attrs);
    // The file.* keys come first: sort.* and find read them.
    file_keys(attrs, sheet, when_value.as_deref(), &mut out);

    // `file.*` come from what was derived above, the rest from the record itself.
    let get = |out: &BTreeMap<String, Value>, key: &str| -> Option<String> {
        let v = if key.starts_with("file.") { out.get(key) } else { attrs.get(key) };
        v.and_then(text).map(String::from)
    };

    if let Some(w) = when_value {
        out.insert("when".into(), Value::Str(w));
    }

    let non_empty = |s: String| if s.is_empty() { None } else { Some(s) };

    let title = ["media.title", "file.title", "audio.title", "title"]
        .iter()
        .find_map(|k| get(&out, k));
    if let Some(t) = title.map(|t| sort_form(&t)).and_then(non_empty) {
        out.insert("sort.title".into(), Value::Str(t));
    }

    let name = match get(&out, "name") {
        Some(n) => Some(n),
        None => {
            let parts: Vec<String> = ["given", "family"].iter().filter_map(|k| get(&out, k)).collect();
            if parts.is_empty() { None } else { Some(parts.join(" ")) }
        }
    };
    if let Some(n) = name.map(|n| plain_form(&n)).and_then(non_empty) {
        out.insert("sort.name".into(), Value::Str(n));
    }
    for (src, dst) in [("file.artist", "sort.artist"), ("file.album", "sort.album")] {
        if let Some(v) = get(&out, src).map(|v| sort_form(&v)).and_then(non_empty) {
            out.insert(dst.into(), Value::Str(v));
        }
    }

    let mut sources: Vec<String> = [
        "title", "name", "given", "family", "org", "audio.title", "audio.artist",
        "audio.albumartist", "audio.album", "media.title", "media.series", "file.title",
        "file.series", "file.artist", "file.album",
    ]
    .iter()
    .filter_map(|k| get(&out, k))
    .collect();
    if let Some(fp) = attrs.get("path").and_then(|p| if let Value::Str(p) = p { split_path(p) } else { None }) {
        sources.push(fp.stem.to_string());
    }
    // The first 64 distinct words in source order (each word, then its fold), then sorted.
    let mut found = BTreeSet::new();
    'sources: for s in &sources {
        for w in words(s) {
            let f = fold(&w);
            for x in [w, f] {
                if found.len() == 64 {
                    break 'sources;
                }
                found.insert(x);
            }
        }
    }
    if !found.is_empty() {
        out.insert("find".into(), str_list(found));
    }

    cells(attrs, &mut out);

    let mut phones = BTreeSet::new();
    let mut emails = BTreeSet::new();
    for (k, v) in attrs {
        let phone = k == "phone" || k.starts_with("phone:");
        let email = k == "email" || k.starts_with("email:");
        if !phone && !email {
            continue;
        }
        let items: Vec<&str> = match v {
            Value::Str(s) => vec![s],
            Value::List(l) => l.iter().filter_map(|x| if let Value::Str(s) = x { Some(s.as_str()) } else { None }).collect(),
            _ => vec![],
        };
        for s in items {
            if phone {
                let d: String = s.chars().filter(char::is_ascii_digit).collect();
                if d.len() >= 6 {
                    phones.insert(d[d.len() - 8.min(d.len())..].to_string());
                }
            } else {
                let e = s.trim().to_lowercase();
                if e.contains('@') {
                    emails.insert(e);
                }
            }
        }
    }
    if !phones.is_empty() {
        out.insert("phone.norm".into(), str_list(phones));
    }
    if !emails.is_empty() {
        out.insert("email.norm".into(), str_list(emails));
    }

    if !out.is_empty() {
        out.insert("derived".into(), Value::Int(VERSION));
    }
    out
}
