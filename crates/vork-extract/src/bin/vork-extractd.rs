//! `vork-extractd [--store DIR] [--token-file FILE] [--via NODE] [--ns NS[,NS]] [--every SECS] [--once] [--jobs N]`:
//! watches the user's libraries and writes what's in new content as
//! attributes (ADR-0023), as BeOS filled in a file's attributes when it
//! arrived. An app of the user's own node like any other: with a token
//! (`vork app add extract --ns … --write --keys …`) it sees and writes only
//! what that allows; without one it's the owner and looks at every library
//! but `me`. One node of the user's running it is enough: the attributes
//! reach the others as they sync. With `--via` it describes the libraries of
//! another node of the user's (one that admitted this one), reading only
//! the parts of files it needs over the network.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::Duration;

use libvork::{AttrValue, Client, RecordView, Request, Response, TxStep};
use vork_extract::{extract, is_extracted_key, marker, thumbnails, MARKER};

fn usage() -> ! {
    eprintln!("vork-extractd [--store DIR] [--token-file FILE] [--via NODE] [--ns NS[,NS]] [--every SECS] [--once] [--jobs N]");
    std::process::exit(2)
}

struct Conn {
    rt: tokio::runtime::Runtime,
    client: Client,
    store: PathBuf,
    token: Option<String>,
    via: Option<String>,
}

impl Conn {
    fn open(rt: &tokio::runtime::Runtime, store: &PathBuf, token: &Option<String>, via: &Option<String>) -> Result<Client, String> {
        rt.block_on(async {
            match token {
                Some(t) => Client::connect_app(store, t).await,
                None => Client::connect(store).await,
            }
        })
        .map(|c| c.via(via.clone()))
        .map_err(|e| e.to_string())
    }

    fn call(&mut self, req: Request) -> Result<Response, String> {
        let r = match self.rt.block_on(self.client.call(req.clone())) {
            Ok(r) => r,
            Err(_) => {
                // The daemon restarted: connect again once.
                self.client = Self::open(&self.rt, &self.store, &self.token, &self.via)?;
                self.rt.block_on(self.client.call(req)).map_err(|e| e.to_string())?
            }
        };
        match r {
            Response::Error { message } => Err(message),
            r => Ok(r),
        }
    }
}

/// Pictures larger than this get no thumbnails (they'd be read whole).
const MAX_PICTURE: u64 = 64 << 20;

/// How much is read from the daemon at a time.
const PIECE: u64 = 256 << 10;

/// A record's content as `Read + Seek`, fetched from the daemon a piece at
/// a time as the extractors ask for it (a lazy library fetches only those).
struct Content<'a> {
    conn: &'a mut Conn,
    ns: String,
    cap: String,
    size: u64,
    pos: u64,
    piece: (u64, Vec<u8>),
}

impl Read for Content<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let (start, data) = &self.piece;
        if self.pos < *start || self.pos >= start + data.len() as u64 {
            let len = PIECE.min(self.size - self.pos);
            let req = Request::ReadRange { cap: self.cap.clone(), ns: Some(self.ns.clone()), offset: self.pos, len, wait_ms: 30_000 };
            match self.conn.call(req) {
                Ok(Response::Range { data }) if !data.is_empty() => self.piece = (self.pos, data),
                Ok(_) => return Err(std::io::Error::other("no content")),
                Err(e) => return Err(std::io::Error::other(e)),
            }
        }
        let (start, data) = &self.piece;
        let from = (self.pos - start) as usize;
        let n = buf.len().min(data.len() - from);
        buf[..n].copy_from_slice(&data[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Content<'_> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::End(n) => self.size as i128 + n as i128,
            SeekFrom::Current(n) => self.pos as i128 + n as i128,
        };
        if pos < 0 {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        self.pos = pos as u64;
        Ok(self.pos)
    }
}

fn attr<'a>(r: &'a RecordView, key: &str) -> Option<&'a AttrValue> {
    r.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// Records described per commit. One commit per record made each one a new
/// version of the library, published to its nodes and answered by every live
/// query (a music library's 17,000 files: a version every few seconds for a
/// day, and Music Assistant re-reading the whole library after each).
const BATCH: usize = 100;

/// A batch is committed after this long even if it isn't full, so a few new
/// files don't wait for the rest.
const BATCH_TIME: Duration = Duration::from_secs(15);

