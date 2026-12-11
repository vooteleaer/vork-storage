//! Which libraries are worked on, with which scrapers: those this node may
//! write and the settings chose (ADR-0039 addendum).

use crate::catalogue::SCRAPERS;
use crate::conn::Conn;
use crate::settings::Settings;
use libvork::{Request, Response};

/// A library as the program sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Lib {
    pub name: String,
    /// Its creator key ([`library_key`]).
    pub address: String,
    pub writable: bool,
}

/// (local name, scrapers) for each library to work on.
/// Writable libraries the settings chose, with the scrapers this build
/// has; the rest are left alone.
pub fn chosen(s: &Settings, libs: &[Lib]) -> Vec<(String, Vec<String>)> {
    libs.iter()
        .filter(|l| l.writable)
        .filter_map(|l| {
            let scrapers: Vec<String> = s.scrapers(&l.address).into_iter().filter(|n| SCRAPERS.iter().any(|(k, _)| k == n)).collect();
            (!scrapers.is_empty()).then(|| (l.name.clone(), scrapers))
        })
        .collect()
}

/// What a library is known by in the settings: its creator key, from its
/// address (`vork-ch:1:<creator>:<read key>`). Never the read key, which
/// would let anyone who saw the settings read the library.
pub fn library_key(address: &str) -> Option<String> {
    let mut parts = address.split(':');
    (parts.next() == Some("vork-ch") && parts.next() == Some("1")).then(|| parts.next()).flatten().filter(|k| !k.is_empty()).map(str::to_string)
}

/// The libraries the token lets this program see: `me` and those whose
/// info it may not ask are left out.
pub fn list(conn: &mut Conn) -> Vec<Lib> {
    let names = match conn.call(Request::Namespaces) {
        Ok(Response::Names { names }) => names,
        _ => return Vec::new(),
    };
    names
        .into_iter()
        .filter(|n| n != "me")
        .filter_map(|n| match conn.call(Request::NsInfo { ns: n.clone() }) {
            Ok(Response::Namespace(v)) => {
                let writable = v.writers.iter().any(|(w, rights)| *w == v.own_writer && rights.iter().any(|r| r == "write"));
                Some(Lib { name: n, address: library_key(&v.address)?, writable })
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Library;
    use serde_json::json;

    fn settings(address: &str, scrapers: &[&str]) -> Settings {
        let mut s = Settings::default();
        let tasks = scrapers.iter().map(|n| json!({"type": "scraper", "scraper": n})).collect();
        s.libraries.insert(address.into(), Library { name: "old name".into(), tasks });
        s
    }

    fn lib(name: &str, address: &str, writable: bool) -> Lib {
        Lib { name: name.into(), address: address.into(), writable }
    }

    #[test]
    fn libraries_are_chosen_by_address() {
        let got = chosen(&settings("addr1", &["musicbrainz"]), &[lib("musik", "addr1", true), lib("other", "addr2", true)]);
        assert_eq!(got, vec![("musik".to_string(), vec!["musicbrainz".to_string()])]);
    }

    #[test]
    fn read_only_libraries_are_left_alone() {
        assert!(chosen(&settings("addr1", &["musicbrainz"]), &[lib("musik", "addr1", false)]).is_empty());
    }

    #[test]
    fn unknown_scrapers_are_skipped() {
        assert!(chosen(&settings("addr1", &["discogs"]), &[lib("musik", "addr1", true)]).is_empty());
        let got = chosen(&settings("addr1", &["discogs", "musicbrainz"]), &[lib("musik", "addr1", true)]);
        assert_eq!(got[0].1, vec!["musicbrainz".to_string()]);
    }

    #[test]
    fn libraries_not_in_the_settings_do_nothing() {
        assert!(chosen(&Settings::default(), &[lib("musik", "addr1", true)]).is_empty());
    }

    #[test]
    fn a_library_is_known_by_its_creator_key_not_its_read_key() {
        assert_eq!(library_key("vork-ch:1:0f19bf:847e7e").as_deref(), Some("0f19bf"));
        assert_eq!(library_key("nonsense"), None);
    }
}
