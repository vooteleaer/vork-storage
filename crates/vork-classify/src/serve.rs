//! Live search and a person's choice, for the owner's own devices: an app
//! asks here, never the catalogues itself (ADR-0039).

use crate::album::Album;
use crate::catalogue::Catalogue;
use crate::score::Release;
use serde_json::{json, Value};
use std::net::IpAddr;
use std::sync::Arc;

use crate::album::albums;
use crate::conn::Conn;
use crate::score::score;
use crate::write::{cover_cap, write_release, WRITES};
use libvork::{Request, Response};

/// The owner's own devices: this machine and vØrk's addresses.
pub fn trusted(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || (v4.octets()[0] == 198 && v4.octets()[1] == 18),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| trusted(IpAddr::V4(v4))),
    }
}

/// A request a web page can't send without asking first: a page may post
/// plain text to any address, but JSON needs the server's consent (CORS).
fn json_request(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|t| t.split(';').next().is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json")))
}

/// How many releases a search answers with.
const ANSWERED: usize = 10;

/// Releases that may be `album`, scored against it, best first. `q`, when
/// given, is searched for instead of the album's own title and artist.
pub fn search_answer(album: &Album, cat: &dyn Catalogue, q: &str) -> Result<Value, String> {
    let ids = if q.trim().is_empty() { cat.search(&album.artist, &album.title, None)? } else { cat.search("", q.trim(), None)? };
    let mut found: Vec<(Release, f64)> = Vec::new();
    for id in ids.iter().take(ANSWERED) {
        let r = cat.release(id)?;
        let s = score(album, &r);
        found.push((r, s));
    }
    found.sort_by(|a, b| b.1.total_cmp(&a.1));
    Ok(Value::Array(
        found
            .into_iter()
            .map(|(r, s)| json!({"source": crate::write::source(cat.name(), &r.id), "title": r.title, "artist": r.artist, "year": r.year, "tracks": r.tracks.len(), "score": s}))
            .collect(),
    ))
}

/// `%xx` and `+` decoded.
fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn param(url: &str, key: &str) -> String {
    url.split_once('?').map_or("", |(_, q)| q).split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| decode(v))).unwrap_or_default()
}

/// One of a library's albums, by its key.
fn find_album(conn: &mut Conn, ns: &str, key: &str) -> Result<(Album, Vec<libvork::RecordView>), (u16, String)> {
    let records = match conn.call(Request::Query { ns: ns.into(), terms: vec!["has:audio.album".into()], at: None }).map_err(|e| (400, e))? {
        Response::Records { records } => records,
        _ => return Err((400, "no such library".into())),
    };
    let album = albums(&records).into_iter().find(|a| a.key == key).ok_or((400, "no such album".to_string()))?;
    Ok((album, records))
}

/// A person's choice: the release written into every track, as theirs.
fn choose(conn: &mut Conn, cat: &dyn Catalogue, body: &str) -> Result<Value, (u16, String)> {
    let v: Value = serde_json::from_str(body).map_err(|e| (400, e.to_string()))?;
    let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string).ok_or((400u16, format!("{k} missing")));
    let (ns, key, source) = (field("ns")?, field("album")?, field("source")?);
    let id = source.strip_prefix("musicbrainz:release/").ok_or((400, "not a MusicBrainz release".to_string()))?;
    let (album, records) = find_album(conn, &ns, &key)?;
    let release = cat.release(id).map_err(|e| (502, e))?;
    let first = album.tracks[0].id.clone();
    let cover = cover_cap(cat, id, &mut |data| conn.put(data, &first));
    let s = score(&album, &release);
    let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let steps = write_release("musicbrainz", &album, &release, s, cover.as_deref(), &records, &mut |rid| conn.record(&ns, rid), true);
    conn.call(Request::Transaction { ns, steps }).map_err(|e| (502, e))?;
    Ok(json!({"ok": true}))
}

