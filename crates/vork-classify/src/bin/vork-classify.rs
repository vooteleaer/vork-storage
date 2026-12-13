//! vork-classify: matches music albums, films and episodes in the
//! libraries it may write with the scrapers its settings choose for each,
//! and writes the best match into the records, with how sure it is
//! (ADR-0039). It reads attributes only.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use libvork::{Request, Response};
use vork_classify::conn::Conn;
use vork_classify::album::{albums, Album};
use vork_classify::catalogue::{scraper, Catalogue, SCRAPERS};
use vork_classify::libraries::{chosen, list};
use vork_classify::tmdb::{Tmdb, VideoCatalogue};
use vork_classify::video::videos;
use vork_classify::vmatch::{checked_step, decide_video, video_needs_work, video_step, Lookups, VOutcome};
use vork_classify::artist::{photo_steps, release_to_look_up, Photos};
use vork_classify::write::{checked_steps, cover_cap, decide_all, needs_work, write_release, Outcome, WRITES};

type Cats = Vec<Arc<dyn Catalogue + Send + Sync>>;

fn usage() -> ! {
    eprintln!("vork-classify [--store DIR] [--token-file FILE] [--via NODE] [--settings FILE] [--ns NS[,NS]] [--every SECS] [--once] [--again] [--listen ADDR] [--tmdb-key-file FILE]");
    std::process::exit(2)
}

/// A library unchanged is still looked at this often: unsure matches are
/// tried again after a while.
const LOOK_AGAIN: Duration = Duration::from_secs(24 * 3600);

/// Matches one album and writes the result: what happened, for the log.
fn classify(conn: &mut Conn, cats: &Cats, ns: &str, album: &Album, records: &[libvork::RecordView]) -> Result<Option<String>, String> {
    let (outcome, i) = decide_all(album, cats)?;
    let cat = cats[i].as_ref();
    match outcome {
        Outcome::Wait => Ok(None),
        Outcome::NotFound => {
            let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
            conn.call(Request::Transaction { ns: ns.into(), steps: checked_steps(album) })?;
            Ok(Some("not found".into()))
        }
        Outcome::Matched { release, score } => {
            let first = album.tracks[0].id.clone();
            let cover = cover_cap(cat, &release.id, &mut |data| conn.put(data, &first));
            // Checked against the records as they are now, one album at a time.
            let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
            let s = write_release(cat.name(), album, &release, score, cover.as_deref(), records, &mut |id| conn.record(ns, id), false);
            if s.is_empty() {
                return Ok(None);
            }
            conn.call(Request::Transaction { ns: ns.into(), steps: s })?;
            Ok(Some(format!("matched {score:.2} ({})", vork_classify::write::source(cat.name(), &release.id))))
        }
    }
}

/// Looks at every album of a library: (matched or looked for, failed).
/// `again`: albums looked for lately are looked for again (after the
/// matching improved); sure matches and a person's still aren't.
fn scan(conn: &mut Conn, cats: &Cats, ns: &str, again: bool) -> Result<(usize, usize), String> {
    let records = match conn.call(Request::Query { ns: ns.into(), terms: vec!["has:audio.album".into()], at: None })? {
        Response::Records { records } => records,
        _ => return Ok((0, 0)),
    };
    // Cue sheets, for albums that are one file.
    let cues = match conn.call(Request::Query { ns: ns.into(), terms: vec!["has:cue.tracks".into()], at: None })? {
        Response::Records { records } => records,
        _ => vec![],
    };
    let mut found = albums(&records);
    vork_classify::album::find_wholes(&mut found, &cues);
    let now = vork_classify::write::now_ms();
    let (mut done, mut failed) = (0, 0);
    for album in found {
        let checked = if again { None } else { album.tracks.iter().filter_map(|t| t.checked).min() };
        let score = album.tracks.iter().filter(|t| !t.by_person).filter_map(|t| t.matched).reduce(f64::min);
        if !needs_work(&album, checked, now, score) {
            continue;
        }
        match classify(conn, cats, ns, &album, &records) {
            Ok(Some(what)) => {
                eprintln!("{ns} {}: {what}", album.title);
                done += 1;
            }
            Ok(None) => {}
            Err(e) if vork_classify::catalogue::busy(&e) => {
                // MusicBrainz busy past the retries: a pause, then on.
                eprintln!("{ns} {}: {e}; tried again next time", album.title);
                failed += 1;
                std::thread::sleep(Duration::from_secs(60));
            }
            Err(e) => {
                // Down or unreachable: the rest waits for the next pass.
                eprintln!("{ns} {}: {e}; the rest next time", album.title);
                failed += 1;
                break;
            }
        }
    }
    Ok((done, failed))
}

