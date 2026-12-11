//! The program's own settings (ADR-0039 addendum): per library, by its
//! address (names are local), the tasks to do. Tasks are kept as written,
//! so kinds a later build knows (a translator) survive this one.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub libraries: BTreeMap<String, Library>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Library {
    /// The library's name here when last saved: for people reading the file.
    pub name: String,
    pub tasks: Vec<Value>,
}

/// The settings in `path`: none chosen when there is no file yet. A file
/// that doesn't read is an error, and is left as it is.
pub fn load(path: &Path) -> Result<Settings, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Writes the settings whole: to a file beside it first, then in its place,
/// so a stop halfway never leaves half a file.
pub fn save(path: &Path, s: &Settings) -> Result<(), String> {
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Waits up to `every` for a save: whether one came. Saves that came
/// meanwhile count once (each would otherwise start a full pass).
pub fn wait_for_wake(rx: &std::sync::mpsc::Receiver<()>, every: std::time::Duration) -> bool {
    let woke = rx.recv_timeout(every).is_ok();
    while rx.try_recv().is_ok() {}
    woke
}

impl Settings {
    /// The scrapers chosen for a library, in their order, each once.
    pub fn scrapers(&self, address: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for t in self.libraries.get(address).map_or(&[][..], |l| &l.tasks[..]) {
            if t.get("type").and_then(Value::as_str) == Some("scraper") {
                if let Some(name) = t.get("scraper").and_then(Value::as_str) {
                    if !out.iter().any(|n| n == name) {
                        out.push(name.to_string());
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vork-classify-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_missing_file_is_empty() {
        assert!(load(&dir("missing").join("classify.json")).unwrap().libraries.is_empty());
    }

    #[test]
    fn a_broken_file_is_an_error() {
        let f = dir("broken").join("classify.json");
        std::fs::write(&f, "{").unwrap();
        assert!(load(&f).is_err());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{");
    }

    #[test]
    fn unknown_tasks_are_kept() {
        let f = dir("unknown").join("classify.json");
        let tasks = vec![json!({"type": "scraper", "scraper": "musicbrainz"}), json!({"type": "translator", "to": ["et"]})];
        let mut s = Settings::default();
        s.libraries.insert("addr".into(), Library { name: "music".into(), tasks: tasks.clone() });
        save(&f, &s).unwrap();
        let back = load(&f).unwrap();
        assert_eq!(back.libraries["addr"].tasks, tasks);
        assert_eq!(back.scrapers("addr"), vec!["musicbrainz".to_string()]);
    }

    #[test]
    fn scrapers_come_in_order_once() {
        let mut s = Settings::default();
        let t = |n: &str| json!({"type": "scraper", "scraper": n});
        s.libraries.insert("a".into(), Library { name: String::new(), tasks: vec![t("musicbrainz"), t("discogs"), t("musicbrainz")] });
        assert_eq!(s.scrapers("a"), vec!["musicbrainz".to_string(), "discogs".to_string()]);
        assert!(s.scrapers("other").is_empty());
    }

    #[test]
    fn saves_while_busy_wake_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..5 {
            tx.send(()).unwrap();
        }
        assert!(wait_for_wake(&rx, std::time::Duration::from_millis(10)));
        assert!(!wait_for_wake(&rx, std::time::Duration::from_millis(10)));
    }
}
