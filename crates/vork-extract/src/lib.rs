//! What's in a file, as attributes (ADR-0023): its media type by its bytes
//! (or its name, for text), an image's size, camera and place, a
//! recording's tags and length, a document's title, author and pages.
//! The attribute keys are the conventions of `docs/storage/07-api.md` §6.3.
//!
//! Extractors read through `Read + Seek`, so a caller can serve only the
//! parts they ask for (the head of a photo, an audio file's tags) instead of
//! the whole file.

use std::io::{BufReader, Read, Seek, SeekFrom};

use libvork::AttrValue;

/// The keys extractors write, for the extractor to take back what new
/// content no longer has: exact keys, and prefixes ending in `.` or `:`.
pub const KEYS: &[&str] = &["mime", "width", "height", "taken", "camera", "geo", "duration", "exif.", "audio.", "doc.", "cue.", "block:thumb", "block:preview"];

pub mod cue;

/// The marker of the content attributes were taken from.
pub const MARKER: &str = "extracted";

/// Which content attributes were taken from (the [`MARKER`]'s value): a
/// short hash of its read-cap (the cap itself is a key, and stays out of
/// attributes). Whoever describes content at once (a phone importing a
/// photo) writes it too, so the extractor doesn't do it again.
pub fn marker(cap: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(cap.as_bytes())[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `key` is one extractors write.
pub fn is_extracted_key(key: &str) -> bool {
    // `audio.albumkey` starts with `audio.` but is derived (ADR-0041): extraction
    // never takes it back, `derived_changes` owns it.
    !vork_core::derived::DERIVED_KEYS.contains(&key) && (key == MARKER || KEYS.iter().any(|k| if k.ends_with('.') || k.ends_with(':') { key.starts_with(k) } else { key == *k }))
}

fn to_value(v: &AttrValue) -> vork_core::record::Value {
    use vork_core::record::Value;
    match v {
        AttrValue::Null => Value::Null,
        AttrValue::Bool(b) => Value::Bool(*b),
        AttrValue::Int(i) => Value::Int(*i),
        AttrValue::Float(f) => Value::Float(*f),
        AttrValue::Str(s) => Value::Str(s.clone()),
        AttrValue::Bytes(b) => Value::Bytes(b.clone()),
        AttrValue::List(l) => Value::List(l.iter().map(to_value).collect()),
    }
}

fn from_value(v: &vork_core::record::Value) -> AttrValue {
    use vork_core::record::Value;
    match v {
        Value::Null => AttrValue::Null,
        Value::Bool(b) => AttrValue::Bool(*b),
        Value::Int(i) => AttrValue::Int(*i),
        Value::Float(f) => AttrValue::Float(*f),
        Value::Str(s) => AttrValue::Str(s.clone()),
        Value::Bytes(b) => AttrValue::Bytes(b.clone()),
        Value::List(l) => AttrValue::List(l.iter().map(from_value).collect()),
    }
}

/// What brings a record's derived keys (ADR-0041, `vork_core::derived`) up to
/// date: the keys to set (only those whose value differs, the same value again
/// would be a new library version) and the derived keys it has that it no
/// longer gets.
///
/// Who owns them: on a record with a `path` (a file) the extractor owns every
/// derived key, sets and unsets them. On a record without one (a contact, an
/// event, an imported place) apps and importers may write them themselves (the
/// map importer's `find` and `cell.*`): there it only adds a derived key the
/// record lacks, and never changes or removes one. A record derived by a newer
/// version of the rules (`derived` above [`vork_core::derived::VERSION`]) is left
/// alone: an older extractor doesn't know them.
pub fn derived_changes(attrs: &[(String, AttrValue)], sheet: Option<&vork_core::derived::Sheet>) -> (Vec<(String, AttrValue)>, Vec<String>) {
    let current = |k: &str| attrs.iter().find(|(a, _)| a == k).map(|(_, v)| v);
    if matches!(current("derived"), Some(AttrValue::Int(v)) if *v > vork_core::derived::VERSION) {
        return (Vec::new(), Vec::new());
    }
    let owned = matches!(current("path"), Some(AttrValue::Str(_)));
    let map: std::collections::BTreeMap<String, vork_core::record::Value> = attrs.iter().map(|(k, v)| (k.clone(), to_value(v))).collect();
    let derived = vork_core::derived::derive(&map, sheet);
    let mut set = Vec::new();
    for (k, v) in &derived {
        let v = from_value(v);
        let differs = match current(k) {
            None => true,
            Some(old) => owned && *old != v,
        };
        if differs {
            set.push((k.clone(), v));
        }
    }
    let unset = if owned {
        vork_core::derived::DERIVED_KEYS.iter().filter(|k| current(k).is_some() && !derived.contains_key(**k)).map(|k| k.to_string()).collect()
    } else {
        Vec::new()
    };
    (set, unset)
}

/// The library's cue sheets, from its records that have `cue.tracks`.
pub fn cue_sheets(records: &[libvork::RecordView]) -> Vec<libvork::cue::Sheet> {
    let text = |r: &libvork::RecordView, k: &str| match r.attrs.iter().find(|(a, _)| a == k) {
        Some((_, AttrValue::Str(s))) => Some(s.clone()),
        _ => None,
    };
    records
        .iter()
        .filter_map(|r| {
            let (path, tracks) = (text(r, "path")?, text(r, "cue.tracks")?);
            libvork::cue::Sheet::new(&path, text(r, "cue.title"), text(r, "cue.performer"), text(r, "cue.file"), &tracks)
        })
        .collect()
}

/// The sheet (as the derived keys read it) that describes the audio file whose
/// attributes these are, if any of `sheets` does.
pub fn derived_sheet(attrs: &[(String, AttrValue)], sheets: &[libvork::cue::Sheet]) -> Option<vork_core::derived::Sheet> {
    let get = |k: &str| attrs.iter().find(|(a, _)| a == k).map(|(_, v)| v);
    let Some(AttrValue::Str(path)) = get("path") else { return None };
    let audio = matches!(get("type"), Some(AttrValue::Str(t)) if t.starts_with("audio/")) || attrs.iter().any(|(k, _)| k.starts_with("audio."));
    if sheets.is_empty() || !audio {
        return None;
    }
    let duration = match get("duration") {
        Some(AttrValue::Int(n)) => Some(*n as f64),
        Some(AttrValue::Float(f)) => Some(*f),
        _ => None,
    };
    libvork::cue::sheet_for(path, duration, sheets).map(|s| vork_core::derived::Sheet { title: s.title.clone(), performer: s.performer.clone() })
}

/// Added to the marker of a file of this type, so files described before
/// something new was read from them are read once more: videos for their
/// recording metadata and kind, audio for its MusicBrainz IDs; videos but
/// MP4s once more for their lengths (lofty guessed them from other bytes).
pub fn reread_suffix(mime: &str, name: Option<&str>) -> &'static str {
    if is_cue(name) {
        "-c2"
    } else if matches!(mime, "video/mp4" | "video/quicktime" | "video/3gpp" | "video/x-m4v") {
        "-v2"
    } else if mime.starts_with("video/") {
        "-v3"
    } else if mime.starts_with("audio/") {
        "-a2"
    } else {
        ""
    }
}

/// A record's new blocks when a program writes its own: `own` holds the
/// content's cap first, then one per role in `own_roles`. Blocks other
/// programs named (`block:cover`, …) are kept after these, renumbered.
/// The caps and the `block:<role>` attributes to set.
pub fn merge_blocks(old: &[String], old_attrs: &[(String, AttrValue)], own: Vec<String>, own_roles: &[&str]) -> (Vec<String>, Vec<(String, AttrValue)>) {
    let mut set: Vec<(String, AttrValue)> = own_roles.iter().enumerate().take(own.len().saturating_sub(1)).map(|(i, role)| (format!("block:{role}"), AttrValue::Int(i as i64 + 1))).collect();
    let mut others: Vec<(i64, &str)> = old_attrs
        .iter()
        .filter_map(|(k, v)| {
            let role = k.strip_prefix("block:")?;
            match v {
                AttrValue::Int(i) if !own_roles.contains(&role) && *i > 0 && (*i as usize) < old.len() => Some((*i, role)),
                _ => None,
            }
        })
        .collect();
    others.sort();
    let mut caps = own;
    for (i, role) in others {
        caps.push(old[i as usize].clone());
        set.push((format!("block:{role}"), AttrValue::Int(caps.len() as i64 - 1)));
    }
    (caps, set)
}

/// What a file holds.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Extracted {
    /// A video one recorded oneself (a phone's or a camera's), not a film:
    /// the record's `media.kind = "personal"` when it says nothing yet.
    pub personal: bool,
    /// A recorder's metadata seen (a phone's or a camera's keys).
    recorded: bool,
    pub attrs: Vec<(String, AttrValue)>,
    /// `image`, `audio`, `video`, `document` or `text`: the record's `type`
    /// when it has none.
    pub kind: Option<&'static str>,
}

