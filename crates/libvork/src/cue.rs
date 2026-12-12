//! Whole albums in one file: the cue sheet beside it (vork-extractd's
//! `cue.*` attributes) cut into tracks, for players to show and seek.

/// One track of a sheet: where it starts and ends in the file, in ms.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub n: u32,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub start_ms: i64,
    /// The next track's start; None for the last (it runs to the end).
    pub end_ms: Option<i64>,
}

/// A cue sheet's record: its path and what vork-extractd read from it.
#[derive(Debug, Clone, PartialEq)]
pub struct Sheet {
    pub path: String,
    pub title: Option<String>,
    pub performer: Option<String>,
    /// The one audio file it names (`cue.file`), if it names one.
    pub file: Option<String>,
    pub parts: Vec<Part>,
}

impl Sheet {
    /// From a record's `path`, `cue.title`, `cue.performer`, `cue.file` and
    /// `cue.tracks`; None when its tracks aren't at least two with rising starts.
    pub fn new(path: &str, title: Option<String>, performer: Option<String>, file: Option<String>, tracks: &str) -> Option<Sheet> {
        let list: Vec<serde_json::Value> = serde_json::from_str(tracks).ok()?;
        let text = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::trim).filter(|x| !x.is_empty()).map(String::from);
        let mut parts: Vec<Part> = Vec::new();
        for (i, t) in list.iter().enumerate() {
            let start_ms = t.get("start")?.as_i64()?;
            if parts.last().is_some_and(|p| p.start_ms >= start_ms) {
                return None;
            }
            let n = t.get("n").and_then(|n| n.as_u64()).map(|n| n as u32).unwrap_or(i as u32 + 1);
            parts.push(Part { n, title: text(t, "title"), performer: text(t, "performer"), start_ms, end_ms: None });
        }
        if parts.len() < 2 {
            return None;
        }
        for i in 0..parts.len() - 1 {
            parts[i].end_ms = Some(parts[i + 1].start_ms);
        }
        Some(Sheet { path: path.to_string(), title, performer, file, parts })
    }
}

/// The sheet among `sheets` that describes the audio file at `audio_path`
/// (`duration` in seconds, if known): one in its folder whose tracks fit in
/// the file, chosen by name (`cue.file` or the sheet's own), else the only one
/// that fits, else the one whose name is most like the file's (Lidarr renames).
pub fn sheet_for<'a>(audio_path: &str, duration: Option<f64>, sheets: &'a [Sheet]) -> Option<&'a Sheet> {
    let (folder, name) = split(audio_path);
    let want = stem(name).to_lowercase();
    let fits: Vec<&Sheet> = sheets
        .iter()
        .filter(|s| split(&s.path).0.eq_ignore_ascii_case(folder))
        .filter(|s| match (duration, s.parts.last()) {
            (Some(d), Some(last)) => (last.start_ms as f64) < d * 1000.0,
            _ => true,
        })
        .collect();
    let named = |s: &&&Sheet| {
        let own = stem(split(&s.path).1).to_lowercase() == want;
        own || s.file.as_deref().is_some_and(|f| stem(split(f).1).to_lowercase() == want)
    };
    if let Some(s) = fits.iter().find(named) {
        return Some(s);
    }
    if let [one] = &fits[..] {
        return Some(one);
    }
    fits.into_iter()
        .map(|s| (likeness(&want, &stem_of(s)), s))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .filter(|(l, _)| *l > 0.0)
        .map(|(_, s)| s)
}

/// The name a sheet goes by: the file it names, else its own.
fn stem_of(s: &Sheet) -> String {
    let own = stem(split(&s.path).1).to_lowercase();
    match &s.file {
        Some(f) => {
            let f = stem(split(f).1).to_lowercase();
            if f.len() > own.len() { f } else { own }
        }
        None => own,
    }
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn stem(name: &str) -> &str {
    name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name)
}