/// What reading a record's content gave: attributes to set, extracted keys
/// the new content no longer has, and the blocks if thumbnails were made.
struct Extraction {
    attrs: Vec<(String, AttrValue)>,
    unset: Vec<String>,
    blocks: Option<Vec<String>>,
}

/// The marker the record's content attributes should carry now.
fn content_mark(r: &RecordView, cap: &str) -> String {
    let mime = match attr(r, "type") { Some(AttrValue::Str(t)) => t.as_str(), _ => "" };
    let path = match attr(r, "path") { Some(AttrValue::Str(p)) => Some(p.as_str()), _ => None };
    format!("{}{}", marker(cap), vork_extract::reread_suffix(mime, path))
}

/// Whether the record has content whose attributes are out of date.
fn content_is_stale(r: &RecordView) -> bool {
    let Some(cap) = r.blocks.first() else { return false };
    // A video described before ffmpeg was here gets its thumbnails now.
    let is_video = matches!(attr(r, "type"), Some(AttrValue::Str(t)) if t.starts_with("video/"));
    let video_wants_thumbs = is_video && attr(r, "block:thumb").is_none() && vork_extract::ffmpeg_available();
    let mark = content_mark(r, cap);
    !(matches!(attr(r, MARKER), Some(AttrValue::Str(m)) if *m == mark) && !video_wants_thumbs)
}

/// What brings one record up to date, as a transaction step (thumbnails are
/// stored already): what its content gives when that's stale, then its derived
/// keys (ADR-0041) from the attributes as they will be after this step, in
/// the same step. `Ok(None)`: it was up to date. `sheets` are the library's
/// cue sheets.
fn update(conn: &mut Conn, ns: &str, r: &RecordView, sheets: &[libvork::cue::Sheet]) -> Result<Option<TxStep>, String> {
    update_with(r, sheets, |r| extract_content(conn, ns, r))
}

/// [`update`], with the reading of content as a function (called only when
/// the record's content attributes are stale).
fn update_with(r: &RecordView, sheets: &[libvork::cue::Sheet], extract_content: impl FnOnce(&RecordView) -> Result<Option<Extraction>, String>) -> Result<Option<TxStep>, String> {
    let extraction = if content_is_stale(r) { extract_content(r)? } else { None };
    let (mut attrs, mut unset, blocks) = match extraction {
        Some(e) => (e.attrs, e.unset, e.blocks),
        None => (Vec::new(), Vec::new(), None),
    };
    // The attributes as they will be after this step.
    let mut after: Vec<(String, AttrValue)> = r.attrs.iter().filter(|(k, _)| !unset.contains(k) && !attrs.iter().any(|(a, _)| a == k)).cloned().collect();
    after.extend(attrs.iter().cloned());
    let sheet = vork_extract::derived_sheet(&after, sheets);
    let (set, gone) = vork_extract::derived_changes(&after, sheet.as_ref());
    attrs.extend(set);
    unset.extend(gone);
    // Only what changes: the same values again would be a new version.
    attrs.retain(|(k, v)| attr(r, k) != Some(v));
    if attrs.is_empty() && unset.is_empty() && blocks.is_none() {
        return Ok(None);
    }
    // Attributes and blocks in one step.
    Ok(Some(TxStep::Set { id: r.id.clone(), attrs, unset, data: None, blocks }))
}

