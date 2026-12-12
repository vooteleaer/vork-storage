//! Live search and a person's choice, for the owner's own devices: an app
//! asks here, never the catalogues itself (ADR-0039).

use crate::album::Album;
use crate::catalogue::Catalogue;
use crate::tmdb::VideoCatalogue;
use crate::score::Release;
use serde_json::{json, Value};
use std::net::IpAddr;
use std::sync::Arc;

use crate::album::albums;
use crate::conn::Conn;
use crate::score::score;
use crate::catalogue::SCRAPERS;
use crate::libraries::{list, Lib};
use crate::settings::{load, save, Settings};
use crate::write::{cover_cap, write_release, WRITES};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use libvork::{Request, Response};

/// The owner's own devices: this machine and vØrk's addresses.
pub fn trusted(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || (v4.octets()[0] == 198 && v4.octets()[1] == 18),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| trusted(IpAddr::V4(v4))),
    }
}

/// The name the request was sent to: an address, `localhost` or a
/// `.vork` name. A page whose own name was made to point here (DNS
/// rebinding) comes with its own name, and is refused.
pub fn host_ok(host: Option<&str>) -> bool {
    let Some(host) = host.map(str::trim) else { return false };
    if host.starts_with('[') {
        return host[1..].split(']').next().is_some_and(|a| a.parse::<std::net::Ipv6Addr>().is_ok());
    }
    let name = host.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(host, |(n, _)| n).trim_end_matches('.').to_ascii_lowercase();
    name.parse::<std::net::Ipv4Addr>().is_ok() || name == "localhost" || name.ends_with(".vork")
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
pub type Cats = Vec<Arc<dyn Catalogue + Send + Sync>>;

/// What the settings page shows: the scrapers this build has, and each
/// library the program sees, whether it may write it, and its tasks.
pub fn settings_answer(s: &Settings, libs: &[Lib]) -> Value {
    json!({
        "scrapers": SCRAPERS.iter().map(|(id, name)| json!({"id": id, "name": name})).collect::<Vec<_>>(),
        "libraries": libs.iter().map(|l| json!({
            "name": l.name,
            "address": l.address,
            "writable": l.writable,
            "tasks": s.libraries.get(&l.address).map_or_else(Vec::new, |x| x.tasks.clone()),
        })).collect::<Vec<_>>(),
    })
}

/// One library's tasks as the page sent them (`{"address", "tasks"}`):
/// refused for a library it can't see or write, or a scraper this build
/// hasn't; other kinds of task are kept as sent.
pub fn apply(s: &mut Settings, libs: &[Lib], body: &Value) -> Result<(), (u16, String)> {
    let address = body.get("address").and_then(Value::as_str).ok_or((400u16, "address missing".to_string()))?;
    let tasks = body.get("tasks").and_then(Value::as_array).ok_or((400u16, "tasks missing".to_string()))?;
    let lib = libs.iter().find(|l| l.address == address).ok_or((400u16, "no such library".to_string()))?;
    if !lib.writable {
        return Err((400, format!("{} is read-only here", lib.name)));
    }
    for t in tasks {
        if !t.is_object() {
            return Err((400, "a task is an object".into()));
        }
        if t.get("type").and_then(Value::as_str) == Some("scraper") {
            let name = t.get("scraper").and_then(Value::as_str).unwrap_or_default();
            if !SCRAPERS.iter().any(|(k, _)| *k == name) {
                return Err((400, format!("no scraper {name:?}")));
            }
        }
    }
    s.libraries.insert(address.to_string(), crate::settings::Library { name: lib.name.clone(), tasks: tasks.clone() });
    Ok(())
}

/// Releases that may be `album`, from every scraper given, scored against
/// it, best first. `q`, when given, is searched for instead of the album's
/// own title and artist. A scraper that fails is left out, unless all do.
pub fn search_answer(album: &Album, cats: &[Arc<dyn Catalogue + Send + Sync>], q: &str) -> Result<Value, String> {
    let mut found: Vec<(&'static str, Release, f64)> = Vec::new();
    let mut failed = None;
    for cat in cats {
        let one = || -> Result<Vec<(Release, f64)>, String> {
            let ids = if q.trim().is_empty() { cat.search(&album.artist, &album.title, None)? } else { cat.search("", q.trim(), None)? };
            ids.iter().take(ANSWERED).map(|id| cat.release(id).map(|r| { let s = score(album, &r); (r, s) })).collect()
        };
        match one() {
            Ok(list) => found.extend(list.into_iter().map(|(r, s)| (cat.name(), r, s))),
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
    }
    if found.is_empty() {
        if let Some(e) = failed {
            return Err(e);
        }
    }
    found.sort_by(|a, b| b.2.total_cmp(&a.2));
    Ok(Value::Array(
        found
            .into_iter()
            .map(|(n, r, s)| json!({"source": crate::write::source(n, &r.id), "title": r.title, "artist": r.artist, "year": r.year, "tracks": r.tracks.len(), "score": s}))
            .collect(),
    ))
}

/// The scraper a source names (`<name>:release/<id>`), and the id.
pub fn by_source<'a, 'b>(cats: &'a [Arc<dyn Catalogue + Send + Sync>], source: &'b str) -> Option<(&'a dyn Catalogue, &'b str)> {
    let (name, id) = source.split_once(":release/")?;
    cats.iter().find(|c| c.name() == name).map(|c| (c.as_ref() as &dyn Catalogue, id))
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

/// A library's cue sheets (none when they can't be read).
fn cue_sheets(conn: &mut Conn, ns: &str) -> Vec<libvork::RecordView> {
    match conn.call(Request::Query { ns: ns.into(), terms: vec!["has:cue.tracks".into()], at: None }) {
        Ok(Response::Records { records }) => records,
        _ => vec![],
    }
}

/// One of a library's albums, by its key.
fn find_album(conn: &mut Conn, ns: &str, key: &str) -> Result<(Album, Vec<libvork::RecordView>), (u16, String)> {
    let records = match conn.call(Request::Query { ns: ns.into(), terms: vec!["has:audio.album".into()], at: None }).map_err(|e| (400, e))? {
        Response::Records { records } => records,
        _ => return Err((400, "no such library".into())),
    };
    let mut found = albums(&records);
    crate::album::find_wholes(&mut found, &cue_sheets(conn, ns));
    let album = found.into_iter().find(|a| a.key == key).ok_or((400, "no such album".to_string()))?;
    Ok((album, records))
}

/// One video of a library, and its record.
fn one_video(conn: &mut Conn, ns: &str, id: &str) -> Result<(crate::video::Video, libvork::RecordView), (u16, String)> {
    let r = conn.record(ns, id).ok_or((400u16, "no such video".to_string()))?;
    let v = crate::video::video(&r).ok_or((400u16, "not a video".to_string()))?;
    Ok((v, r))
}

/// A person's choice for a video (`{"ns","video","source"}`), written as theirs.
fn choose_video(conn: &mut Conn, cat: Option<&(dyn VideoCatalogue + Send + Sync)>, body: &str) -> Result<Value, (u16, String)> {
    let cat = cat.ok_or((400u16, "no TMDB key".to_string()))?;
    let v: Value = serde_json::from_str(body).map_err(|e| (400, e.to_string()))?;
    let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string).ok_or((400u16, format!("{k} missing")));
    let (ns, id, source) = (field("ns")?, field("video")?, field("source")?);
    let (video, _) = one_video(conn, &ns, &id)?;
    let outcome = crate::review::video_choice(&video, cat, &source).map_err(|e| (400, e))?;
    let poster_path = match &outcome {
        crate::vmatch::VOutcome::Film { film, .. } => film.poster.clone(),
        crate::vmatch::VOutcome::Episode { series, .. } => series.poster.clone(),
        crate::vmatch::VOutcome::NotFound => None,
    };
    let poster = poster_path.and_then(|p| cat.image(&p).ok().flatten()).and_then(|data| conn.put(data, &id).ok());
    let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let (_, now) = one_video(conn, &ns, &id)?;
    let step = crate::vmatch::video_step(cat.name(), &outcome, poster.as_deref(), &now, true).ok_or((400u16, "nothing to write".to_string()))?;
    conn.call(Request::Transaction { ns, steps: vec![step] }).map_err(|e| (502, e))?;
    Ok(json!({"ok": true}))
}

/// A library's albums and videos, one query each.
fn fetch(conn: &mut Conn, ns: &str) -> Result<(Vec<Album>, Vec<crate::video::Video>), (u16, String)> {
    let mut query = |term: &str| match conn.call(Request::Query { ns: ns.into(), terms: vec![term.into()], at: None }).map_err(|e| (400, e))? {
        Response::Records { records } => Ok(records),
        _ => Err((400u16, "no such library".to_string())),
    };
    let tracks = query("has:audio.album")?;
    let videos = query("type^=video/")?;
    let cues = query("has:cue.tracks")?;
    let mut found = albums(&tracks);
    crate::album::find_wholes(&mut found, &cues);
    Ok((found, crate::video::videos(&videos)))
}

/// A person saying the match they saw is right (`{"ns","kind","key","source"}`).
fn confirm(conn: &mut Conn, body: &str) -> Result<Value, (u16, String)> {
    let v: Value = serde_json::from_str(body).map_err(|e| (400, e.to_string()))?;
    let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string).ok_or((400u16, format!("{k} missing")));
    let (ns, kind, key, source) = (field("ns")?, field("kind")?, field("key")?, field("source")?);
    let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let (albums, videos) = fetch(conn, &ns)?;
    let steps = crate::review::confirm_steps(&albums, &videos, &kind, &key, &source).map_err(|e| (if e.starts_with("changed") { 409 } else { 400 }, e))?;
    conn.call(Request::Transaction { ns, steps }).map_err(|e| (502, e))?;
    Ok(json!({"ok": true}))
}

/// A person's choice: the release written into every track, as theirs.
fn choose(conn: &mut Conn, cats: &[Arc<dyn Catalogue + Send + Sync>], body: &str) -> Result<Value, (u16, String)> {
    let v: Value = serde_json::from_str(body).map_err(|e| (400, e.to_string()))?;
    let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string).ok_or((400u16, format!("{k} missing")));
    let (ns, key, source) = (field("ns")?, field("album")?, field("source")?);
    let (cat, id) = by_source(cats, &source).ok_or((400, "not a release of a scraper here".to_string()))?;
    let (album, records) = find_album(conn, &ns, &key)?;
    let release = cat.release(id).map_err(|e| (502, e))?;
    let first = album.tracks[0].id.clone();
    let cover = cover_cap(cat, id, &mut |data| conn.put(data, &first));
    let s = score(&album, &release);
    let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let steps = write_release(cat.name(), &album, &release, s, cover.as_deref(), &records, &mut |rid| conn.record(&ns, rid), true);
    conn.call(Request::Transaction { ns, steps }).map_err(|e| (502, e))?;
    Ok(json!({"ok": true}))
}

/// The scrapers a library chose, or every one when it chose none (a
/// person searching asks for it).
fn scrapers_of(conn: &mut Conn, all: &[(String, Arc<dyn Catalogue + Send + Sync>)], settings: &Path, ns: &str) -> Vec<Arc<dyn Catalogue + Send + Sync>> {
    let chosen = list(conn).into_iter().find(|l| l.name == ns).map(|l| load(settings).unwrap_or_default().scrapers(&l.address)).unwrap_or_default();
    let picked: Vec<_> = all.iter().filter(|(n, _)| chosen.contains(n)).map(|(_, c)| c.clone()).collect();
    if picked.is_empty() { all.iter().map(|(_, c)| c.clone()).collect() } else { picked }
}

/// Saves one library's tasks from the page, and wakes the scan.
fn save_settings(conn: &mut Conn, path: &Path, body: &str, wake: &mpsc::Sender<()>) -> Result<Value, (u16, String)> {
    let v: Value = serde_json::from_str(body).map_err(|e| (400, e.to_string()))?;
    let libs = list(conn);
    // A file that doesn't read isn't written over from here.
    let mut s = load(path).map_err(|e| (500, e))?;
    apply(&mut s, &libs, &v)?;
    save(path, &s).map_err(|e| (500, e))?;
    let _ = wake.send(());
    Ok(json!({"ok": true}))
}

const PAGE: &str = include_str!("page.html");

/// Answers the settings page, `/settings`, `/search` and `/choose` at
/// `addr` until the program ends.
pub fn serve(addr: &str, mut conn: Conn, all: Vec<(String, Arc<dyn Catalogue + Send + Sync>)>, video: Option<Arc<dyn VideoCatalogue + Send + Sync>>, settings: PathBuf, wake: mpsc::Sender<()>) -> Result<(), String> {
    let server = tiny_http::Server::http(addr).map_err(|e| format!("{addr}: {e}"))?;
    let header = tiny_http::Header::from_bytes("Content-Type", "application/json").expect("a header");
    let html = tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8").expect("a header");
    let cats: Vec<Arc<dyn Catalogue + Send + Sync>> = all.iter().map(|(_, c)| c.clone()).collect();
    for mut req in server.incoming_requests() {
        let host = req.headers().iter().find(|h| h.field.equiv("Host")).map(|h| h.value.as_str().to_string());
        if !req.remote_addr().is_some_and(|a| trusted(a.ip())) || !host_ok(host.as_deref()) {
            let _ = req.respond(tiny_http::Response::from_string("{}").with_status_code(403));
            continue;
        }
        let url = req.url().to_string();
        let path = url.split('?').next().unwrap_or_default().to_string();
        if req.method() == &tiny_http::Method::Get && path == "/" {
            let _ = req.respond(tiny_http::Response::from_string(PAGE).with_header(html.clone()));
            continue;
        }
        let json_body = json_request(req.headers().iter().find(|h| h.field.equiv("Content-Type")).map(|h| h.value.as_str()));
        let mut body = String::new();
        let read = std::io::Read::read_to_string(&mut std::io::Read::take(req.as_reader(), 64 << 10), &mut body);
        let answer: Result<Value, (u16, String)> = match (req.method(), path.as_str()) {
            (tiny_http::Method::Get, "/settings") => match load(&settings) {
                Ok(s) => Ok(settings_answer(&s, &list(&mut conn))),
                Err(e) => Err((500, e)),
            },
            (tiny_http::Method::Get, "/search") if !param(&url, "video").is_empty() => {
                let tmdb = video.as_deref().ok_or((400u16, "no TMDB key".to_string()));
                tmdb.and_then(|cat| {
                    let v = one_video(&mut conn, &param(&url, "ns"), &param(&url, "video"))?.0;
                    crate::review::video_search_answer(&v, cat, &param(&url, "q"), &param(&url, "as")).map_err(|e| (502, e))
                })
            }
            (tiny_http::Method::Get, "/search") => {
                let ns = param(&url, "ns");
                let these = scrapers_of(&mut conn, &all, &settings, &ns);
                find_album(&mut conn, &ns, &param(&url, "album")).and_then(|(album, _)| search_answer(&album, &these, &param(&url, "q")).map_err(|e| (502, e)))
            }
            (tiny_http::Method::Get, "/review") => fetch(&mut conn, &param(&url, "ns")).map(|(a, v)| Value::Array(crate::review::review(&a, &v))),
            (tiny_http::Method::Post, "/choose" | "/settings" | "/confirm") if !json_body => Err((415, "JSON only".into())),
            (tiny_http::Method::Post, _) if read.is_err() => Err((400, "unreadable body".into())),
            (tiny_http::Method::Post, "/choose") if serde_json::from_str::<Value>(&body).ok().is_some_and(|v| v.get("video").is_some()) => choose_video(&mut conn, video.as_deref(), &body),
            (tiny_http::Method::Post, "/choose") => choose(&mut conn, &cats, &body),
            (tiny_http::Method::Post, "/confirm") => confirm(&mut conn, &body),
            (tiny_http::Method::Post, "/settings") => save_settings(&mut conn, &settings, &body, &wake),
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
        Album { key: "/A/Album\0album".into(), title: "Album".into(), artist: "Artist".into(), tracks, whole: None }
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
        let v = search_answer(&album(), &[Arc::new(Two)], "").unwrap();
        let list = v.as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["source"], "musicbrainz:release/plain");
        assert_eq!(list[0]["tracks"], 3);
        assert_eq!(list[0]["score"], 1.0);
        assert_eq!(list[0]["year"], 2001);
    }

    struct Named(&'static str, u32);

    impl Catalogue for Named {
        fn name(&self) -> &'static str {
            self.0
        }
        fn search(&self, _: &str, _: &str, _: Option<usize>) -> Result<Vec<String>, String> {
            Ok(vec![format!("{}-rel", self.0)])
        }
        fn release(&self, id: &str) -> Result<Release, String> {
            Ok(release(id, self.1))
        }
        fn cover(&self, _: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
    }

    fn libs() -> Vec<crate::libraries::Lib> {
        vec![
            crate::libraries::Lib { name: "music".into(), address: "addr-m".into(), writable: true },
            crate::libraries::Lib { name: "photos".into(), address: "addr-p".into(), writable: false },
        ]
    }

    #[test]
    fn settings_answer_lists_writability() {
        let mut s = crate::settings::Settings::default();
        apply(&mut s, &libs(), &serde_json::json!({"address": "addr-m", "tasks": [{"type": "scraper", "scraper": "musicbrainz"}]})).unwrap();
        let v = settings_answer(&s, &libs());
        assert_eq!(v["scrapers"][0]["id"], "musicbrainz");
        assert_eq!(v["libraries"][0]["name"], "music");
        assert_eq!(v["libraries"][0]["writable"], true);
        assert_eq!(v["libraries"][0]["tasks"][0]["scraper"], "musicbrainz");
        assert_eq!(v["libraries"][1]["writable"], false);
        assert_eq!(v["libraries"][1]["tasks"], serde_json::json!([]));
        assert_eq!(s.libraries["addr-m"].name, "music");
    }

    #[test]
    fn a_read_only_library_is_refused() {
        let mut s = crate::settings::Settings::default();
        let e = apply(&mut s, &libs(), &serde_json::json!({"address": "addr-p", "tasks": [{"type": "scraper", "scraper": "musicbrainz"}]})).unwrap_err();
        assert_eq!(e.0, 400);
        assert!(s.libraries.is_empty());
        assert_eq!(apply(&mut s, &libs(), &serde_json::json!({"address": "nowhere", "tasks": []})).unwrap_err().0, 400);
    }

    #[test]
    fn an_unknown_scraper_is_refused() {
        let mut s = crate::settings::Settings::default();
        let e = apply(&mut s, &libs(), &serde_json::json!({"address": "addr-m", "tasks": [{"type": "scraper", "scraper": "discogs"}]})).unwrap_err();
        assert_eq!(e.0, 400);
        assert!(s.libraries.is_empty());
    }

    #[test]
    fn other_tasks_are_kept_as_sent() {
        let mut s = crate::settings::Settings::default();
        let t = serde_json::json!({"type": "translator", "to": ["et"]});
        apply(&mut s, &libs(), &serde_json::json!({"address": "addr-m", "tasks": [t.clone()]})).unwrap();
        assert_eq!(s.libraries["addr-m"].tasks, vec![t]);
    }

    #[test]
    fn search_ranks_answers_of_every_scraper() {
        let cats: Cats = vec![Arc::new(Named("a", 12)), Arc::new(Named("b", 3))];
        let v = search_answer(&album(), &cats, "").unwrap();
        let list = v.as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["source"], "b:release/b-rel");
        assert_eq!(list[1]["source"], "a:release/a-rel");
    }

    #[test]
    fn a_choice_names_its_scraper() {
        let cats: Cats = vec![Arc::new(Named("a", 3)), Arc::new(Named("b", 3))];
        assert_eq!(by_source(&cats, "b:release/x").map(|(c, id)| (c.name(), id)), Some(("b", "x")));
        assert!(by_source(&cats, "discogs:release/x").is_none());
        assert!(by_source(&cats, "nonsense").is_none());
    }

    #[test]
    fn only_addresses_and_own_names_as_host() {
        assert!(host_ok(Some("198.18.109.235:8743")));
        assert!(host_ok(Some("127.0.0.1:8743")));
        assert!(host_ok(Some("localhost:8743")));
        assert!(host_ok(Some("[::1]:8743")));
        assert!(host_ok(Some("truenas.vork:8743")));
        assert!(host_ok(Some("truenas.vork")));
        assert!(!host_ok(Some("evil.example.com:8743")));
        assert!(!host_ok(Some("vork.example.com")));
        assert!(!host_ok(None));
    }
}