/// How alike two names are: the share of letter pairs they have in common (0–1).
fn likeness(a: &str, b: &str) -> f64 {
    let pairs = |s: &str| {
        let c: Vec<char> = s.chars().filter(|c| c.is_alphanumeric()).collect();
        c.windows(2).map(|w| (w[0], w[1])).collect::<Vec<_>>()
    };
    let (x, mut y) = (pairs(a), pairs(b));
    if x.is_empty() || y.is_empty() {
        return 0.0;
    }
    let total = (x.len() + y.len()) as f64;
    let mut hits = 0;
    for p in &x {
        if let Some(i) = y.iter().position(|q| q == p) {
            y.swap_remove(i);
            hits += 1;
        }
    }
    2.0 * hits as f64 / total
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACKS: &str = r#"[{"n":1,"title":"Tempi moderni","performer":"Finisterre","start":0},{"n":2,"title":"Wittgenstein mon amour","performer":"","start":312493},{"n":3,"title":"Phaedra","performer":"","start":600000}]"#;

    fn sheet(path: &str, file: Option<&str>) -> Sheet {
        Sheet::new(path, Some("In ogni luogo".into()), Some("Finisterre".into()), file.map(String::from), TRACKS).unwrap()
    }

    #[test]
    fn a_sheet_ends_each_track_at_the_next_start() {
        let s = sheet("M/F/a.cue", None);
        assert_eq!(s.parts.len(), 3);
        assert_eq!((s.parts[0].start_ms, s.parts[0].end_ms), (0, Some(312_493)));
        assert_eq!((s.parts[2].start_ms, s.parts[2].end_ms), (600_000, None));
        assert_eq!(s.parts[1].title.as_deref(), Some("Wittgenstein mon amour"));
        assert_eq!(s.parts[1].performer, None);
    }

    #[test]
    fn a_sheet_of_one_track_or_falling_starts_is_none() {
        assert!(Sheet::new("a.cue", None, None, None, r#"[{"n":1,"title":"x","start":0}]"#).is_none());
        assert!(Sheet::new("a.cue", None, None, None, r#"[{"n":1,"title":"x","start":0},{"n":2,"title":"y","start":0}]"#).is_none());
        assert!(Sheet::new("a.cue", None, None, None, "not json").is_none());
    }

    #[test]
    fn the_sheet_is_found_by_the_file_it_names() {
        let sheets = vec![sheet("M/F/CD1.cue", Some("Disc A.flac")), sheet("M/F/CD2.cue", Some("Disc B.flac"))];
        assert_eq!(sheet_for("M/F/Disc B.flac", Some(2400.0), &sheets).unwrap().path, "M/F/CD2.cue");
    }

    #[test]
    fn the_sheet_is_found_by_its_own_name() {
        let sheets = vec![sheet("M/F/Disc A.cue", None), sheet("M/F/Disc B.cue", None)];
        assert_eq!(sheet_for("M/F/disc a.FLAC", Some(2400.0), &sheets).unwrap().path, "M/F/Disc A.cue");
    }

    #[test]
    fn a_renamed_file_takes_the_only_sheet_that_fits() {
        let sheets = vec![sheet("M/F/Finisterre - In ogni luogo.cue", Some("Finisterre - In ogni luogo.flac"))];
        assert!(sheet_for("M/F/Finisterre - In Ogni Luogo - 01 - Tempi moderni.flac", Some(2400.0), &sheets).is_some());
    }

    #[test]
    fn a_short_track_or_another_folder_gets_no_sheet() {
        let sheets = vec![sheet("M/F/a.cue", None)];
        // Shorter than the sheet's last start: one of the album's own tracks.
        assert!(sheet_for("M/F/01 - Tempi moderni.flac", Some(300.0), &sheets).is_none());
        assert!(sheet_for("M/G/a.flac", Some(2400.0), &sheets).is_none());
    }

    #[test]
    fn among_several_that_fit_the_likest_name_wins() {
        let sheets = vec![sheet("M/F/Album CD1.cue", None), sheet("M/F/Album CD2.cue", None)];
        assert_eq!(sheet_for("M/F/Artist - Album (CD2).flac", Some(2400.0), &sheets).unwrap().path, "M/F/Album CD2.cue");
    }
}
