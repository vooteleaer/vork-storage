//! Derived keys (ADR-0041 decisions 4 and 5): the keys a library owner's extractor
//! writes into records so views can group, order and search by them.
//!
//! Their rules are part of the record format, so they live here and are fixed by
//! test vectors (`test-vectors/derived-v1.json`). `derive` reads only the record's
//! own attributes and the optional sheet, and gives only keys in [`DERIVED_KEYS`].
//! A key whose value can't be derived is absent, never an empty string or list.
//!
//! Years: a year is a year only in 1800-2199 (`file.year` from a name's `(year)`,
//! from `audio.year` or from `when`; outside it the key's next fallback applies).
//! `audio.albumkey`'s year part comes only from the album name's `(year)` (in that
//! range), never from `audio.year`, so tracks of one album with differing year tags
//! stay one album; it is empty otherwise.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;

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

/// Lowercase, then accented letters to their base letter.
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.to_lowercase().chars() {
        match c {
            'á' | 'à' | 'â' | 'ä' | 'ā' | 'å' | 'ã' | 'ą' => out.push('a'),
            'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ę' | 'ė' => out.push('e'),
            'í' | 'ì' | 'î' | 'ï' | 'ī' | 'į' => out.push('i'),
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ō' | 'ø' => out.push('o'),
            'ú' | 'ù' | 'û' | 'ü' | 'ū' | 'ų' => out.push('u'),
            'ý' | 'ÿ' => out.push('y'),
            'š' => out.push('s'),
            'ž' => out.push('z'),
            'č' | 'ç' | 'ć' => out.push('c'),
            'ñ' | 'ń' => out.push('n'),
            'ł' => out.push('l'),
            'ß' => out.push_str("ss"),
            other => out.push(other),
        }
    }
    out
}

/// Lowercased words of 2 or more characters, split on anything not alphanumeric.
pub fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .map(String::from)
        .collect()
}