/// Reads the record's content for what's in it. `None`: nothing to read
/// (no size to go by).
fn extract_content(conn: &mut Conn, ns: &str, r: &RecordView) -> Result<Option<Extraction>, String> {
    let Some(cap) = r.blocks.first() else { return Ok(None) };
    let mime = match attr(r, "type") { Some(AttrValue::Str(t)) => t.as_str(), _ => "" };
    let path = match attr(r, "path") { Some(AttrValue::Str(p)) => Some(p.as_str()), _ => None };
    let mark = content_mark(r, cap);
    let size = match attr(r, "size") {
        Some(AttrValue::Int(n)) if *n > 0 => *n as u64,
        _ => return Ok(None),
    };
    let (found, picture) = {
        let mut content = Content { conn, ns: ns.into(), cap: cap.clone(), size, pos: 0, piece: (0, Vec::new()) };
        let name = [attr(r, "path"), attr(r, "name")].into_iter().flatten().find_map(|v| if let AttrValue::Str(s) = v { Some(s.clone()) } else { None });
        let found = extract(&mut content, size, name.as_deref());
        // Nothing could be read (not here, and its holders unreachable):
        // left for a later look rather than marked as empty.
        if content.piece.1.is_empty() {
            return Err("its content isn't reachable now".into());
        }
        // A picture is read whole for its thumbnails (ADR-0026).
        let mut picture = Vec::new();
        if found.kind == Some("image") && size <= MAX_PICTURE && content.seek(SeekFrom::Start(0)).is_ok() {
            content.read_to_end(&mut picture).map_err(|e| e.to_string())?;
        }
        // A video: a frame taken by ffmpeg, reading only the parts it needs.
        if found.kind == Some("video") && vork_extract::ffmpeg_available() {
            let secs = found.attrs.iter().find_map(|(k, v)| match (k.as_str(), v) {
                ("duration", AttrValue::Int(n)) => Some(*n),
                _ => None,
            });
            picture = vork_extract::video_frame_from(&mut content, size, secs).unwrap_or_default();
            if picture.is_empty() && std::env::var_os("VORK_EXTRACT_DEBUG").is_some() {
                eprintln!("{ns} {}: no frame from ffmpeg", name_of(r));
            }
        }
        (found, picture)
    };
    let mut attrs = found.attrs.clone();
    // What it is, when nothing says yet: its MIME type (ADR-0025).
    if attr(r, "type").is_none() {
        if let Some(AttrValue::Str(mime)) = found.attrs.iter().find(|(k, _)| k == "mime").map(|(_, v)| v) {
            attrs.push(("type".into(), AttrValue::Str(mime.clone())));
        }
    }
    // A file typed only now gets its type's suffix.
    let mark = match found.attrs.iter().find(|(k, _)| k == "mime").map(|(_, v)| v) {
        Some(AttrValue::Str(m)) if mime.is_empty() => format!("{mark}{}", vork_extract::reread_suffix(m, path)),
        _ => mark,
    };
    attrs.push((MARKER.into(), AttrValue::Str(mark)));
    // One's own video, not a film: said once, when nothing says yet (a
    // person's or a classifier's word is kept). An Immich import is.
    if found.kind == Some("video") && attr(r, "media.kind").is_none() && (found.personal || attr(r, "immich.id").is_some()) {
        attrs.push(("media.kind".into(), AttrValue::Str("personal".into())));
    }
    // Thumbnails: stored, then named by role after the content (ADR-0026).
    let orientation = found.attrs.iter().find_map(|(k, v)| match (k.as_str(), v) {
        ("exif.orientation", AttrValue::Int(o)) => Some(*o),
        _ => None,
    });
    let mut blocks = None;
    if let Some((thumb, preview)) = (!picture.is_empty()).then(|| thumbnails(&picture, orientation)).flatten() {
        let mut caps = vec![cap.clone()];
        for data in [thumb, preview] {
            match conn.call(Request::Put { data, public: false, compress: false, publish: false, record: Some(r.id.clone()) })? {
                Response::Put { cap } => caps.push(cap),
                other => return Err(format!("unexpected answer to Put: {other:?}")),
            }
        }
        // Blocks other programs added (a cover) stay, after these.
        let (caps, named) = vork_extract::merge_blocks(&r.blocks, &r.attrs, caps, &["thumb", "preview"]);
        attrs.extend(named);
        blocks = Some(caps);
    }
    // What earlier content had and this one hasn't.
    let unset: Vec<String> = r.attrs.iter().map(|(k, _)| k).filter(|k| is_extracted_key(k) && !attrs.iter().any(|(a, _)| a == *k)).cloned().collect();
    Ok(Some(Extraction { attrs, unset, blocks }))
}

fn name_of(r: &RecordView) -> String {
    attr(r, "path").map(libvork_text).unwrap_or_else(|| r.id.clone())
}

/// Commits a batch as one transaction. If it's refused (a record deleted
/// meanwhile), each step goes on its own, so one doesn't hold up the rest.
/// The number committed.
fn commit(conn: &mut Conn, ns: &str, batch: &mut Vec<(String, TxStep)>) -> usize {
    if batch.is_empty() {
        return 0;
    }
    let steps: Vec<TxStep> = batch.iter().map(|(_, s)| s.clone()).collect();
    if conn.call(Request::Transaction { ns: ns.into(), steps }).is_ok() {
        return std::mem::take(batch).len();
    }
    let mut done = 0;
    for (name, step) in std::mem::take(batch) {
        match conn.call(Request::Transaction { ns: ns.into(), steps: vec![step] }) {
            Ok(_) => done += 1,
            Err(e) => eprintln!("{ns} {name}: {e}"),
        }
    }
    done
}