impl Extracted {
    fn set(&mut self, key: &str, value: AttrValue) {
        self.attrs.retain(|(k, _)| k != key);
        self.attrs.push((key.to_string(), value));
    }

    fn text(&mut self, key: &str, value: impl AsRef<str>) {
        let v = value.as_ref().trim().trim_matches('\0').trim();
        if !v.is_empty() {
            self.set(key, AttrValue::Str(v.to_string()));
        }
    }
}

/// How much of the start of a file is read to tell what it is.
const HEAD: usize = 64 << 10;

/// Everything the extractors find in `r` (`size` bytes; `name`, if known,
/// tells text formats apart). Errors in one extractor leave its attributes
/// out; they don't fail the rest.
pub fn extract<R: Read + Seek>(r: &mut R, size: u64, name: Option<&str>) -> Extracted {
    let mut out = Extracted::default();
    let mut head = vec![0u8; HEAD.min(size as usize)];
    if r.seek(SeekFrom::Start(0)).is_err() || read_full(r, &mut head).is_err() {
        return out;
    }
    // A cue sheet, in whatever encoding its ripper wrote.
    if is_cue(name) {
        if let Some(c) = cue::parse(&cue::decode(&head)) {
            out.kind = Some("text");
            out.text("mime", "application/x-cue");
            for (k, v) in cue::attrs(&c) {
                out.set(&k, v);
            }
            return out;
        }
    }
    let is_text = !head.is_empty() && std::str::from_utf8(trim_partial_utf8(&head)).is_ok();
    let mime = match infer::get(&head) {
        Some(t) => t.mime_type().to_string(),
        None if is_text => text_mime(name).into(),
        None => return out,
    };
    // Office documents, OpenDocument and EPUB are zips: what's inside says which.
    let mime = if mime == "application/zip" { package_mime(r).map(String::from).unwrap_or(mime) } else { mime };
    out.kind = kind(&mime);
    out.text("mime", &mime);
    match out.kind {
        Some("image") => image(r, &head, &mut out),
        Some("audio") => media(r, &mut out, true),
        Some("video") => {
            // Lengths only from what says them: lofty knows MP4s, and guesses
            // nonsense from other containers' bytes (as MPEG audio frames).
            match mime.as_str() {
                "video/mp4" | "video/quicktime" | "video/3gpp" | "video/x-m4v" => {
                    media(r, &mut out, false);
                    quicktime(r, size, &mut out);
                }
                "video/x-matroska" | "video/webm" => {
                    if let Some(secs) = matroska_secs(&head) {
                        out.set("duration", AttrValue::Int(secs.round() as i64));
                    }
                }
                _ => {}
            }
            if personal_video(&out, name) {
                out.personal = true;
            }
        }
        Some("document") if mime == "application/pdf" => pdf(r, &head, size, &mut out),
        Some("document") => packaged(r, &mime, &mut out),
        Some("text") if mime == "text/markdown" => {
            let text = String::from_utf8_lossy(trim_partial_utf8(&head)).into_owned();
            if let Some(t) = text.trim_start_matches('\u{feff}').lines().find_map(|l| l.strip_prefix("# ")) {
                out.text("doc.title", t);
            }
        }
        _ => {}
    }
    out
}

/// Whether a file's name ends in `.cue`.
fn is_cue(name: Option<&str>) -> bool {
    name.is_some_and(|n| n.len() > 4 && n.as_bytes()[n.len() - 4..].eq_ignore_ascii_case(b".cue"))
}

/// A text file's type by its name's extension.
fn text_mime(name: Option<&str>) -> &'static str {
    let ext = name.and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "json" => "application/json",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/yaml",
        "js" | "mjs" => "text/javascript",
        "rs" => "text/x-rust",
        "py" => "text/x-python",
        "c" | "h" => "text/x-c",
        "cpp" | "cc" | "hpp" => "text/x-c++",
        "sh" => "text/x-shellscript",
        "mu" => "text/micron",
        _ => "text/plain",
    }
}

fn kind(mime: &str) -> Option<&'static str> {
    let (top, sub) = mime.split_once('/')?;
    Some(match top {
        "image" if sub == "svg+xml" => "text",
        "image" => "image",
        "audio" => "audio",
        "video" => "video",
        "text" => "text",
        "application" if sub == "json" || sub == "xml" || sub == "toml" || sub == "yaml" => "text",
        "application"
            if sub == "pdf"
                || sub == "epub+zip"
                || sub == "rtf"
                || sub == "msword"
                || sub.starts_with("vnd.openxmlformats-officedocument")
                || sub.starts_with("vnd.oasis.opendocument")
                || sub.starts_with("vnd.ms-") =>
        {
            "document"
        }
        _ => return None,
    })
}

fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> std::io::Result<()> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    if n < buf.len() {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// The head without a UTF-8 sequence cut off at its end.
fn trim_partial_utf8(b: &[u8]) -> &[u8] {
    match std::str::from_utf8(b) {
        Err(e) if e.error_len().is_none() => &b[..e.valid_up_to()],
        _ => b,
    }
}

fn image<R: Read + Seek>(r: &mut R, head: &[u8], out: &mut Extracted) {
    if let Ok(s) = imagesize::blob_size(head) {
        out.set("width", AttrValue::Int(s.width as i64));
        out.set("height", AttrValue::Int(s.height as i64));
    }
    if r.seek(SeekFrom::Start(0)).is_err() {
        return;
    }
    let Ok(exif) = exif::Reader::new().read_from_container(&mut BufReader::new(r)) else { return };
    use exif::{In, Tag};
    let text = |tag| exif.get_field(tag, In::PRIMARY).map(|f| f.display_value().to_string().trim_matches('"').to_string());
    if let Some(t) = text(Tag::DateTimeOriginal).or_else(|| text(Tag::DateTime)) {
        out.text("taken", exif_time(&t));
    }
    let camera = [text(Tag::Make), text(Tag::Model)].into_iter().flatten().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>();
    if !camera.is_empty() {
        // "Google Pixel 7", not "Google Google Pixel 7".
        let joined = if camera.len() == 2 && camera[1].starts_with(&camera[0]) { camera[1].clone() } else { camera.join(" ") };
        out.text("camera", joined);
    }
    for (tag, key) in [
        (Tag::LensModel, "exif.lens"),
        (Tag::ExposureTime, "exif.exposure"),
        (Tag::FNumber, "exif.fnumber"),
        (Tag::PhotographicSensitivity, "exif.iso"),
        (Tag::FocalLength, "exif.focal"),
        (Tag::Software, "exif.software"),
    ] {
        if let Some(v) = text(tag) {
            out.text(key, v);
        }
    }
    if let Some(o) = exif.get_field(Tag::Orientation, In::PRIMARY).and_then(|f| f.value.get_uint(0)) {
        out.set("exif.orientation", AttrValue::Int(o as i64));
    }
    if let Some((lat, lon)) = gps(&exif) {
        out.set("geo", AttrValue::List(vec![AttrValue::Float(lat), AttrValue::Float(lon)]));
    }
}

/// `2026:07:14 18:22:05` → `2026-07-14T18:22:05`.
fn exif_time(t: &str) -> String {
    match t.split_once(' ') {
        Some((d, time)) => format!("{}T{}", d.replace(':', "-"), time),
        None => t.replace(':', "-"),
    }
}

fn gps(exif: &exif::Exif) -> Option<(f64, f64)> {
    use exif::{In, Tag, Value};
    let degrees = |tag, rf| {
        let Value::Rational(v) = &exif.get_field(tag, In::PRIMARY)?.value else { return None };
        let d = v.first()?.to_f64() + v.get(1).map_or(0.0, |m| m.to_f64() / 60.0) + v.get(2).map_or(0.0, |s| s.to_f64() / 3600.0);
        let sign = exif.get_field(rf, In::PRIMARY).map(|f| f.display_value().to_string()).is_some_and(|r| r.contains('S') || r.contains('W'));
        Some(if sign { -d } else { d })
    };
    let (lat, lon) = (degrees(Tag::GPSLatitude, Tag::GPSLatitudeRef)?, degrees(Tag::GPSLongitude, Tag::GPSLongitudeRef)?);
    (lat.is_finite() && lon.is_finite() && (lat, lon) != (0.0, 0.0)).then_some((lat, lon))
}

/// An EBML variable-size integer at `b[i..]`: (value, its length). An
/// element's ID keeps its length marker; a size doesn't.
fn vint(b: &[u8], i: usize, id: bool) -> Option<(u64, usize)> {
    let first = *b.get(i)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut v = if id { first as u64 } else { first as u64 & (0xFF >> len) };
    for k in 1..len {
        v = (v << 8) | *b.get(i + k)? as u64;
    }
    Some((v, len))
}

/// A Matroska (or WebM) file's length in seconds, from its Segment's Info
/// in the file's first bytes; None when it isn't there before the media.
fn matroska_secs(head: &[u8]) -> Option<f64> {
    let mut i = 0;
    loop {
        let (id, il) = vint(head, i, true)?;
        let (size, sl) = vint(head, i + il, false)?;
        let body = i + il + sl;
        let unknown = size == (1u64 << (7 * sl)) - 1;
        match id {
            // The Segment: its children next.
            0x1853_8067 => i = body,
            // Info: TimecodeScale (ns a tick, a millisecond unless said) and Duration (ticks).
            0x1549_A966 => {
                let stop = if unknown { head.len() } else { body.checked_add(size as usize)?.min(head.len()) };
                let (mut scale, mut ticks) = (1_000_000u64, None);
                let mut j = body;
                while j < stop {
                    let (cid, cl) = vint(head, j, true)?;
                    let (cs, csl) = vint(head, j + cl, false)?;
                    let start = j + cl + csl;
                    let data = head.get(start..start.checked_add(cs as usize)?)?;
                    match cid {
                        0x2A_D7B1 => scale = data.iter().fold(0u64, |a, x| (a << 8) | *x as u64),
                        0x4489 => {
                            ticks = match data.len() {
                                4 => Some(f32::from_be_bytes(data.try_into().ok()?) as f64),
                                8 => Some(f64::from_be_bytes(data.try_into().ok()?)),
                                _ => None,
                            }
                        }
                        _ => {}
                    }
                    j = start + cs as usize;
                }
                let secs = ticks? * scale as f64 / 1e9;
                return (secs.is_finite() && secs > 0.0).then_some(secs);
            }
            // A Cluster: the media began without an Info.
            0x1F43_B675 => return None,
            // The EBML header, SeekHead, Void, …: passed over.
            _ if unknown => return None,
            _ => i = body.checked_add(size as usize)?,
        }
    }
}

/// A recording's length, and with `tags`, its title, artist and album.
fn media<R: Read + Seek>(r: &mut R, out: &mut Extracted, tags: bool) {
    use lofty::prelude::*;
    if r.seek(SeekFrom::Start(0)).is_err() {
        return;
    }
    let Ok(probe) = lofty::probe::Probe::new(BufReader::new(r)).guess_file_type() else { return };
    let Ok(file) = probe.read() else { return };
    let secs = file.properties().duration().as_secs_f64();
    if secs > 0.0 {
        out.set("duration", AttrValue::Int(secs.round() as i64));
    }
    if !tags {
        return;
    }
    let Some(tag) = file.primary_tag().or_else(|| file.first_tag()) else { return };
    if let Some(v) = tag.title() {
        out.text("audio.title", v);
    }
    if let Some(v) = tag.artist() {
        out.text("audio.artist", v);
    }
    if let Some(v) = tag.album() {
        out.text("audio.album", v);
    }
    // The album's own artist: a compilation's tracks have each their own
    // artist but one album artist, and keep together as one album by it.
    if let Some(v) = tag.get_string(&ItemKey::AlbumArtist) {
        out.text("audio.albumartist", v);
    }
    if let Some(n) = tag.disk() {
        out.set("audio.disc", AttrValue::Int(n as i64));
    }
    if let Some(v) = tag.genre() {
        out.text("audio.genre", v);
    }
    if let Some(n) = tag.track() {
        out.set("audio.track", AttrValue::Int(n as i64));
    }
    if let Some(y) = tag.get_string(&ItemKey::Year).or_else(|| tag.get_string(&ItemKey::RecordingDate)).and_then(|d| d.get(..4)?.parse::<i64>().ok()) {
        out.set("audio.year", AttrValue::Int(y));
    }
    if let Some(v) = tag.get_string(&ItemKey::MusicBrainzReleaseId) {
        out.text("audio.mb.release", v);
    }
    if let Some(v) = tag.get_string(&ItemKey::MusicBrainzRecordingId) {
        out.text("audio.mb.recording", v);
    }
}

/// The largest `moov` read: a long recording's sample tables can be big,
/// but the metadata wanted is a few bytes of it.
const MAX_MOOV: u64 = 32 << 20;

/// An MP4/QuickTime video's recording time, camera and place: from the
/// `moov` box (read alone, wherever it is in the file): `mvhd`'s creation
/// time, `udta`'s `©xyz`/`©mak`/`©mod` (Android, Samsung, older Apple) and
/// `meta`'s `keys` + `ilst` (`com.apple.quicktime.*`, `com.android.*`).
fn quicktime<R: Read + Seek>(r: &mut R, size: u64, out: &mut Extracted) {
    let Some(moov) = find_box(r, 0, size, b"moov").and_then(|(start, len)| {
        if len > MAX_MOOV {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        (r.seek(SeekFrom::Start(start)).is_ok() && read_full(r, &mut buf).is_ok()).then_some(buf)
    }) else {
        return;
    };
    let mut meta = Meta::default();
    for (kind, body) in boxes(&moov) {
        match kind {
            b"mvhd" => meta.created = mvhd_time(body),
            b"udta" => udta(body, &mut meta),
            b"meta" => meta_keys(body, &mut meta),
            _ => {}
        }
    }
    let taken = meta.keys.iter().find(|(k, _)| k == "com.apple.quicktime.creationdate").map(|(_, v)| iso_local(v)).or(meta.created);
    if let Some(t) = taken {
        out.text("taken", t);
    }
    let key = |name: &str| meta.keys.iter().find(|(k, _)| k == name).map(|(_, v)| v.trim().to_string()).filter(|v| !v.is_empty());
    let make = key("com.apple.quicktime.make").or_else(|| key("com.android.manufacturer")).or(meta.make.clone());
    let model = key("com.apple.quicktime.model").or_else(|| key("com.android.model")).or(meta.model.clone());
    let camera: Vec<String> = [make, model].into_iter().flatten().collect();
    if !camera.is_empty() {
        let joined = if camera.len() == 2 && camera[1].starts_with(&camera[0]) { camera[1].clone() } else { camera.join(" ") };
        out.text("camera", joined);
    }
    if let Some((lat, lon)) = key("com.apple.quicktime.location.ISO6709").or(meta.xyz.clone()).as_deref().and_then(iso6709) {
        out.set("geo", AttrValue::List(vec![AttrValue::Float(lat), AttrValue::Float(lon)]));
    }
    // Written by phones' and cameras' recorders, never by an encoder.
    out.recorded = meta.keys.iter().any(|(k, _)| k.starts_with("com.apple.quicktime.") || k.starts_with("com.android.")) || meta.xyz.is_some() || meta.make.is_some();
}

#[derive(Default)]
struct Meta {
    created: Option<String>,
    xyz: Option<String>,
    make: Option<String>,
    model: Option<String>,
    keys: Vec<(String, String)>,
}

/// The first top-level box of type `want` in `[from, end)`: its body's
/// offset and length, read box header by box header.
fn find_box<R: Read + Seek>(r: &mut R, mut at: u64, end: u64, want: &[u8; 4]) -> Option<(u64, u64)> {
    while at + 8 <= end {
        r.seek(SeekFrom::Start(at)).ok()?;
        let mut h = [0u8; 16];
        read_full(r, &mut h[..8]).ok()?;
        let mut len = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        let mut header = 8;
        if len == 1 {
            read_full(r, &mut h[8..16]).ok()?;
            len = u64::from_be_bytes(h[8..16].try_into().unwrap());
            header = 16;
        } else if len == 0 {
            len = end - at;
        }
        if len < header {
            return None;
        }
        if &h[4..8] == want {
            return Some((at + header, len - header));
        }
        at = at.checked_add(len)?;
    }
    None
}

/// The boxes in `buf`, as (type, body).
fn boxes(buf: &[u8]) -> impl Iterator<Item = (&[u8; 4], &[u8])> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let h = buf.get(at..at + 8)?;
        let mut len = u32::from_be_bytes(h[..4].try_into().unwrap()) as usize;
        let mut header = 8;
        if len == 1 {
            len = u64::from_be_bytes(buf.get(at + 8..at + 16)?.try_into().unwrap()) as usize;
            header = 16;
        } else if len == 0 {
            len = buf.len() - at;
        }
        if len < header || at + len > buf.len() {
            return None;
        }
        let kind: &[u8; 4] = h[4..8].try_into().unwrap();
        let body = &buf[at + header..at + len];
        at += len;
        Some((kind, body))
    })
}