/// Answers `/search` and `/choose` at `addr` until the program ends.
pub fn serve(addr: &str, mut conn: Conn, cat: Arc<dyn Catalogue + Send + Sync>) -> Result<(), String> {
    let server = tiny_http::Server::http(addr).map_err(|e| format!("{addr}: {e}"))?;
    let header = tiny_http::Header::from_bytes("Content-Type", "application/json").expect("a header");
    for mut req in server.incoming_requests() {
        if !req.remote_addr().is_some_and(|a| trusted(a.ip())) {
            let _ = req.respond(tiny_http::Response::from_string("{}").with_status_code(403));
            continue;
        }
        let url = req.url().to_string();
        let answer: Result<Value, (u16, String)> = match (req.method(), url.split('?').next().unwrap_or_default()) {
            (tiny_http::Method::Get, "/search") => {
                let ns = param(&url, "ns");
                find_album(&mut conn, &ns, &param(&url, "album")).and_then(|(album, _)| search_answer(&album, cat.as_ref(), &param(&url, "q")).map_err(|e| (502, e)))
            }
            (tiny_http::Method::Post, "/choose") if !json_request(req.headers().iter().find(|h| h.field.equiv("Content-Type")).map(|h| h.value.as_str())) => Err((415, "JSON only".into())),
            (tiny_http::Method::Post, "/choose") => {
                let mut body = String::new();
                match std::io::Read::read_to_string(&mut std::io::Read::take(req.as_reader(), 64 << 10), &mut body) {
                    Ok(_) => choose(&mut conn, cat.as_ref(), &body),
                    Err(e) => Err((400, e.to_string())),
                }
            }
            _ => Err((404, "no such thing".into())),
        };
        let (status, body) = match answer {
            Ok(v) => (200, v.to_string()),
            Err((code, e)) => (code, json!({"error": e}).to_string()),
        };
        let _ = req.respond(tiny_http::Response::from_string(body).with_status_code(status).with_header(header.clone()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::album::Track;
    use crate::score::ReleaseTrack;

    struct Two;

    fn release(id: &str, count: u32) -> Release {
        Release {
            id: id.into(),
            title: "Album".into(),
            artist: "Artist".into(),
            year: Some(2001),
            tracks: (1..=count).map(|n| ReleaseTrack { recording: format!("r{n}"), title: format!("S{n}"), disc: 1, number: n, secs: Some(200) }).collect(),
        }
    }

    impl Catalogue for Two {
            fn name(&self) -> &'static str { "musicbrainz" }
        fn search(&self, _: &str, _: &str, _: Option<usize>) -> Result<Vec<String>, String> {
            Ok(vec!["deluxe".into(), "plain".into()])
        }
        fn release(&self, id: &str) -> Result<Release, String> {
            Ok(release(id, if id == "deluxe" { 12 } else { 3 }))
        }
        fn cover(&self, _: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
    }

    fn album() -> Album {
        let tracks = (1..=3)
            .map(|n| Track {
                id: format!("{n:032x}"),
                path: format!("/A/Album/{n}.flac"),
                title: format!("S{n}"),
                artist: "Artist".into(),
                album_artist: None,
                album: "Album".into(),
                disc: 1,
                number: n,
                secs: Some(200),
                mb_release: None,
                mb_recording: None,
                by_person: false,
                source: None,
                checked: None,
                matched: None,
                extracted: true,
            })
            .collect();
        Album { key: "/A/Album\0album".into(), title: "Album".into(), artist: "Artist".into(), tracks }
    }

    #[test]
    fn album_keys_come_through_the_url() {
        assert_eq!(param("/search?ns=music&album=%2FA%2FS%C3%B5na%00sona&q=a+b", "album"), "/A/Sõna\0sona");
        assert_eq!(param("/search?ns=music&album=x&q=a+b", "q"), "a b");
    }

    #[test]
    fn only_json_is_chosen() {
        assert!(json_request(Some("application/json")));
        assert!(json_request(Some("application/json; charset=utf-8")));
        assert!(!json_request(Some("text/plain")));
        assert!(!json_request(None));
    }

    #[test]
    fn only_own_devices() {
        assert!(trusted("198.18.126.168".parse().unwrap()));
        assert!(trusted("127.0.0.1".parse().unwrap()));
        assert!(trusted("::1".parse().unwrap()));
        assert!(!trusted("192.168.0.30".parse().unwrap()));
        assert!(!trusted("198.19.0.1".parse().unwrap()));
    }

    #[test]
    fn search_answer_is_ranked() {
        let v = search_answer(&album(), &Two, "").unwrap();
        let list = v.as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["source"], "musicbrainz:release/plain");
        assert_eq!(list[0]["tracks"], 3);
        assert_eq!(list[0]["score"], 1.0);
        assert_eq!(list[0]["year"], 2001);
    }
}