/// Records described in one library before the others get their turn (a
/// library of 95,000 map tiles doesn't hold up a few new photos).
const TURN: usize = 500;

/// Whether this node (or app) may write to `ns`: else describing it is
/// only refused.
fn writable(conn: &mut Conn, ns: &str) -> bool {
    match conn.call(Request::NsInfo { ns: ns.into() }) {
        Ok(Response::Namespace(v)) => v.writers.iter().any(|(w, rights)| *w == v.own_writer && rights.iter().any(|r| r == "write")),
        // Not answered (an app's token may not ask): try, as before.
        _ => true,
    }
}

/// Records described at once, each worker on a connection of its own
/// (`--jobs`). One at a time, reading each picture whole and making its
/// thumbnails in turn, a 30,000-photo import took days.
const DEFAULT_JOBS: usize = 4;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime")
}

/// A library's records as one pass reads them, and where its next turn
/// starts: a big library (half a million addresses) is read once per pass,
/// not once per [`TURN`].
struct Pass {
    records: Vec<RecordView>,
    sheets: Vec<libvork::cue::Sheet>,
    start: usize,
}

/// Where the next turn starts after workers fetched up to `next` of `len`
/// records (each worker's last fetch may overshoot); None: the pass is over.
fn resume_at(next: usize, len: usize) -> Option<usize> {
    (next < len).then_some(next)
}

/// Describes what's new in `ns`, up to [`TURN`] records, `jobs` at a time:
/// (described, failed, whether there's more). The workers only read and
/// store thumbnails; the attributes are committed here, [`BATCH`] at a time.
/// `pass` carries a library's records from one turn to the next.
fn scan(conn: &mut Conn, ns: &str, jobs: usize, pass: &mut Option<Pass>) -> Result<(usize, usize, bool), String> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    if pass.is_none() {
        let records = match conn.call(Request::Query { ns: ns.into(), terms: vec![], at: None })? {
            Response::Records { records } => records,
            _ => return Ok((0, 0, false)),
        };
        // Every record gets its derived keys (ADR-0041), not only files; the cue
        // sheets of the library, made once, tell a music file its album.
        let sheets = vork_extract::cue_sheets(&records);
        *pass = Some(Pass { records, sheets, start: 0 });
    }
    let p = pass.as_ref().expect("read above");
    let (records, sheets) = (&p.records, &p.sheets);
    let mut more = false;
    let (mut done, mut failed) = (0, 0);
    let mut batch: Vec<(String, TxStep)> = Vec::new();
    let next = AtomicUsize::new(p.start);
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let (tx, rx) = std::sync::mpsc::channel::<(String, Result<Option<TxStep>, String>)>();
        for _ in 0..jobs.max(1) {
            let tx = tx.clone();
            let (store, token, via) = (conn.store.clone(), conn.token.clone(), conn.via.clone());
            let (records, sheets, next, stop) = (records, sheets, &next, &stop);
            s.spawn(move || {
                let rt = runtime();
                let client = match Conn::open(&rt, &store, &token, &via) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tx.send(("(a worker's connection)".into(), Err(e)));
                        return;
                    }
                };
                let mut own = Conn { rt, client, store, token, via };
                while !stop.load(Relaxed) {
                    let Some(r) = records.get(next.fetch_add(1, Relaxed)) else { break };
                    if tx.send((name_of(r), update(&mut own, ns, r, sheets))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let mut since = std::time::Instant::now();
        for (name, result) in rx {
            match result {
                Ok(Some(step)) => {
                    if batch.is_empty() {
                        since = std::time::Instant::now();
                    }
                    batch.push((name, step));
                }
                Ok(None) => {}
                Err(e) => {
                    failed += 1;
                    eprintln!("{ns} {name}: {e}");
                }
            }
            if batch.len() >= BATCH || (!batch.is_empty() && since.elapsed() >= BATCH_TIME) {
                let n = batch.len();
                let ok = commit(conn, ns, &mut batch);
                done += ok;
                failed += n - ok;
            }
            // A turn's worth: what's under way finishes, nothing new starts.
            if done + failed + batch.len() >= TURN && !stop.load(Relaxed) {
                stop.store(true, Relaxed);
                more = true;
            }
        }
    });
    let n = batch.len();
    let ok = commit(conn, ns, &mut batch);
    done += ok;
    failed += n - ok;
    let len = records.len();
    match resume_at(next.load(Relaxed), len) {
        Some(start) => {
            pass.as_mut().expect("read above").start = start;
            more = true;
        }
        None => {
            *pass = None;
            more = false;
        }
    }
    Ok((done, failed, more))
}