/// `mvhd`'s creation time (seconds since 1904, UTC), when it's set.
fn mvhd_time(b: &[u8]) -> Option<String> {
    let secs = match *b.first()? {
        0 => u32::from_be_bytes(b.get(4..8)?.try_into().ok()?) as i64,
        1 => u64::from_be_bytes(b.get(4..12)?.try_into().ok()?) as i64,
        _ => return None,
    };
    let unix = secs - 2_082_844_800;
    // Unset (0) or nonsense: left out. 2001 and later only.
    (unix > 978_307_200 && unix < 4_102_444_800).then(|| utc_iso(unix))
}

/// `2026-07-14T18:22:05` from seconds since 1970.
fn utc_iso(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", rem / 3600, rem / 60 % 60, rem % 60)
}

/// `2026-07-14T18:22:05+0300` → `2026-07-14T18:22:05` (the local time, as
/// a photo's EXIF time is).
fn iso_local(t: &str) -> String {
    t.trim().chars().take(19).collect()
}

/// `udta`'s QuickTime text atoms: a 16-bit length, a language, the text.
fn udta(b: &[u8], meta: &mut Meta) {
    for (kind, body) in boxes(b) {
        let text = || {
            let len = u16::from_be_bytes(body.get(..2)?.try_into().ok()?) as usize;
            let s = String::from_utf8_lossy(body.get(4..4 + len)?).trim_matches(char::from(0)).trim().to_string();
            (!s.is_empty()).then_some(s)
        };
        match kind {
            b"\xa9xyz" => meta.xyz = text(),
            b"\xa9mak" => meta.make = text(),
            b"\xa9mod" => meta.model = text(),
            b"meta" => meta_keys(body, meta),
            _ => {}
        }
    }
}

/// A `meta` box's `keys` and `ilst`: names, then values by the names'
/// 1-based indexes. Apple's `meta` is a full box (4 bytes of version and
/// flags first); QuickTime's isn't.
fn meta_keys(b: &[u8], meta: &mut Meta) {
    let body = if b.get(4..8) == Some(b"hdlr") || b.get(4..8) == Some(b"keys") { b } else { b.get(4..).unwrap_or_default() };
    let mut names = Vec::new();
    for (kind, inner) in boxes(body) {
        if kind == b"keys" {
            // Version and flags, a count, then (size, namespace, name) each.
            let mut at = 8;
            while let Some(h) = inner.get(at..at + 8) {
                let len = u32::from_be_bytes(h[..4].try_into().unwrap()) as usize;
                let Some(name) = (len >= 8).then(|| inner.get(at + 8..at + len)).flatten() else { break };
                names.push(String::from_utf8_lossy(name).into_owned());
                at += len;
            }
        }
    }
    for (kind, inner) in boxes(body) {
        if kind != b"ilst" {
            continue;
        }
        for (index, item) in boxes(inner) {
            let i = u32::from_be_bytes(*index) as usize;
            let Some(name) = i.checked_sub(1).and_then(|i| names.get(i)) else { continue };
            for (dk, data) in boxes(item) {
                // `data`: type (1 = UTF-8), locale, value.
                if dk == b"data" && data.get(..4) == Some(&[0, 0, 0, 1]) {
                    if let Some(v) = data.get(8..) {
                        meta.keys.push((name.clone(), String::from_utf8_lossy(v).into_owned()));
                    }
                }
            }
        }
    }
}

/// ISO 6709 `+59.4370+024.7536+036.000/` → (59.437, 24.7536).
fn iso6709(s: &str) -> Option<(f64, f64)> {
    let s = s.trim();
    let starts: Vec<usize> = s.char_indices().filter(|(_, c)| *c == '+' || *c == '-').map(|(i, _)| i).collect();
    let field = |n: usize| -> Option<f64> {
        let a = *starts.get(n)?;
        let b = starts.get(n + 1).copied().unwrap_or_else(|| s.find('/').unwrap_or(s.len()));
        s.get(a..b)?.parse().ok()
    };
    let (lat, lon) = (field(0)?, field(1)?);
    ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) && (lat, lon) != (0.0, 0.0)).then_some((lat, lon))
}

/// Whether a video is one's own recording: a recorder's metadata in it,
/// or a phone's or camera's file name (`VID_20231201_123456.mp4`,
/// `PXL_…`, `20231201_123456.mp4`, `MVI_1234.MOV`).
fn personal_video(out: &Extracted, name: Option<&str>) -> bool {
    if out.recorded || out.attrs.iter().any(|(k, _)| k == "camera" || k == "geo") {
        return true;
    }
    let Some(name) = name else { return false };
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    let upper = stem.to_ascii_uppercase();
    if ["VID_", "VID-", "PXL_", "IMG_", "MVI_", "MOV_", "DSC_", "GOPR", "GX0", "DJI_", "SCREEN_RECORDING", "SCREENRECORD"].iter().any(|p| upper.starts_with(p)) {
        return true;
    }
    // `20231201_123456` (Samsung and others).
    let b = stem.as_bytes();
    b.len() >= 15 && b[..8].iter().all(u8::is_ascii_digit) && (b[8] == b'_' || b[8] == b'-') && b[9..15].iter().all(u8::is_ascii_digit)
}

/// A PDF's title, author and page count: from its document information
/// (or XMP) near the start or the end, where it usually is; a compressed
/// one may hide them, and then they're left out.
fn pdf<R: Read + Seek>(r: &mut R, head: &[u8], size: u64, out: &mut Extracted) {
    let mut text = head.to_vec();
    let tail_len = HEAD.min(size as usize);
    if size > head.len() as u64 && r.seek(SeekFrom::Start(size - tail_len as u64)).is_ok() {
        let mut tail = vec![0u8; tail_len];
        if read_full(r, &mut tail).is_ok() {
            text.extend_from_slice(&tail);
        }
    }
    for (key, name, xmp_tag) in [("doc.title", "/Title", "dc:title"), ("doc.author", "/Author", "dc:creator")] {
        if let Some(v) = pdf_string(&text, name.as_bytes()).or_else(|| xml_text(&String::from_utf8_lossy(&text), xmp_tag)) {
            out.text(key, v);
        }
    }
    // The page tree's root has the largest /Count.
    let pages = find_all(&text, b"/Count")
        .filter_map(|i| {
            let digits: String = text[i + 6..].iter().skip_while(|b| b.is_ascii_whitespace()).take_while(|b| b.is_ascii_digit()).map(|&b| b as char).collect();
            digits.parse::<i64>().ok()
        })
        .max();
    if let Some(n) = pages.filter(|n| *n > 0) {
        out.set("doc.pages", AttrValue::Int(n));
    }
}

fn find_all<'a>(hay: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    hay.windows(needle.len()).enumerate().filter(move |(_, w)| *w == needle).map(|(i, _)| i)
}

/// `/Title (Boat repairs)` or `/Title <FEFF…>` → the string.
fn pdf_string(text: &[u8], name: &[u8]) -> Option<String> {
    for i in find_all(text, name) {
        let rest = &text[i + name.len()..];
        let Some(start) = rest.iter().position(|b| !b.is_ascii_whitespace()) else { continue };
        let rest = &rest[start..];
        let bytes = match rest.first() {
            Some(b'(') => {
                let (mut out, mut depth, mut esc) = (Vec::new(), 0, false);
                for &b in &rest[1..] {
                    if esc {
                        out.push(if b == b'n' { b'\n' } else { b });
                        esc = false;
                        continue;
                    }
                    match b {
                        b'\\' => esc = true,
                        b'(' => {
                            depth += 1;
                            out.push(b)
                        }
                        b')' if depth == 0 => break,
                        b')' => {
                            depth -= 1;
                            out.push(b)
                        }
                        b => out.push(b),
                    }
                }
                out
            }
            Some(b'<') if rest.get(1) != Some(&b'<') => {
                let Some(end) = rest.iter().position(|&b| b == b'>') else { continue };
                let hex: Vec<u8> = rest[1..end].iter().copied().filter(|b| b.is_ascii_hexdigit()).collect();
                hex.chunks(2).filter_map(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()).collect()
            }
            _ => continue,
        };
        let s = match bytes.strip_prefix(&[0xfe, 0xff]) {
            Some(utf16) => String::from_utf16_lossy(&utf16.chunks(2).map(|c| u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])).collect::<Vec<_>>()),
            None => bytes.iter().map(|&b| b as char).collect(),
        };
        if !s.trim().is_empty() {
            return Some(s);
        }
    }
    None
}