/// Artists' photos for a library's matched albums: each release's artist
/// looked up once, each photo stored once, written into their tracks.
fn scan_artists(conn: &mut Conn, photos: &dyn Photos, ns: &str) -> Result<(usize, usize), String> {
    let records = match conn.call(Request::Query { ns: ns.into(), terms: vec!["has:media.source".into()], at: None })? {
        Response::Records { records } => records,
        _ => return Ok((0, 0)),
    };
    let now = vork_classify::write::now_ms();
    let mut by_release: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for r in &records {
        if let Some(rel) = release_to_look_up(r, now) {
            by_release.entry(rel).or_default().push(r.id.clone());
        }
    }
    let mut stored: HashMap<String, Option<String>> = HashMap::new();
    let (mut done, mut failed) = (0, 0);
    for (release, ids) in by_release {
        let looked = photos.release_artist(&release).and_then(|artist| {
            let cap = match &artist {
                None => None,
                Some(a) => match stored.get(a) {
                    Some(c) => c.clone(),
                    None => {
                        let cap = photos.photo(a)?.and_then(|data| conn.put(data, &ids[0]).ok());
                        stored.insert(a.clone(), cap.clone());
                        cap
                    }
                },
            };
            Ok((artist, cap))
        });
        let (artist, cap) = match looked {
            Ok(v) => v,
            Err(e) if vork_classify::catalogue::busy(&e) => {
                eprintln!("{ns} artist of {release}: {e}; tried again next time");
                failed += 1;
                std::thread::sleep(Duration::from_secs(60));
                continue;
            }
            Err(e) => {
                eprintln!("{ns} artist of {release}: {e}; the rest next time");
                failed += 1;
                break;
            }
        };
        // Written from the records as they are now, not as the query found them.
        let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
        let fresh: Vec<libvork::RecordView> = ids.iter().filter_map(|id| conn.record(ns, id)).filter(|r| release_to_look_up(r, now).as_deref() == Some(release.as_str())).collect();
        let steps = photo_steps(&fresh.iter().collect::<Vec<_>>(), artist.as_deref(), cap.as_deref(), now);
        if !steps.is_empty() {
            conn.call(Request::Transaction { ns: ns.into(), steps })?;
            done += 1;
        }
    }
    Ok((done, failed))
}

/// Matches one video and writes the result: what happened, for the log.
fn classify_video(conn: &mut Conn, cat: &dyn VideoCatalogue, ns: &str, v: &vork_classify::video::Video, snapshot: &libvork::RecordView, lookups: &mut Lookups, posters: &mut HashMap<String, Option<String>>) -> Result<Option<String>, String> {
    let outcome = decide_video(v, cat, lookups)?;
    let poster_path = match &outcome {
        VOutcome::NotFound => {
            let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
            conn.call(Request::Transaction { ns: ns.into(), steps: vec![checked_step(v)] })?;
            return Ok(Some("not found".into()));
        }
        VOutcome::Film { film, .. } => film.poster.clone(),
        VOutcome::Episode { series, .. } => series.poster.clone(),
    };
    // A poster stored once, shared by every record that shows it.
    let poster = match poster_path {
        Some(p) => match posters.get(&p) {
            Some(cap) => cap.clone(),
            None => {
                let cap = cat.image(&p).ok().flatten().and_then(|data| conn.put(data, &v.id).ok());
                posters.insert(p, cap.clone());
                cap
            }
        },
        None => None,
    };
    // Checked against the record as it is now: its file unchanged, no person's choice meanwhile.
    let _writing = WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(now) = conn.record(ns, &v.id) else { return Ok(None) };
    if now.blocks.first() != snapshot.blocks.first() || vork_classify::video::video(&now).is_some_and(|n| n.by_person) {
        return Ok(None);
    }
    let Some(step) = video_step(cat.name(), &outcome, poster.as_deref(), &now, false) else { return Ok(None) };
    conn.call(Request::Transaction { ns: ns.into(), steps: vec![step] })?;
    let (score, source) = match &outcome {
        VOutcome::Film { film, score } => (*score, format!("{}:movie/{}", cat.name(), film.id)),
        VOutcome::Episode { series, season, episode, score } => (*score, format!("{}:tv/{}/season/{season}/episode/{}", cat.name(), series.id, episode.number)),
        VOutcome::NotFound => unreachable!(),
    };
    Ok(Some(format!("matched {score:.2} ({source})")))
}