fn libvork_text(v: &AttrValue) -> String {
    match v {
        AttrValue::Str(s) => s.clone(),
        other => format!("{other:?}"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone());
    for a in &args {
        if a.starts_with("--") && !["--store", "--token-file", "--via", "--ns", "--every", "--once", "--jobs"].contains(&a.as_str()) {
            usage();
        }
    }
    let store = flag("--store").map(PathBuf::from).unwrap_or_else(libvork::default_store_dir);
    let token = flag("--token-file")
        .map(|f| std::fs::read_to_string(&f).unwrap_or_else(|e| panic!("{f}: {e}")).trim().to_string())
        .or_else(|| std::env::var("VORK_EXTRACT_TOKEN").ok());
    let only: Option<Vec<String>> = flag("--ns").map(|s| s.split(',').map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect());
    let every = Duration::from_secs(flag("--every").and_then(|s| s.parse().ok()).unwrap_or(5));
    let once = args.iter().any(|a| a == "--once");
    let via = flag("--via");
    let jobs = flag("--jobs").and_then(|s| s.parse().ok()).filter(|&n| n >= 1).unwrap_or(DEFAULT_JOBS);

    let rt = runtime();
    let client = loop {
        match Conn::open(&rt, &store, &token, &via) {
            Ok(c) => break c,
            Err(e) if once => {
                eprintln!("vork-extractd: {e}");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("vork-extractd: {e}; trying again");
                std::thread::sleep(every * 2);
            }
        }
    };
    let mut conn = Conn { rt, client, store, token, via };
    eprintln!("vork-extractd: watching {}", only.as_ref().map_or("every library".into(), |o| o.join(", ")));

    // Each library's change count when last looked at.
    let mut seen: HashMap<String, u64> = HashMap::new();
    // A library's pass under way, kept from one turn to its next.
    let mut passes: HashMap<String, Pass> = HashMap::new();
    // Each pass's library count when it began: what others changed while a
    // long pass went on is looked at in the next one.
    let mut began: HashMap<String, u64> = HashMap::new();
    loop {
        let names = match conn.call(Request::Namespaces) {
            Ok(Response::Names { names }) => names,
            Ok(_) => Vec::new(),
            Err(e) => {
                eprintln!("vork-extractd: {e}");
                Vec::new()
            }
        };
        for ns in names.into_iter().filter(|n| n != "me" && only.as_ref().is_none_or(|o| o.contains(n))) {
            let count = match conn.call(Request::Watch { ns: ns.clone(), since: 0, timeout_ms: 0 }) {
                Ok(Response::Changed { count }) => count,
                _ => continue,
            };
            if seen.get(&ns) == Some(&count) {
                continue;
            }
            if !writable(&mut conn, &ns) {
                // Looked at again when it changes (a grant arriving changes it).
                seen.insert(ns, count);
                continue;
            }
            let mut more = false;
            began.entry(ns.clone()).or_insert(count);
            let mut pass = passes.remove(&ns);
            let scanned = scan(&mut conn, &ns, jobs, &mut pass);
            if let Some(p) = pass {
                passes.insert(ns.clone(), p);
            }
            match scanned {
                Ok((0, 0, m)) => more = m,
                Ok((done, failed, m)) => {
                    more = m;
                    eprintln!("{ns}: {done} record(s) described{}{}", if failed > 0 { format!(", {failed} to look at again") } else { String::new() }, if m { "; more next turn" } else { "" })
                }
                Err(e) => eprintln!("{ns}: {e}"),
            }
            if more {
                continue; // not marked seen: the next round goes on with it
            }
            // A pass of one turn: its own writes change the count too, and the
            // next look finds them done. A longer one: others' changes made
            // meanwhile were maybe read before they came, so the next round
            // looks again (finding its own writes done, and stopping).
            let first = began.remove(&ns).unwrap_or(count);
            let count = if first == count {
                match conn.call(Request::Watch { ns: ns.clone(), since: 0, timeout_ms: 0 }) {
                    Ok(Response::Changed { count }) => count,
                    _ => count,
                }
            } else {
                first
            };
            seen.insert(ns, count);
        }
        if once {
            break;
        }
        std::thread::sleep(every);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(blocks: &[&str], attrs: &[(&str, AttrValue)]) -> RecordView {
        RecordView { id: "00".repeat(16), attrs: attrs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(), blocks: blocks.iter().map(|b| b.to_string()).collect() }
    }

    fn s(v: &str) -> AttrValue {
        AttrValue::Str(v.into())
    }

    fn never(_: &RecordView) -> Result<Option<Extraction>, String> {
        panic!("its content is described already")
    }

    #[test]
    fn a_pass_goes_on_where_the_last_turn_ended() {
        // Workers fetched up to index 812 of 2000: the next turn starts there.
        assert_eq!(resume_at(812, 2000), Some(812));
        // Past the end (each worker's last fetch overshoots): the pass is over.
        assert_eq!(resume_at(2003, 2000), None);
        assert_eq!(resume_at(2000, 2000), None);
    }

    #[test]
    fn moved_file_is_derived_again() {
        // The content marker is current; only the path changed.
        let mark = format!("{}-v3", marker("cap1")); // a Matroska video, read again once for its kind
        let r = rec(
            &["cap1"],
            &[("path", s("/Movies/Heat (1995)/Heat (1995).mkv")), ("size", AttrValue::Int(10)), (MARKER, s(&mark)), ("type", s("video/x-matroska")), ("block:thumb", s("t")), ("file.title", s("Old")), ("file.kind", s("movie"))],
        );
        let Some(TxStep::Set { attrs, unset, .. }) = update_with(&r, &[], never).unwrap() else { panic!("no step") };
        assert!(attrs.iter().any(|(k, v)| k == "file.title" && *v == s("Heat")), "{attrs:?}");
        assert!(!attrs.iter().any(|(k, _)| k == "file.kind"), "{attrs:?}");
        assert!(unset.is_empty());
    }

    #[test]
    fn records_without_content_are_derived() {
        let r = rec(&[], &[("name", s("The Smith")), ("phone", s("+372 5555 1234"))]);
        let Some(TxStep::Set { attrs, blocks, .. }) = update_with(&r, &[], never).unwrap() else { panic!("no step") };
        assert!(blocks.is_none());
        assert!(attrs.iter().any(|(k, _)| k == "sort.name") && attrs.iter().any(|(k, _)| k == "phone.norm"), "{attrs:?}");
        assert!(attrs.iter().any(|(k, v)| k == "derived" && *v == AttrValue::Int(1)));
    }

    #[test]
    fn an_importers_find_on_a_record_without_path_is_kept() {
        let find = AttrValue::List(vec![s("ta"), s("tallinn")]);
        let r = rec(&[], &[("title", s("Tallinn")), ("find", find), ("cell.12", s("12/1/1"))]);
        let Some(TxStep::Set { attrs, unset, .. }) = update_with(&r, &[], never).unwrap() else { panic!("no step") };
        assert!(unset.is_empty(), "{unset:?}");
        assert!(!attrs.iter().any(|(k, _)| k == "find" || k.starts_with("cell.")), "{attrs:?}");
        assert!(attrs.iter().any(|(k, _)| k == "sort.title"), "{attrs:?}");
    }

    #[test]
    fn current_record_needs_nothing() {
        let mut r = rec(&[], &[("name", s("Smith")), ("phone", s("+372 5555 1234"))]);
        let Some(TxStep::Set { attrs, .. }) = update_with(&r, &[], never).unwrap() else { panic!() };
        r.attrs.extend(attrs);
        assert!(update_with(&r, &[], never).unwrap().is_none());
    }

    #[test]
    fn derived_keys_follow_what_extraction_finds() {
        // Stale content: extraction adds a geo; the cells come in the same step.
        let r = rec(&["cap1"], &[("path", s("/p/a.jpg")), ("size", AttrValue::Int(10))]);
        let found = |_: &RecordView| Ok(Some(Extraction { attrs: vec![("geo".into(), AttrValue::List(vec![AttrValue::Float(59.4), AttrValue::Float(24.7)]))], unset: vec![], blocks: None }));
        let Some(TxStep::Set { attrs, .. }) = update_with(&r, &[], found).unwrap() else { panic!() };
        assert!(attrs.iter().any(|(k, _)| k == "geo") && attrs.iter().any(|(k, _)| k == "cell.12"), "{attrs:?}");
    }
}