/// The text inside XML element `tag` (`<dc:title><rdf:Alt><rdf:li>Boat</rdf:li>…`: "Boat").
fn xml_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let mut from = 0;
    let after = loop {
        let start = from + xml[from..].find(&open)?;
        let after = &xml[start + open.len()..];
        if after.starts_with(['>', ' ', '\n', '\t', '\r']) {
            break after;
        }
        from = start + open.len();
    };
    let body_start = after.find('>')? + 1;
    let close = format!("</{tag}>");
    let body = &after[body_start..body_start + after[body_start..].find(&close)?];
    // Inner elements (rdf:Alt, rdf:li) are skipped: the text between them.
    let mut text = String::new();
    let mut in_tag = false;
    for c in body.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => text.push(c),
            _ => {}
        }
    }
    let text = text.trim().replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&");
    (!text.is_empty()).then_some(text)
}

/// A zip package's own type: OpenDocument and EPUB name it in their
/// `mimetype` part; Office Open XML by its folders.
fn package_mime<R: Read + Seek>(r: &mut R) -> Option<&'static str> {
    r.seek(SeekFrom::Start(0)).ok()?;
    let mut zip = zip::ZipArchive::new(BufReader::new(r)).ok()?;
    if let Ok(f) = zip.by_name("mimetype") {
        let mut m = String::new();
        f.take(200).read_to_string(&mut m).ok()?;
        return [
            "application/epub+zip",
            "application/vnd.oasis.opendocument.text",
            "application/vnd.oasis.opendocument.spreadsheet",
            "application/vnd.oasis.opendocument.presentation",
            "application/vnd.oasis.opendocument.graphics",
        ]
        .into_iter()
        .find(|known| m.trim() == *known);
    }
    let has = |prefix: &str| zip.file_names().any(|n| n.starts_with(prefix));
    if has("word/") {
        Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
    } else if has("xl/") {
        Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
    } else if has("ppt/") {
        Some("application/vnd.openxmlformats-officedocument.presentationml.presentation")
    } else {
        None
    }
}

/// Office Open XML, OpenDocument and EPUB: zip packages with the document's
/// properties in a known part (read from the zip's directory at the end,
/// then that part alone).
fn packaged<R: Read + Seek>(r: &mut R, mime: &str, out: &mut Extracted) {
    if r.seek(SeekFrom::Start(0)).is_err() {
        return;
    }
    let Ok(mut zip) = zip::ZipArchive::new(BufReader::new(r)) else { return };
    let mut part = |name: &str| -> Option<String> {
        let f = zip.by_name(name).ok()?;
        let mut s = String::new();
        f.take(1 << 20).read_to_string(&mut s).ok()?;
        Some(s)
    };
    let (title, author, pages) = if mime.starts_with("application/vnd.openxmlformats-officedocument") {
        let core = part("docProps/core.xml").unwrap_or_default();
        let app = part("docProps/app.xml").unwrap_or_default();
        (xml_text(&core, "dc:title"), xml_text(&core, "dc:creator"), xml_text(&app, "Pages").or_else(|| xml_text(&app, "Slides")))
    } else if mime.starts_with("application/vnd.oasis.opendocument") {
        let meta = part("meta.xml").unwrap_or_default();
        let pages = meta.split("meta:page-count=\"").nth(1).and_then(|r| r.split('"').next()).map(String::from);
        (xml_text(&meta, "dc:title"), xml_text(&meta, "meta:initial-creator").or_else(|| xml_text(&meta, "dc:creator")), pages)
    } else if mime == "application/epub+zip" {
        let opf_path = part("META-INF/container.xml").and_then(|c| c.split("full-path=\"").nth(1).and_then(|r| r.split('"').next()).map(String::from));
        let opf = opf_path.and_then(|p| part(&p)).unwrap_or_default();
        (xml_text(&opf, "dc:title"), xml_text(&opf, "dc:creator"), None)
    } else {
        return;
    };
    if let Some(t) = title {
        out.text("doc.title", t);
    }
    if let Some(a) = author {
        out.text("doc.author", a);
    }
    if let Some(n) = pages.and_then(|n| n.trim().parse().ok()) {
        out.set("doc.pages", AttrValue::Int(n));
    }
}

/// Whether `ffmpeg` is on the PATH (asked once): video frames need it.
pub fn ffmpeg_available() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        std::process::Command::new(ffmpeg())
            .arg("-version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// ffmpeg: `VORK_FFMPEG`, else one beside this program (a container's
/// programs folder), else the one on `PATH`.
fn ffmpeg() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("VORK_FFMPEG") {
        return p.into();
    }
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(name))).filter(|p| p.is_file()).unwrap_or_else(|| name.into())
}

/// The demuxers ffmpeg may use for a video: no playlists (HLS, concat), so
/// a file can't make it read anything but itself.
const VIDEO_FORMATS: &str = "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,mpegts,flv,asf,mpeg,mpegps,ogg,mxf,h264,hevc,m4v";

/// A frame of the video in `path` as JPEG, for its thumbnails (ADR-0026).
pub fn video_frame(path: &std::path::Path, secs: Option<i64>) -> Option<Vec<u8>> {
    frame_at(&path.to_string_lossy(), "file", secs)
}

