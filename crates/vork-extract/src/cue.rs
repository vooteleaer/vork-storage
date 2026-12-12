//! CUE sheets: where each track of a whole album in one file starts.

use libvork::AttrValue;

/// One track of a cue sheet.
#[derive(Debug, Clone, PartialEq)]
pub struct CueTrack {
    pub number: u32,
    pub title: String,
    pub performer: String,
    /// Where it starts in its file, ms (`INDEX 01`).
    pub start_ms: u64,
}

/// A cue sheet: the album's title and performer, its files, its tracks.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cue {
    pub title: String,
    pub performer: String,
    pub files: Vec<String>,
    pub tracks: Vec<CueTrack>,
}

/// A cue sheet's text: UTF-16 with its mark, UTF-8, or else Windows-1252
/// (as older rippers wrote).
pub fn decode(bytes: &[u8]) -> String {
    // UTF-16 with its byte-order mark.
    let utf16 = |be: bool| {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) }).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xff, 0xfe, ..] => return utf16(false),
        [0xfe, 0xff, ..] => return utf16(true),
        _ => {}
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    // 0x80–0x9F as Windows-1252 has them; the rest is Latin-1.
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
        '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
    ];
    bytes.iter().map(|&b| if (0x80..0xa0).contains(&b) { HIGH[(b - 0x80) as usize] } else { b as char }).collect()
}

/// The cue sheet in `text`; None when it has no track.
pub fn parse(text: &str) -> Option<Cue> {
    // `KEY "quoted value" REST` or `KEY value REST`: the value.
    fn value(rest: &str) -> String {
        let rest = rest.trim();
        match rest.strip_prefix('"') {
            Some(q) => q.split('"').next().unwrap_or_default().to_string(),
            None => rest.split_whitespace().next().unwrap_or_default().to_string(),
        }
    }
    let mut cue = Cue::default();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        let (key, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        match key.to_ascii_uppercase().as_str() {
            "FILE" => cue.files.push(value(rest)),
            "TRACK" => cue.tracks.push(CueTrack { number: value(rest).parse().unwrap_or(cue.tracks.len() as u32 + 1), title: String::new(), performer: String::new(), start_ms: 0 }),
            "TITLE" => match cue.tracks.last_mut() {
                Some(t) => t.title = value(rest),
                None => cue.title = value(rest),
            },
            "PERFORMER" => match cue.tracks.last_mut() {
                Some(t) => t.performer = value(rest),
                None => cue.performer = value(rest),
            },
            "INDEX" => {
                let mut parts = rest.split_whitespace();
                let (Some(n), Some(at), Some(t)) = (parts.next(), parts.next(), cue.tracks.last_mut()) else { continue };
                if n.parse::<u32>() != Ok(1) {
                    continue;
                }
                let f: Vec<u64> = at.split(':').filter_map(|x| x.parse().ok()).collect();
                if let [m, s, fr] = f[..] {
                    t.start_ms = (m * 60 + s) * 1000 + fr * 1000 / 75;
                }
            }
            _ => {}
        }
    }
    if cue.tracks.is_empty() {
        return None;
    }
    for t in &mut cue.tracks {
        if t.performer.is_empty() {
            t.performer = cue.performer.clone();
        }
    }
    Some(cue)
}

/// The attributes a cue sheet gives its record: `cue.title`,
/// `cue.performer`, `cue.file` (when it describes one file) and
/// `cue.tracks`, a JSON array of `{"n", "title", "performer", "start"}`.
pub fn attrs(cue: &Cue) -> Vec<(String, AttrValue)> {
    let mut out = Vec::new();
    let mut text = |k: &str, v: &str| {
        if !v.trim().is_empty() {
            out.push((k.to_string(), AttrValue::Str(v.trim().to_string())));
        }
    };
    text("cue.title", &cue.title);
    text("cue.performer", &cue.performer);
    if let [one] = &cue.files[..] {
        text("cue.file", one);
    }
    let tracks: Vec<serde_json::Value> = cue.tracks.iter().map(|t| serde_json::json!({"n": t.number, "title": t.title, "performer": t.performer, "start": t.start_ms})).collect();
    out.push(("cue.tracks".into(), AttrValue::Str(serde_json::Value::Array(tracks).to_string())));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHEET: &str = "\u{feff}REM GENRE Rock\r\nREM DATE 1999\r\nPERFORMER \"Finisterre\"\r\nTITLE \"In ogni luogo\"\r\nFILE \"Finisterre - In ogni luogo.flac\" WAVE\r\n  TRACK 01 AUDIO\r\n    TITLE \"Tempi moderni\"\r\n    PERFORMER \"Finisterre\"\r\n    INDEX 01 00:00:00\r\n  TRACK 02 AUDIO\r\n    TITLE \"Wittgenstein mon amour\"\r\n    INDEX 00 05:10:00\r\n    INDEX 01 05:12:37\r\n";

    #[test]
    fn parses_a_sheet() {
        let c = parse(SHEET).unwrap();
        assert_eq!((c.title.as_str(), c.performer.as_str()), ("In ogni luogo", "Finisterre"));
        assert_eq!(c.files, ["Finisterre - In ogni luogo.flac"]);
        assert_eq!(c.tracks.len(), 2);
        assert_eq!((c.tracks[0].number, c.tracks[0].title.as_str(), c.tracks[0].start_ms), (1, "Tempi moderni", 0));
        // 5:12 and 37 frames of 75.
        assert_eq!((c.tracks[1].number, c.tracks[1].title.as_str(), c.tracks[1].start_ms), (2, "Wittgenstein mon amour", 312_493));
        assert_eq!(c.tracks[1].performer, "Finisterre", "a track without its own performer has the album's");
    }

    #[test]
    fn nothing_without_tracks() {
        assert_eq!(parse("REM nothing\nTITLE \"x\"\n"), None);
    }

    #[test]
    fn windows_1252_sheets_decode() {
        assert_eq!(decode("Città".as_bytes()), "Città");
        assert_eq!(decode(b"Snaporaz \xe0 \x93quoted\x94"), "Snaporaz à \u{201c}quoted\u{201d}");
    }

    #[test]
    fn utf16_sheets_decode() {
        let mut le = vec![0xff, 0xfe];
        le.extend("TITLE \"Più\"".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode(&le), "TITLE \"Più\"");
        let mut be = vec![0xfe, 0xff];
        be.extend("Più".encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(decode(&be), "Più");
    }

    #[test]
    fn attrs_carry_the_tracks() {
        let a = attrs(&parse(SHEET).unwrap());
        let get = |k: &str| a.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
        assert_eq!(get("cue.title"), Some(AttrValue::Str("In ogni luogo".into())));
        assert_eq!(get("cue.performer"), Some(AttrValue::Str("Finisterre".into())));
        assert_eq!(get("cue.file"), Some(AttrValue::Str("Finisterre - In ogni luogo.flac".into())));
        let Some(AttrValue::Str(t)) = get("cue.tracks") else { panic!("no tracks") };
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v[1]["n"], 2);
        assert_eq!(v[1]["title"], "Wittgenstein mon amour");
        assert_eq!(v[1]["start"], 312_493);
    }
}
