//! Read-only access to the libraries' files for another program on the same
//! machine that holds a token: Home Assistant's media browser (the
//! vork_storage integration) on the add-on's node. `/media/libraries`,
//! `/media/list?ns=&dir=`, `/media/file?ns=&path=` (with byte ranges, for
//! seeking in a video). Nothing here changes anything.
//!
//! The token (`--media-token-file`, `VORK_WEB_MEDIA_TOKEN`) comes as
//! `Authorization: Bearer <token>`; without one set, these paths don't exist.

use std::io::Read;

use serde_json::{json, Value};
use tiny_http::{Method, Request, Response};
use vork_desktop_core::Daemon;
use vork_web::q;

use crate::header;

/// Content moves to the client in pieces this large.
const PIECE: u64 = 1 << 20;

/// Whether `req` carries `token` (compared in constant time).
pub fn authorized(req: &Request, token: &str) -> bool {
    let Some(h) = req.headers().iter().find(|h| h.field.equiv("Authorization")) else { return false };
    let Some(given) = h.value.as_str().strip_prefix("Bearer ") else { return false };
    let (a, b) = (given.trim().as_bytes(), token.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

fn json_answer(v: &Value, status: u16) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_data(v.to_string().into_bytes())
        .with_status_code(status)
        .with_header(header("Content-Type", "application/json"))
        .with_header(header("Cache-Control", "no-store"))
}

/// Answers a `/media/` request already let in.
pub fn handle(req: Request) {
    let url = req.url().to_string();
    let path = url.split('?').next().unwrap_or("");
    let head = *req.method() == Method::Head;
    if *req.method() != Method::Get && !head {
        let _ = req.respond(json_answer(&json!({ "error": "read only" }), 405));
        return;
    }
    let d = Daemon::new();
    match path {
        "/media/libraries" => {
            let v = match d.libraries() {
                Ok(Value::Array(all)) => json!(all
                    .iter()
                    .filter(|l| l["name"] != "me")
                    .map(|l| json!({ "name": l["name"], "for": l["for"], "public": l["public"] }))
                    .collect::<Vec<_>>()),
                Ok(_) => json!([]),
                Err(e) => return void(req.respond(json_answer(&json!({ "error": e }), 503))),
            };
            let _ = req.respond(json_answer(&v, 200));
        }
        "/media/list" => {
            let dir = q(&url, "dir");
            let v = match d.list(&q(&url, "ns"), if dir.is_empty() { "/" } else { &dir }) {
                Ok(entries) => json!(entries
                    .iter()
                    .map(|e| json!({
                        "name": e.name, "path": e.path, "dir": e.dir, "size": e.size, "mtime_ms": e.mtime_ms,
                        "type": if e.dir { "inode/directory" } else { content_type(&e.name) },
                    }))
                    .collect::<Vec<_>>()),
                Err(e) => return void(req.respond(json_answer(&json!({ "error": e }), 404))),
            };
            let _ = req.respond(json_answer(&v, 200));
        }
        "/media/file" => file(req, d, &q(&url, "ns"), &q(&url, "path"), head),
        _ => {
            let _ = req.respond(json_answer(&json!({ "error": "no such call" }), 404));
        }
    }
}

fn void<T>(_: T) {}

fn file(req: Request, d: Daemon, ns: &str, path: &str, head: bool) {
    let (cap, size) = match d.file_cap(ns, path) {
        Ok(f) => f,
        Err(e) => return void(req.respond(json_answer(&json!({ "error": e }), 404))),
    };
    let range = req.headers().iter().find(|h| h.field.equiv("Range")).map(|h| h.value.as_str().to_string());
    let (status, span) = match range {
        None => (200, 0..size),
        Some(r) => match byte_range(&r, size) {
            Some(span) => (206, span),
            None => {
                let r = Response::empty(416).with_header(header("Content-Range", &format!("bytes */{size}")));
                return void(req.respond(r));
            }
        },
    };
    let len = span.end - span.start;
    let name = path.rsplit('/').next().unwrap_or("");
    let body: Box<dyn Read + Send> = match cap {
        Some(cap) if !head => Box::new(Pieces { d, ns: ns.into(), cap, pos: span.start, end: span.end, buf: Vec::new(), at: 0 }),
        _ => Box::new(std::io::empty()),
    };
    let mut r = Response::new(status.into(), Vec::new(), body, Some(len as usize), None)
        .with_header(header("Content-Type", content_type(name)))
        .with_header(header("Accept-Ranges", "bytes"))
        .with_header(header("Cache-Control", "private, max-age=300"));
    if status == 206 {
        r = r.with_header(header("Content-Range", &format!("bytes {}-{}/{size}", span.start, span.end - 1)));
    }
    let _ = req.respond(r);
}

/// A file's content read from vorkd a piece at a time, as the client takes it.
struct Pieces {
    d: Daemon,
    ns: String,
    cap: String,
    pos: u64,
    end: u64,
    buf: Vec<u8>,
    at: usize,
}

impl Read for Pieces {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.at == self.buf.len() {
            if self.pos >= self.end {
                return Ok(0);
            }
            let n = (self.end - self.pos).min(PIECE);
            self.buf = self.d.read_piece(&self.ns, &self.cap, self.pos, n).map_err(std::io::Error::other)?;
            if self.buf.is_empty() {
                return Err(std::io::Error::other("vorkd returned nothing"));
            }
            self.pos += self.buf.len() as u64;
            self.at = 0;
        }
        let n = out.len().min(self.buf.len() - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// `Range: bytes=a-b` (one range) within `size`.
fn byte_range(header: &str, size: u64) -> Option<std::ops::Range<u64>> {
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || size == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => (size.saturating_sub(n.parse().ok()?), size),
        (a, "") => (a.parse().ok()?, size),
        (a, b) => (a.parse().ok()?, b.parse::<u64>().ok()?.saturating_add(1).min(size)),
    };
    (start < end && start < size).then_some(start..end)
}

/// A file's type by its name, for players and the media browser.
pub fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" | "heif" => "image/heic",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "flac" => "audio/flac",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(byte_range("bytes=0-99", 1000), Some(0..100));
        assert_eq!(byte_range("bytes=900-", 1000), Some(900..1000));
        assert_eq!(byte_range("bytes=-100", 1000), Some(900..1000));
        assert_eq!(byte_range("bytes=0-5000", 1000), Some(0..1000));
        assert_eq!(byte_range("bytes=1000-", 1000), None);
        assert_eq!(byte_range("bytes=0-1,5-6", 1000), None);
    }

    #[test]
    fn types() {
        assert_eq!(content_type("IMG_1.JPG"), "image/jpeg");
        assert_eq!(content_type("a.mkv"), "video/x-matroska");
        assert_eq!(content_type("noext"), "application/octet-stream");
    }
}