/// A frame of the video `r` (`size` bytes) as JPEG, for its thumbnails
/// (ADR-0026), without copying it anywhere: ffmpeg reads it from a server
/// on 127.0.0.1 that serves `r` by ranges, so only the parts it needs (the
/// index, the frames around one point) are read; a film of 12 GB as well.
/// `secs`, the video's length, picks the point: a tenth in, past a film's
/// opening titles (the first frame is often black). None without ffmpeg,
/// or if it can't decode the video.
pub fn video_frame_from<R: Read + Seek>(r: &mut R, size: u64, secs: Option<i64>) -> Option<Vec<u8>> {
    use std::net::TcpListener;
    if !ffmpeg_available() {
        return None;
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
    listener.set_nonblocking(true).ok()?;
    // Only ffmpeg, which is told it, asks for this path.
    let token = {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(size);
        format!("{:016x}", h.finish())
    };
    let url = format!("http://127.0.0.1:{}/{token}", listener.local_addr().ok()?.port());
    for at in seek_points(secs) {
        let mut child = ffmpeg_command(&url, "http,tcp", &at).stdout(std::process::Stdio::piped()).spawn().ok()?;
        let mut stdout = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = stdout.read_to_end(&mut v);
            v
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        // One response at a time: ffmpeg opens a new connection when it
        // seeks (to a moov at the end) before closing the old one, so a new
        // one replaces the one being sent.
        let mut active: Option<Sending> = None;
        let ok = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) if std::time::Instant::now() > deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                Ok(None) => {}
                Err(_) => break false,
            }
            let mut busy = false;
            match listener.accept() {
                Ok((stream, _)) => {
                    busy = true;
                    active = start_response(stream, r, size, &token);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {}
            }
            if let Some(a) = active.as_mut() {
                match a.step(r) {
                    Step::Sent => busy = true,
                    Step::Waiting => {}
                    Step::Done => active = None,
                }
            }
            if !busy {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        drop(active);
        let out = reader.join().unwrap_or_default();
        if ok && out.starts_with(&[0xFF, 0xD8]) {
            return Some(out);
        }
    }
    None
}

/// Where to take a frame: a tenth in (at most five minutes) for a longer
/// video, one second in for a short one, the first frame last.
fn seek_points(secs: Option<i64>) -> Vec<String> {
    let mut at = Vec::new();
    if let Some(s) = secs.filter(|s| *s >= 60) {
        at.push((s / 10).min(300).to_string());
    }
    at.push("1".into());
    at.push("0".into());
    at
}

fn ffmpeg_command(input: &str, protocols: &str, at: &str) -> std::process::Command {
    let mut c = std::process::Command::new(ffmpeg());
    c.args(["-nostdin", "-v", "error", "-protocol_whitelist", protocols, "-format_whitelist", VIDEO_FORMATS, "-ss", at, "-i", input])
        .args(["-frames:v", "1", "-vf", "scale='min(1600,iw)':-2", "-f", "image2pipe", "-vcodec", "mjpeg", "pipe:1"])
        .stdin(std::process::Stdio::null());
    if std::env::var_os("VORK_EXTRACT_DEBUG").is_none() {
        c.stderr(std::process::Stdio::null());
    }
    c
}

fn frame_at(input: &str, protocols: &str, secs: Option<i64>) -> Option<Vec<u8>> {
    if !ffmpeg_available() {
        return None;
    }
    for at in seek_points(secs) {
        let out = ffmpeg_command(input, protocols, &at).output().ok()?;
        if out.status.success() && out.stdout.starts_with(&[0xFF, 0xD8]) {
            return Some(out.stdout);
        }
    }
    None
}

/// A response being sent: the body's next bytes, read from the video as
/// the socket takes them.
struct Sending {
    stream: std::net::TcpStream,
    pos: u64,
    left: u64,
    buf: Vec<u8>,
    off: usize,
}

enum Step {
    Sent,
    Waiting,
    Done,
}

impl Sending {
    fn step<R: Read + Seek>(&mut self, r: &mut R) -> Step {
        use std::io::Write;
        if self.off == self.buf.len() {
            if self.left == 0 {
                return Step::Done;
            }
            let want = self.left.min(256 << 10) as usize;
            self.buf.resize(want, 0);
            if r.seek(SeekFrom::Start(self.pos)).is_err() {
                return Step::Done;
            }
            match r.read(&mut self.buf) {
                Ok(0) | Err(_) => return Step::Done,
                Ok(n) => {
                    self.buf.truncate(n);
                    self.off = 0;
                    self.pos += n as u64;
                    self.left -= n as u64;
                }
            }
        }
        match self.stream.write(&self.buf[self.off..]) {
            Ok(0) => Step::Done,
            Ok(n) => {
                self.off += n;
                Step::Sent
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Step::Waiting,
            Err(_) => Step::Done,
        }
    }
}

/// Reads one HTTP request of ffmpeg's (`GET`/`HEAD`, an optional `Range`),
/// answers its head, and returns the body to send, if any.
fn start_response<R: Read + Seek>(mut stream: std::net::TcpStream, _r: &mut R, size: u64, token: &str) -> Option<Sending> {
    use std::io::Write;
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
    let mut req = Vec::new();
    let mut byte = [0u8; 1];
    while !req.ends_with(b"\r\n\r\n") && req.len() < 8192 {
        match stream.read(&mut byte) {
            Ok(1) => req.push(byte[0]),
            _ => return None,
        }
    }
    let req = String::from_utf8_lossy(&req);
    let mut lines = req.lines();
    let first: Vec<&str> = lines.next().unwrap_or_default().split_whitespace().collect();
    let (method, path) = (first.first().copied().unwrap_or(""), first.get(1).copied().unwrap_or(""));
    if path.trim_start_matches('/') != token || !(method == "GET" || method == "HEAD") {
        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return None;
    }
    let range = lines.find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("range").then(|| v.trim().to_string())
    });
    let last = size.saturating_sub(1);
    let (start, end) = match range.as_deref().and_then(|v| v.strip_prefix("bytes=")).and_then(|v| v.split_once('-')) {
        Some((a, b)) => (a.parse().unwrap_or(0), b.parse().map(|b: u64| b.min(last)).unwrap_or(last)),
        None => (0, last),
    };
    if start >= size || end < start {
        let _ = write!(stream, "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return None;
    }
    let len = end + 1 - start;
    let head = if range.is_some() {
        format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{size}\r\n")
    } else {
        "HTTP/1.1 200 OK\r\n".to_string()
    };
    if write!(stream, "{head}Accept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n").is_err() || method == "HEAD" {
        return None;
    }
    stream.set_nonblocking(true).ok()?;
    Some(Sending { stream, pos: start, left: len, buf: Vec::new(), off: 0 })
}

/// The thumbnail sizes (ADR-0026): the longest side in pixels.
pub const THUMB_PX: u32 = 320;
pub const PREVIEW_PX: u32 = 1600;

/// A picture's thumbnail and preview (ADR-0026), JPEG, turned the way its
/// EXIF `orientation` says (1–8). None if it can't be decoded. A picture
/// already smaller than a size gets no larger.
pub fn thumbnails(bytes: &[u8], orientation: Option<i64>) -> Option<(Vec<u8>, Vec<u8>)> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = match orientation {
        Some(2) => img.fliph(),
        Some(3) => img.rotate180(),
        Some(4) => img.flipv(),
        Some(5) => img.rotate90().fliph(),
        Some(6) => img.rotate90(),
        Some(7) => img.rotate270().fliph(),
        Some(8) => img.rotate270(),
        _ => img,
    };
    let jpeg = |px: u32| -> Option<Vec<u8>> {
        let small = if img.width().max(img.height()) > px { img.thumbnail(px, px) } else { img.clone() };
        let mut out = Vec::new();
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82);
        small.to_rgb8().write_with_encoder(enc).ok()?;
        Some(out)
    };
    Some((jpeg(THUMB_PX)?, jpeg(PREVIEW_PX)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn other_programs_blocks_are_kept() {
        let old = vec!["content".into(), "thumb0".into(), "prev0".into(), "cover".into()];
        let attrs = vec![("block:thumb".into(), AttrValue::Int(1)), ("block:preview".into(), AttrValue::Int(2)), ("block:cover".into(), AttrValue::Int(3))];
        let (caps, set) = merge_blocks(&old, &attrs, vec!["content".into(), "thumb1".into(), "prev1".into()], &["thumb", "preview"]);
        assert_eq!(caps, vec!["content", "thumb1", "prev1", "cover"]);
        assert!(set.contains(&("block:cover".into(), AttrValue::Int(3))));
        assert!(set.contains(&("block:thumb".into(), AttrValue::Int(1))));
    }

    #[test]
    fn a_cover_added_before_thumbnails_moves_after_them() {
        let old = vec!["content".into(), "cover".into()];
        let attrs = vec![("block:cover".into(), AttrValue::Int(1))];
        let (caps, set) = merge_blocks(&old, &attrs, vec!["content".into(), "t".into(), "p".into()], &["thumb", "preview"]);
        assert_eq!(caps, vec!["content", "t", "p", "cover"]);
        assert!(set.contains(&("block:cover".into(), AttrValue::Int(3))));
    }

    #[test]
    fn videos_and_audio_are_read_again_once() {
        assert_eq!(reread_suffix("video/mp4", None), "-v2");
        // Lengths lofty guessed from other containers: read once more.
        assert_eq!(reread_suffix("video/x-matroska", None), "-v3");
        assert_eq!(reread_suffix("video/webm", None), "-v3");
        assert_eq!(reread_suffix("video/x-msvideo", None), "-v3");
        assert_eq!(reread_suffix("video/quicktime", None), "-v2");
        assert_eq!(reread_suffix("audio/flac", None), "-a2");
        assert_eq!(reread_suffix("image/jpeg", None), "");
    }

    fn s(v: &str) -> AttrValue {
        AttrValue::Str(v.into())
    }

    fn kv(k: &str, v: AttrValue) -> (String, AttrValue) {
        (k.into(), v)
    }

    #[test]
    fn derived_changes_sets_only_what_differs() {
        // `when` is right already; `file.title` is wrong.
        let attrs = vec![kv("path", s("/Movies/Heat (1995)/Heat (1995).mkv")), kv("mtime", AttrValue::Int(0)), kv("when", s("1970-01-01T00:00:00")), kv("file.title", s("Wrong"))];
        let (set, unset) = derived_changes(&attrs, None);
        assert!(set.iter().any(|(k, v)| k == "file.title" && *v == s("Heat")), "{set:?}");
        assert!(!set.iter().any(|(k, _)| k == "when"), "{set:?}");
        assert!(unset.is_empty(), "{unset:?}");
        // Applying the changes leaves nothing more to do.
        let mut after: Vec<_> = attrs.iter().filter(|(k, _)| !set.iter().any(|(s, _)| s == k)).cloned().collect();
        after.extend(set);
        let (set, unset) = derived_changes(&after, None);
        assert!(set.is_empty() && unset.is_empty(), "{set:?} {unset:?}");
    }

    #[test]
    fn derived_changes_unsets_what_went() {
        let attrs = vec![kv("path", s("/p/a.txt")), kv("cell.12", s("12/1/1")), kv("cell.4", s("4/1/1")), kv("title", s("x"))];
        let (_, unset) = derived_changes(&attrs, None);
        assert!(unset.contains(&"cell.12".to_string()) && unset.contains(&"cell.4".to_string()), "{unset:?}");
        assert!(!unset.contains(&"title".to_string()));
    }

    #[test]
    fn records_without_path_only_gain_absent_derived_keys() {
        // A place an importer wrote: its own `find` (prefixes) and `cell.12` stay exactly.
        let find = AttrValue::List(vec![s("ta"), s("tal"), s("tallinn")]);
        let attrs = vec![kv("title", s("Tallinn Old Town")), kv("find", find.clone()), kv("cell.12", s("12/1/1")), kv("phone.norm", AttrValue::List(vec![s("1")]))];
        let (set, unset) = derived_changes(&attrs, None);
        assert!(unset.is_empty(), "{unset:?}");
        assert!(!set.iter().any(|(k, _)| k == "find" || k == "cell.12" || k == "phone.norm"), "{set:?}");
        assert!(set.iter().any(|(k, v)| k == "sort.title" && *v == s("tallinn old town")), "{set:?}");
        assert!(set.iter().any(|(k, v)| k == "derived" && *v == AttrValue::Int(1)), "{set:?}");
    }

    #[test]
    fn records_with_path_have_their_find_recomputed() {
        let attrs = vec![kv("path", s("/Movies/Heat.mkv")), kv("find", AttrValue::List(vec![s("ta")]))];
        let (set, _) = derived_changes(&attrs, None);
        assert!(set.iter().any(|(k, v)| k == "find" && *v == AttrValue::List(vec![s("heat")])), "{set:?}");
    }

    #[test]
    fn records_derived_by_a_newer_version_are_left_alone() {
        let attrs = vec![kv("path", s("/Movies/Heat.mkv")), kv("derived", AttrValue::Int(vork_core::derived::VERSION + 1)), kv("file.title", s("Other")), kv("cell.4", s("4/1/1"))];
        let (set, unset) = derived_changes(&attrs, None);
        assert!(set.is_empty() && unset.is_empty(), "{set:?} {unset:?}");
    }

    #[test]
    fn extraction_keeps_derived_keys() {
        assert!(!is_extracted_key("audio.albumkey"));
        assert!(is_extracted_key("audio.artist"));
        for k in vork_core::derived::DERIVED_KEYS {
            assert!(!is_extracted_key(k), "{k}");
        }
    }

    #[test]
    fn other_programs_block_names_are_not_the_extractors() {
        assert!(is_extracted_key("block:thumb"));
        assert!(is_extracted_key("block:preview"));
        assert!(!is_extracted_key("block:cover"));
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        v
    }

    fn get<'a>(e: &'a Extracted, k: &str) -> Option<&'a AttrValue> {
        e.attrs.iter().find(|(key, _)| key == k).map(|(_, v)| v)
    }

    #[test]
    fn png_size_and_type() {
        let data = png(1920, 1080);
        let e = extract(&mut Cursor::new(&data), data.len() as u64, None);
        assert_eq!(e.kind, Some("image"));
        assert_eq!(get(&e, "mime"), Some(&AttrValue::Str("image/png".into())));
        assert_eq!(get(&e, "width"), Some(&AttrValue::Int(1920)));
        assert_eq!(get(&e, "height"), Some(&AttrValue::Int(1080)));
    }

    #[test]
    fn text_and_unknown() {
        let e = extract(&mut Cursor::new("tere, maailm õhtul"), 19, None);
        assert_eq!((e.kind, get(&e, "mime")), (Some("text"), Some(&AttrValue::Str("text/plain".into()))));
        let e = extract(&mut Cursor::new([0u8, 1, 2, 0xff, 0xfe]), 5, None);
        assert_eq!(e, Extracted::default());
    }

    #[test]
    fn wav_length() {
        // One second of 8 kHz, 8-bit mono silence.
        let mut v = b"RIFF".to_vec();
        v.extend_from_slice(&(36u32 + 8000).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        v.extend_from_slice(&8000u32.to_le_bytes());
        v.extend_from_slice(&8000u32.to_le_bytes());
        v.extend_from_slice(b"\x01\0\x08\0data");
        v.extend_from_slice(&8000u32.to_le_bytes());
        v.extend(std::iter::repeat_n(128u8, 8000));
        let e = extract(&mut Cursor::new(&v), v.len() as u64, None);
        assert_eq!(e.kind, Some("audio"));
        assert_eq!(get(&e, "duration"), Some(&AttrValue::Int(1)));
    }

    /// A Matroska file's start: EBML header, a Segment of unknown size,
    /// a Void, Info (`scale` ns a tick, `ticks` long, as `f64`), then `rest`.
    fn matroska(scale: Option<u32>, ticks: Option<f64>, rest: &[u8]) -> Vec<u8> {
        let mut v = vec![0x1A, 0x45, 0xDF, 0xA3];
        // EBML header: DocType "matroska".
        let doc = [0x42u8, 0x82, 0x88, b'm', b'a', b't', b'r', b'o', b's', b'k', b'a'];
        v.push(0x80 | doc.len() as u8);
        v.extend_from_slice(&doc);
        v.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        v.extend_from_slice(&[0xEC, 0x83, 0, 0, 0]);
        let mut info = Vec::new();
        if let Some(sc) = scale {
            info.extend_from_slice(&[0x2A, 0xD7, 0xB1, 0x84]);
            info.extend_from_slice(&sc.to_be_bytes());
        }
        if let Some(t) = ticks {
            info.extend_from_slice(&[0x44, 0x89, 0x88]);
            info.extend_from_slice(&t.to_be_bytes());
        }
        v.extend_from_slice(&[0x15, 0x49, 0xA9, 0x66, 0x80 | info.len() as u8]);
        v.extend_from_slice(&info);
        v.extend_from_slice(rest);
        v
    }

    #[test]
    fn matroska_length_from_its_info() {
        let v = matroska(Some(1_000_000), Some(2_795_000.0), &[0u8; 4096]);
        let e = extract(&mut Cursor::new(&v), v.len() as u64, Some("/Series/X/S01E01.mkv"));
        assert_eq!(e.kind, Some("video"));
        assert_eq!(get(&e, "duration"), Some(&AttrValue::Int(2795)));
        // The default tick is a millisecond.
        let v = matroska(None, Some(60_000.0), &[0u8; 4096]);
        assert_eq!(get(&extract(&mut Cursor::new(&v), v.len() as u64, None), "duration"), Some(&AttrValue::Int(60)));
    }

    #[test]
    fn matroska_without_a_length_gets_none_guessed() {
        // What follows looks like MPEG audio frames: no length from them.
        let frames: Vec<u8> = std::iter::repeat_n([0xFFu8, 0xFB, 0x90, 0x64].iter().copied().chain(std::iter::repeat_n(0u8, 413)), 200).flatten().collect();
        let v = matroska(Some(1_000_000), None, &frames);
        assert_eq!(get(&extract(&mut Cursor::new(&v), v.len() as u64, None), "duration"), None);
    }

    #[test]
    fn matroska_length_of_a_real_file() {
        if !ffmpeg_available() {
            eprintln!("no ffmpeg here: skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("vork-mkv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["t.mkv", "t.webm"] {
            let file = dir.join(name);
            let codec: &[&str] = if name.ends_with("webm") { &["-c:v", "libvpx-vp9", "-deadline", "realtime"] } else { &[] };
            let made = std::process::Command::new(ffmpeg())
                .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=7:size=160x120:rate=10"])
                .args(codec)
                .arg(&file)
                .status()
                .unwrap();
            assert!(made.success());
            let bytes = std::fs::read(&file).unwrap();
            let e = extract(&mut Cursor::new(&bytes), bytes.len() as u64, Some(name));
            assert_eq!(get(&e, "duration"), Some(&AttrValue::Int(7)), "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cue_sheets_by_name() {
        let sheet = b"PERFORMER \"Finisterre\"\r\nTITLE \"In ogni luogo\"\r\nFILE \"a.flac\" WAVE\r\n  TRACK 01 AUDIO\r\n    TITLE \"Snaporaz \xe0\"\r\n    INDEX 01 00:00:00\r\n";
        let e = extract(&mut Cursor::new(&sheet[..]), sheet.len() as u64, Some("/F/In ogni luogo (1999)/x.CUE"));
        assert_eq!(get(&e, "mime"), Some(&AttrValue::Str("application/x-cue".into())));
        assert_eq!(get(&e, "cue.file"), Some(&AttrValue::Str("a.flac".into())));
        assert!(matches!(get(&e, "cue.tracks"), Some(AttrValue::Str(t)) if t.contains("Snaporaz à")));
        assert_eq!(reread_suffix("text/plain", Some("/F/x.cue")), "-c2", "sheets described before are read once more");
        assert_eq!(reread_suffix("text/plain", Some("/F/x.txt")), "");
        assert_eq!(reread_suffix("text/plain", Some("/F/hind 5€")), "", "a name ending in a wide character");
    }

    #[test]
    fn markdown_by_name() {
        let md = "\u{feff}# Boat repairs\n\nThe hull first.\n";
        let e = extract(&mut Cursor::new(md), md.len() as u64, Some("/notes/boat.md"));
        assert_eq!(get(&e, "mime"), Some(&AttrValue::Str("text/markdown".into())));
        assert_eq!(get(&e, "doc.title"), Some(&AttrValue::Str("Boat repairs".into())));
    }

    #[test]
    fn pdf_info() {
        let pdf = b"%PDF-1.4\n1 0 obj << /Type /Pages /Kids [3 0 R] /Count 3 >> endobj\n2 0 obj << /Title (Boat \\(hull\\) repairs) /Author <FEFF004D00E4007200740065> >> endobj\ntrailer << /Info 2 0 R >>\n%%EOF\n";
        let e = extract(&mut Cursor::new(&pdf[..]), pdf.len() as u64, None);
        assert_eq!(e.kind, Some("document"));
        assert_eq!(get(&e, "doc.title"), Some(&AttrValue::Str("Boat (hull) repairs".into())));
        assert_eq!(get(&e, "doc.author"), Some(&AttrValue::Str("Märte".into())));
        assert_eq!(get(&e, "doc.pages"), Some(&AttrValue::Int(3)));
    }

    #[test]
    fn docx_properties() {
        use std::io::Write;
        let mut buf = Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let o = zip::write::SimpleFileOptions::default();
            z.start_file("[Content_Types].xml", o).unwrap();
            z.write_all(b"<Types/>").unwrap();
            z.start_file("word/document.xml", o).unwrap();
            z.write_all(b"<w:document/>").unwrap();
            z.start_file("docProps/core.xml", o).unwrap();
            z.write_all(b"<cp:coreProperties><dc:title>Club rules</dc:title><dc:creator>Vootele</dc:creator></cp:coreProperties>").unwrap();
            z.start_file("docProps/app.xml", o).unwrap();
            z.write_all(b"<Properties><Pages>4</Pages></Properties>").unwrap();
            z.finish().unwrap();
        }
        let data = buf.into_inner();
        let e = extract(&mut Cursor::new(&data), data.len() as u64, Some("rules.docx"));
        assert_eq!(e.kind, Some("document"), "{e:?}");
        assert_eq!(get(&e, "doc.title"), Some(&AttrValue::Str("Club rules".into())));
        assert_eq!(get(&e, "doc.author"), Some(&AttrValue::Str("Vootele".into())));
        assert_eq!(get(&e, "doc.pages"), Some(&AttrValue::Int(4)));
    }

    /// Needs ffmpeg (skipped without): a two-second test video, a frame of
    /// it, and thumbnails from the frame.
    #[test]
    fn video_frames_with_ffmpeg() {
        if !ffmpeg_available() {
            eprintln!("no ffmpeg here: skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("vork-video-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mp4 = dir.join("test.mp4");
        let made = std::process::Command::new(ffmpeg())
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=2:size=640x360:rate=10", "-pix_fmt", "yuv420p"])
            .arg(&mp4)
            .status()
            .unwrap();
        assert!(made.success());
        let frame = video_frame(&mp4, None).expect("a frame");
        let img = image::load_from_memory(&frame).unwrap();
        assert_eq!((img.width(), img.height()), (640, 360));
        let (thumb, _) = thumbnails(&frame, None).unwrap();
        assert_eq!(image::load_from_memory(&thumb).unwrap().width(), 320);
        assert!(video_frame(&dir.join("missing.mp4"), None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumbnails_are_small_and_turned() {
        // A 400×200 PNG, wider than tall; orientation 6 turns it upright.
        let img = image::RgbImage::from_pixel(400, 200, image::Rgb([200, 30, 30]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(img).write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let (thumb, preview) = thumbnails(&png, None).unwrap();
        let t = image::load_from_memory(&thumb).unwrap();
        assert_eq!((t.width(), t.height()), (320, 160));
        let p = image::load_from_memory(&preview).unwrap();
        assert_eq!((p.width(), p.height()), (400, 200), "not made larger");
        let (turned, _) = thumbnails(&png, Some(6)).unwrap();
        let t = image::load_from_memory(&turned).unwrap();
        assert_eq!((t.width(), t.height()), (160, 320));
        assert!(thumbnails(b"not a picture", None).is_none());
    }

    #[test]
    fn times_and_keys() {
        assert_eq!(exif_time("2026:07:14 18:22:05"), "2026-07-14T18:22:05");
        assert!(is_extracted_key("exif.iso") && is_extracted_key("audio.artist") && is_extracted_key("mime") && is_extracted_key(MARKER));
        assert!(is_extracted_key("block:thumb") && !is_extracted_key("blocks"));
        assert!(!is_extracted_key("album") && !is_extracted_key("path") && !is_extracted_key("mimetype"));
    }

    fn bx(kind: &[u8], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    /// An MP4 as a phone writes one: `ftyp`, `mdat`, then `moov` with
    /// `mvhd`, `udta` (`©xyz`) and Apple-style `meta` keys.
    fn phone_mp4() -> Vec<u8> {
        let mut mvhd = vec![0u8; 100];
        // 2023-12-01T12:34:56Z in seconds since 1904.
        mvhd[4..8].copy_from_slice(&((1_701_434_096i64 + 2_082_844_800) as u32).to_be_bytes());
        let text = |s: &str| {
            let mut v = (s.len() as u16).to_be_bytes().to_vec();
            v.extend_from_slice(&[0x15, 0xc7]);
            v.extend_from_slice(s.as_bytes());
            v
        };
        let udta = bx(b"udta", &bx(b"\xa9xyz", &text("+59.4370+024.7536/")));
        let key = |name: &str| bx(b"mdta", name.as_bytes());
        let mut keys = vec![0, 0, 0, 0, 0, 0, 0, 2];
        keys.extend(key("com.android.manufacturer"));
        keys.extend(key("com.android.model"));
        let data = |s: &str| {
            let mut v = vec![0, 0, 0, 1, 0, 0, 0, 0];
            v.extend_from_slice(s.as_bytes());
            bx(b"data", &v)
        };
        let mut ilst = bx(&1u32.to_be_bytes(), &data("Google"));
        ilst.extend(bx(&2u32.to_be_bytes(), &data("Pixel 7")));
        let mut meta = bx(b"hdlr", &[0u8; 25]);
        meta.extend(bx(b"keys", &keys));
        meta.extend(bx(b"ilst", &ilst));
        let mut moov = bx(b"mvhd", &mvhd);
        moov.extend(udta);
        moov.extend(bx(b"meta", &meta));
        let mut file = bx(b"ftyp", b"isom\0\0\x02\0isomiso2mp41");
        file.extend(bx(b"mdat", &[0u8; 5000]));
        file.extend(bx(b"moov", &moov));
        file
    }

    #[test]
    fn phone_video_metadata() {
        let f = phone_mp4();
        let e = extract(&mut std::io::Cursor::new(&f), f.len() as u64, Some("DCIM/a1b2.mp4"));
        assert_eq!(e.kind, Some("video"));
        assert_eq!(get(&e, "taken"), Some(&AttrValue::Str("2023-12-01T12:34:56".into())));
        assert_eq!(get(&e, "camera"), Some(&AttrValue::Str("Google Pixel 7".into())));
        assert_eq!(get(&e, "geo"), Some(&AttrValue::List(vec![AttrValue::Float(59.437), AttrValue::Float(24.7536)])));
        assert!(e.personal);
    }

    #[test]
    fn films_and_phone_names() {
        // An encoder's MP4: a creation time, no recorder's metadata.
        let mut mvhd = vec![0u8; 100];
        mvhd[4..8].copy_from_slice(&((1_701_434_096i64 + 2_082_844_800) as u32).to_be_bytes());
        let mut f = bx(b"ftyp", b"isom\0\0\x02\0isomiso2mp41");
        f.extend(bx(b"moov", &bx(b"mvhd", &mvhd)));
        let film = extract(&mut std::io::Cursor::new(&f), f.len() as u64, Some("Movies/Some Film (2023)/Some Film.mp4"));
        assert!(get(&film, "taken").is_some());
        assert!(!film.personal);
        let named = extract(&mut std::io::Cursor::new(&f), f.len() as u64, Some("Camera/VID_20231201_123456.mp4"));
        assert!(named.personal);
        let samsung = extract(&mut std::io::Cursor::new(&f), f.len() as u64, Some("20231201_123456.mp4"));
        assert!(samsung.personal);
    }

    #[test]
    fn iso6709_forms() {
        assert_eq!(iso6709("+59.4370+024.7536+036.000/"), Some((59.437, 24.7536)));
        assert_eq!(iso6709("-33.8688+151.2093/"), Some((-33.8688, 151.2093)));
        assert_eq!(iso6709("+00.0000+000.0000/"), None);
    }

    /// A frame over the range server, of a video ffmpeg itself makes
    /// (skipped where there's no ffmpeg).
    #[test]
    fn video_frame_by_ranges() {
        if !ffmpeg_available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("vork-extract-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("v.mp4");
        let made = std::process::Command::new(ffmpeg())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=20:size=640x480:rate=25", "-pix_fmt", "yuv420p", "-b:v", "8M"])
            .arg(&file)
            .status()
            .unwrap();
        assert!(made.success());
        let bytes = std::fs::read(&file).unwrap();
        // ffmpeg writes the index (moov) last: it reads the start, then
        // seeks to the end on a new connection before closing the first.
        let started = std::time::Instant::now();
        let jpeg = video_frame_from(&mut std::io::Cursor::new(&bytes), bytes.len() as u64, Some(20)).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
