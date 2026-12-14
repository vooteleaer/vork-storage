//! Derived keys (ADR-0041 decisions 4 and 5): the keys a library owner's extractor
//! writes into records so views can group, order and search by them.
//!
//! Their rules are part of the record format, so they live here and are fixed by
//! test vectors (`test-vectors/derived-v1.json`). `derive` reads only the record's
//! own attributes and the optional sheet, and gives only keys in [`DERIVED_KEYS`].
//! A key whose value can't be derived is absent, never an empty string or list.

use std::collections::{BTreeMap, BTreeSet};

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

/// Derives the keys of [`DERIVED_KEYS`] from a record's attributes.
pub fn derive(attrs: &BTreeMap<String, Value>, _sheet: Option<&Sheet>) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();

    // file.* keys (Task 2) are inserted here, before sort.* and find read them.

    // `file.*` come from what was derived above, the rest from the record itself.
    let get = |out: &BTreeMap<String, Value>, key: &str| -> Option<String> {
        let v = if key.starts_with("file.") { out.get(key) } else { attrs.get(key) };
        v.and_then(text).map(String::from)
    };

    if let Some(w) = when(attrs) {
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
