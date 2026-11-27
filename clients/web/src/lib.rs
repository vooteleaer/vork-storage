//! vork-web's pages and their JSON API, for the web server (`vork-web`) and
//! for vØrk storage's own window (`vork-storage-window`), which serves the
//! same page from memory. Each call goes to the core (`core::api`), which
//! talks to vorkd.

use serde_json::{json, Value};
use vork_desktop_core::api;

/// The page.
pub const PAGE: &str = include_str!("index.html");
/// Its script (`/app.js`).
pub const SCRIPT: &str = include_str!("app.js");
/// vØrk storage's icon (`/icon.svg`).
pub const ICON: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#22c3a6"/><stop offset="1" stop-color="#4f8dff"/></linearGradient></defs><rect width="64" height="64" rx="18" fill="url(#g)"/><g fill="none" stroke="#fff" stroke-width="3.6" stroke-linecap="round"><ellipse cx="32" cy="19" rx="14" ry="5.5"/><path d="M18 19v26c0 3 6.3 5.5 14 5.5S46 48 46 45V19"/><path d="M18 32c0 3 6.3 5.5 14 5.5S46 35 46 32"/></g></svg>"##;

fn ok_or(r: Result<Value, String>) -> (Value, u16) {
    match r {
        Ok(v) => (v, 200),
        Err(e) => (json!({ "error": e }), 400),
    }
}

fn s<'a>(body: &'a Value, key: &str) -> &'a str {
    body.get(key).and_then(Value::as_str).unwrap_or("")
}

/// A GET's query value.
pub fn q(url: &str, key: &str) -> String {
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| unescape(v))
        .unwrap_or_default()
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                if let Ok(x) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(x);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The JSON API: what each path does with the core.
pub fn api_call(post: bool, url: &str, body: &Value) -> (Value, u16) {
    let path = url.split('?').next().unwrap_or("");
    let done = |r: Result<(), String>| ok_or(r.map(|_| json!({ "ok": true })));
    let text = |r: Result<String, String>| ok_or(r.map(|t| json!({ "text": t })));
    match (post, path) {
        (false, "/api/status") => (api::status(), 200),
        (false, "/api/heard") => (api::heard(), 200),
        (false, "/api/network") => (api::network(), 200),
        (false, "/api/settings") => (api::settings(), 200),
        (false, "/api/members") => (api::members(&q(url, "ns")), 200),
        (false, "/api/invites") => (api::invites(&q(url, "ns")), 200),
        (false, "/api/paths") => (api::paths(&q(url, "ns")), 200),
        (false, "/api/link") => text(api::link(&q(url, "ns"))),
        (false, "/api/reports") => (api::crash_reports(), 200),
        (false, "/api/report") => text(api::crash_text(&q(url, "path"))),
        (true, "/api/open") => text(api::open_link(s(body, "link"))),
        (true, "/api/join") => text(api::join(s(body, "address"))),
        (true, "/api/create") => done(api::create_library(s(body, "name"), &api::purpose_words(s(body, "for")))),
        (true, "/api/keep") => done(api::keep(s(body, "ns"), body["all"].as_bool().unwrap_or(false))),
        (true, "/api/favorite") => done(api::favorite(s(body, "ns"), body["on"].as_bool().unwrap_or(false))),
        (true, "/api/announce") => done(api::announce(s(body, "ns"), body["on"].as_bool().unwrap_or(false))),
        (true, "/api/invite") => text(api::invite(s(body, "ns"), s(body, "role"), body["days"].as_u64().unwrap_or(7) as u32)),
        (true, "/api/cancel-invite") => done(api::cancel_invite(s(body, "ns"), s(body, "id"))),
        (true, "/api/nickname") => done(api::set_nickname(s(body, "ns"), s(body, "writer"), s(body, "name"))),
        (true, "/api/remove-member") => done(api::remove_member(s(body, "ns"), s(body, "writer"))),
        (true, "/api/leave") => done(api::leave(s(body, "ns"))),
        (true, "/api/delete") => done(api::delete_library(s(body, "ns"))),
        (true, "/api/settings") => done(api::save_settings(&body["values"].to_string())),
        (true, "/api/report") => done(api::crash_report("user", "web", s(body, "text"))),
        // The vØrk node vØrk storage runs on: its connections and configuration.
        (false, "/api/network/config") => (api::network_config(), 200),
        (true, "/api/network/config") => ok_or(api::save_network_config(s(body, "text")).map(|live| json!({ "ok": true, "live": live }))),
        (true, "/api/network/add") => done(api::add_connection(s(body, "name"), s(body, "host"), body["port"].as_u64().unwrap_or(0))),
        (true, "/api/network/switch") => done(api::set_connection(s(body, "name"), body["on"].as_bool().unwrap_or(false))),
        (true, "/api/network/remove") => done(api::remove_connection(s(body, "name"))),
        _ => (json!({ "error": "no such call" }), 404),
    }
}

/// What a path of the page answers, without HTTP: the page, its script and
/// icon, or an API call (`post` the body of a POST, `None` for a GET). The
/// status, the content type and the body.
pub fn answer(path: &str, post: Option<&[u8]>) -> (u16, &'static str, Vec<u8>) {
    let bare = path.split('?').next().unwrap_or("");
    match bare {
        "" | "/" | "/index.html" => (200, "text/html; charset=utf-8", PAGE.as_bytes().to_vec()),
        "/app.js" => (200, "text/javascript; charset=utf-8", SCRIPT.as_bytes().to_vec()),
        "/icon.svg" => (200, "image/svg+xml", ICON.as_bytes().to_vec()),
        p if p.starts_with("/api/") => {
            let body = post.map(|b| serde_json::from_slice(b).unwrap_or(Value::Null)).unwrap_or(Value::Null);
            let (v, status) = api_call(post.is_some(), path, &body);
            (status, "application/json", v.to_string().into_bytes())
        }
        _ => (404, "text/plain; charset=utf-8", b"no such page".to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries() {
        assert_eq!(q("/api/members?ns=my%20music&x=1", "ns"), "my music");
        assert_eq!(q("/api/report?path=/rtr-2/a+b.txt", "path"), "/rtr-2/a b.txt");
        assert_eq!(q("/api/status", "ns"), "");
    }

    #[test]
    fn pages() {
        assert!(ICON.starts_with("<svg"));
        assert_eq!(answer("/", None).0, 200);
        assert!(answer("/app.js", None).1.starts_with("text/javascript"));
        assert_eq!(answer("/nothing", None).0, 404);
    }
}