/// Looks at every film and episode of a library: (matched or looked for, failed).
fn scan_videos(conn: &mut Conn, cat: &dyn VideoCatalogue, ns: &str, again: bool) -> Result<(usize, usize), String> {
    let records = match conn.call(Request::Query { ns: ns.into(), terms: vec!["type^=video/".into()], at: None })? {
        Response::Records { records } => records,
        _ => return Ok((0, 0)),
    };
    let now = vork_classify::write::now_ms();
    let (mut lookups, mut posters) = (Lookups::default(), HashMap::new());
    let (mut done, mut failed) = (0, 0);
    for v in videos(&records) {
        if !video_needs_work(&v, now, again) {
            continue;
        }
        let Some(snapshot) = records.iter().find(|r| r.id == v.id) else { continue };
        match classify_video(conn, cat, ns, &v, snapshot, &mut lookups, &mut posters) {
            Ok(Some(what)) => {
                eprintln!("{ns} {}: {what}", v.path);
                done += 1;
            }
            Ok(None) => {}
            Err(e) if vork_classify::catalogue::busy(&e) => {
                eprintln!("{ns} {}: {e}; tried again next time", v.path);
                failed += 1;
                std::thread::sleep(Duration::from_secs(60));
            }
            Err(e) => {
                eprintln!("{ns} {}: {e}; the rest next time", v.path);
                failed += 1;
                break;
            }
        }
    }
    Ok((done, failed))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone());
    for a in &args {
        if a.starts_with("--") && !["--store", "--token-file", "--via", "--settings", "--ns", "--every", "--once", "--again", "--listen", "--tmdb-key-file"].contains(&a.as_str()) {
            usage();
        }
    }
    let store = flag("--store").map(PathBuf::from).unwrap_or_else(libvork::default_store_dir);
    let token = flag("--token-file")
        .map(|f| std::fs::read_to_string(&f).unwrap_or_else(|e| panic!("{f}: {e}")).trim().to_string())
        .or_else(|| std::env::var("VORK_CLASSIFY_TOKEN").ok());
    let only: Option<Vec<String>> = flag("--ns").map(|s| s.split(',').map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect());
    let every = Duration::from_secs(flag("--every").and_then(|s| s.parse().ok()).unwrap_or(60));
    let once = args.iter().any(|a| a == "--once");
    let again = args.iter().any(|a| a == "--again");
    let via = flag("--via");
    // The owner's own TMDB key: never in a library nor in a log.
    let tmdb_key = flag("--tmdb-key-file")
        .map(|f| std::fs::read_to_string(&f).unwrap_or_else(|e| panic!("{f}: {e}")).trim().to_string())
        .or_else(|| std::env::var("VORK_CLASSIFY_TMDB_KEY").ok())
        .filter(|k| !k.is_empty());
    let settings_path = flag("--settings").map(PathBuf::from).unwrap_or_else(|| store.join("classify.json"));

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    let client = loop {
        match Conn::open(&rt, &store, &token, &via) {
            Ok(c) => break c,
            Err(e) if once => {
                eprintln!("vork-classify: {e}");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("vork-classify: {e}; trying again");
                std::thread::sleep(every.min(Duration::from_secs(10)));
            }
        }
    };
    let mut conn = Conn { rt, client, store, token, via };
    // One of each scraper, shared, so each keeps to its service's rate.
    let ua = format!("vork-classify/{} ( https://github.com/vooteleaer/vork-storage )", env!("CARGO_PKG_VERSION"));
    let all: Vec<(String, Arc<dyn Catalogue + Send + Sync>)> = SCRAPERS.iter().filter_map(|(n, _)| scraper(n, &ua).map(|c| (n.to_string(), c))).collect();
    let tmdb = tmdb_key.as_deref().map(|k| Arc::new(Tmdb::new(&ua, k)));
    let photos = vork_classify::catalogue::MusicBrainz::new(&ua);
    let pick = |names: &[String]| -> Cats { names.iter().filter_map(|n| all.iter().find(|(k, _)| k == n).map(|(_, c)| c.clone())).collect() };
    // Saved settings wake the loop.
    let (wake, woken) = mpsc::channel::<()>();
    // Searches and choices from the owner's devices, on a connection of their own.
    if let Some(addr) = flag("--listen") {
        let (all, store, token, via, settings, wake) = (all.clone(), conn.store.clone(), conn.token.clone(), conn.via.clone(), settings_path.clone(), wake.clone());
        let video: Option<Arc<dyn VideoCatalogue + Send + Sync>> = tmdb.clone().map(|t| t as Arc<dyn VideoCatalogue + Send + Sync>);
        std::thread::spawn(move || loop {
            match Conn::connect(store.clone(), token.clone(), via.clone()).and_then(|c| vork_classify::serve::serve(&addr, c, all.clone(), video.clone(), settings.clone(), wake.clone())) {
                Ok(()) => break,
                Err(e) => {
                    eprintln!("vork-classify: {e}");
                    std::thread::sleep(Duration::from_secs(30));
                }
            }
        });
    }
    eprintln!("vork-classify: {}", only.as_ref().map_or(format!("libraries chosen in {}", settings_path.display()), |o| format!("MusicBrainz on {}", o.join(", "))));

    // Each library's change count, and when, at the last look.
    let mut seen: HashMap<String, (u64, Instant)> = HashMap::new();
    loop {
        let libs = list(&mut conn);
        // Settings read before each library, so a change counts at once.
        let choose = || -> Vec<(String, Vec<String>)> {
            match &only {
                Some(o) => libs.iter().filter(|l| l.writable && o.contains(&l.name)).map(|l| (l.name.clone(), vec!["musicbrainz".to_string()])).collect(),
                None => match vork_classify::settings::load(&settings_path) {
                    Ok(s) => chosen(&s, &libs),
                    Err(e) => {
                        eprintln!("vork-classify: {e}; nothing chosen");
                        Vec::new()
                    }
                },
            }
        };
        for (ns, _) in choose() {
            let Some((_, scrapers)) = choose().into_iter().find(|(n, _)| *n == ns) else { continue };
            let count = match conn.call(Request::Watch { ns: ns.clone(), since: 0, timeout_ms: 0 }) {
                Ok(Response::Changed { count }) => count,
                _ => continue,
            };
            if seen.get(&ns).is_some_and(|(c, at)| *c == count && at.elapsed() < LOOK_AGAIN) {
                continue;
            }
            eprintln!("{ns}: looking with {}", scrapers.join(", "));
            let music = pick(&scrapers);
            if !music.is_empty() {
                match scan(&mut conn, &music, &ns, again) {
                    Ok((0, 0)) => {}
                    Ok((done, failed)) => eprintln!("{ns}: {done} album(s) looked at{}", if failed > 0 { format!(", {failed} to try again") } else { String::new() }),
                    Err(e) => eprintln!("{ns}: {e}"),
                }
            }
            if scrapers.iter().any(|s| s == "musicbrainz") {
                match scan_artists(&mut conn, &photos, &ns) {
                    Ok((0, 0)) => {}
                    Ok((done, failed)) => eprintln!("{ns}: {done} album(s)' artists looked up{}", if failed > 0 { format!(", {failed} to try again") } else { String::new() }),
                    Err(e) => eprintln!("{ns}: {e}"),
                }
            }
            if scrapers.iter().any(|s| s == "tmdb") {
                match &tmdb {
                    None => eprintln!("{ns}: TMDB chosen, but no key (--tmdb-key-file)"),
                    Some(t) => match scan_videos(&mut conn, t.as_ref(), &ns, again) {
                        Ok((0, 0)) => {}
                        Ok((done, failed)) => eprintln!("{ns}: {done} video(s) looked at{}", if failed > 0 { format!(", {failed} to try again") } else { String::new() }),
                        Err(e) => eprintln!("{ns}: {e}"),
                    },
                }
            }
            // Its own writes change the count too.
            let count = match conn.call(Request::Watch { ns: ns.clone(), since: 0, timeout_ms: 0 }) {
                Ok(Response::Changed { count }) => count,
                _ => count,
            };
            seen.insert(ns, (count, Instant::now()));
        }
        if once {
            break;
        }
        // A save from the settings page: every chosen library looked at again.
        if vork_classify::settings::wait_for_wake(&woken, every) {
            seen.clear();
        }
    }
}