/// Sort form: trimmed, lowercased, single spaces, one leading article dropped.
pub fn sort_form(s: &str) -> String {
    let lower = s.to_lowercase();
    let joined = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    for article in ["the ", "a ", "an "] {
        if let Some(rest) = joined.strip_prefix(article) {
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    joined
}

fn text(v: &Value) -> Option<&str> {
    match v {
        Value::Str(s) => Some(s),
        Value::List(l) => l.iter().find_map(|x| match x {
            Value::Str(s) => Some(s.as_str()),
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

fn fmt_when(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<String> {
    if !(1900..=2199).contains(&y) {
        return None;
    }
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
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 59 {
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

fn file_stem(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

fn str_list(items: BTreeSet<String>) -> Value {
    Value::List(items.into_iter().map(Value::Str).collect())
}

const VIDEO: &[&str] = &["mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "wmv", "mpg", "mpeg", "ogv", "3gp"];
const AUDIO: &[&str] = &["mp3", "flac", "m4a", "ogg", "opus", "wav", "aac", "wma", "alac", "aiff", "ape", "wv"];

struct Patterns {
    episode: Regex,
    year: Regex,
    quality: Regex,
    season_dir: Regex,
    track: Regex,
    camera_file: Regex,
    uuid: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    episode: Regex::new(r"(?i)\bS(\d{1,2})\s?E(\d{1,3})(?:-?E\d{1,3})?\b").unwrap(),
    year: Regex::new(r"^(.*?)\s*\((\d{4})\)\s*$").unwrap(),
    quality: Regex::new(r"(?i)\s+(?:[\[(]?(?:WEB-?Rip|WEB-?DL|Blu-?Ray|BDRip|BRRip|HDTV|DVDRip|Remux|\d{3,4}p)\b).*$").unwrap(),
    season_dir: Regex::new(r"(?i)^(?:season\s*(\d+)|specials|s(\d+))$").unwrap(),
    track: Regex::new(r"^(?:(\d{1,2})-)?(\d{1,3})[\s._-]+(.+)$").unwrap(),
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
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let file = parts.last().copied().unwrap_or("");
    let dirs = &parts[..parts.len() - 1];
    let stem = file_stem(file);
    if stem.len() == file.len() {
        return;
    }
    let ext = file[stem.len() + 1..].to_lowercase();
    let books = dirs.first().is_some_and(|d| d.to_lowercase() == "books");
    let attr_text = |k: &str| attrs.get(k).and_then(text).map(String::from);

    if VIDEO.contains(&ext.as_str()) {
        if personal(attrs, dirs, stem) {
            put_str(out, "file.kind", "personal");
            if !(p.camera_file.is_match(stem) || p.uuid.is_match(stem)) {
                put_str(out, "file.title", stem);
            }
            put_int(out, "file.year", when.and_then(|w| w.get(..4)).and_then(|y| y.parse().ok()).and_then(valid_year));
        } else if let Some(ep) = p.episode.captures(stem) {
            put_str(out, "file.kind", "episode");
            put_int(out, "file.season", ep[1].parse().ok());
            put_int(out, "file.episode", ep[2].parse().ok());
            let series_dir = match dirs.iter().rposition(|d| p.season_dir.is_match(d)) {
                Some(i) if i > 0 => dirs[i - 1],
                _ => dirs.last().copied().unwrap_or(stem),
            };
            let (series, year) = title_year(series_dir);
            put_str(out, "file.series", series);
            put_int(out, "file.year", year);
            let after = stem[ep.get(0).unwrap().end()..].trim_start_matches([' ', '-', '.', '_']);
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
        let author = folder_author.map(String::from).or_else(|| attr_text("audio.artist"));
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
        let artist = sheet
            .and_then(|s| s.performer.clone())
            .or_else(|| attr_text("audio.albumartist"))
            .or_else(|| attr_text("audio.artist"))
            .or_else(|| if dirs.len() >= 3 { Some(dirs[dirs.len() - 2].to_string()) } else { None });
        if let Some(a) = &artist {
            put_str(out, "file.artist", a.as_str());
        }
        let album_name = sheet
            .and_then(|s| s.title.clone())
            .or_else(|| attr_text("audio.album"))
            .or_else(|| dirs.last().map(|d| d.to_string()));
        let mut year = None;
        let mut name_year = None;
        if let Some(n) = album_name {
            let (album, y) = title_year(&n);
            put_str(out, "file.album", album);
            year = y;
            name_year = y;
        }
        put_int(out, "file.year", year.or_else(|| attrs.get("audio.year").and_then(number).and_then(valid_year)));
        let tr = p.track.captures(stem);
        let title = attr_text("audio.title").or_else(|| tr.as_ref().map(|c| c[3].to_string()));
        put_str(out, "file.title", title.unwrap_or_else(|| stem.to_string()));
        put_int(out, "file.track", attrs.get("audio.track").and_then(number).or_else(|| tr.as_ref().and_then(|c| c[2].parse().ok())));
        put_int(out, "file.disc", attrs.get("audio.disc").and_then(number).or_else(|| tr.as_ref().and_then(|c| c.get(1)).and_then(|m| m.as_str().parse().ok())));
        if let Some(Value::Str(album)) = out.get("file.album") {
            let artist = match out.get("file.artist") {
                Some(Value::Str(a)) => sort_form(a),
                _ => String::new(),
            };
            let y = name_year.map(|y| y.to_string()).unwrap_or_default();
            let key = format!("{}\u{1f}{}\u{1f}{}", fold(&artist), fold(&sort_form(album)), y);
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
    if let Some(n) = name.map(|n| sort_form(&n)).and_then(non_empty) {
        out.insert("sort.name".into(), Value::Str(n));
    }
    for (src, dst) in [("file.artist", "sort.artist"), ("file.album", "sort.album")] {
        if let Some(v) = get(&out, src).map(|v| sort_form(&v)).and_then(non_empty) {
            out.insert(dst.into(), Value::Str(v));
        }
    }

    let mut found = BTreeSet::new();
    let mut sources: Vec<String> = [
        "title", "name", "given", "family", "org", "audio.title", "audio.artist",
        "audio.albumartist", "audio.album", "media.title", "media.series", "file.title",
        "file.series", "file.artist", "file.album",
    ]
    .iter()
    .filter_map(|k| get(&out, k))
    .collect();
    if let Some(Value::Str(p)) = attrs.get("path") {
        sources.push(file_stem(p).to_string());
    }
    for s in &sources {
        for w in words(s) {
            let f = fold(&w);
            if f != w {
                found.insert(f);
            }
            found.insert(w);
        }
    }
    if !found.is_empty() {
        out.insert("find".into(), str_list(found.into_iter().take(64).collect()));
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
