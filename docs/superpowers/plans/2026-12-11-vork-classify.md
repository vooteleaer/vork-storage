# vork-classify (music) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A program, vork-classify, that matches music albums in the user's chosen libraries against MusicBrainz, writes the result into each track's record with a confidence score and the album's cover, and answers live searches from the user's own devices so a person can correct a match.

**Architecture:** A new crate `crates/vork-classify` in this workspace: a library (album grouping, scoring, a MusicBrainz client behind a trait, the record writes) and a binary (the library loop, as vork-extractd's, plus a small HTTP search server). It reads attributes only and never opens content blocks. vork-extractd changes in two ways: it reads MusicBrainz IDs from tags, and it keeps blocks other programs added.

**Tech Stack:** Rust 2024 (workspace), libvork (local API), `ureq` 2 with rustls (catalogue requests, static musl build), `tiny_http` 0.12 and `serde_json` (both already in Cargo.lock), lofty 0.22 (in vork-extract).

**Spec:** `docs/adr/0039-classify.md` (approved 2026-12-11).

## Global Constraints

- vork-classify reads only records' attributes (`path`, `name`, `type`, `duration`, `audio.*`, `media.*`) and never reads content blocks (no `ReadRange` on a record's content).
- It writes only `media.*` keys and the `block:cover` block. Never a record with `media.by = "person"`, except through `/choose` (a person's choice).
- Keys: `media.kind = "track"`, `media.title`, `media.year`, `media.source = "musicbrainz:release/<id>"`, `media.recording = "musicbrainz:recording/<id>"`, `media.match` (Float 0.0–1.0), `media.by = "person"`, `media.checked` (Int, ms since 1970, when last matched), `block:cover` (Int, block index).
- A result is written whatever its score.
- A file's own MusicBrainz release ID wins: `media.match = 1.0`.
- MusicBrainz: at most one request a second; User-Agent `vork-classify/<version> ( https://github.com/vooteleaer/vork-storage )`, never the user's name or address.
- No Google. Catalogues: MusicBrainz (`https://musicbrainz.org/ws/2/`) and the Cover Art Archive (`https://coverartarchive.org/`).
- Only the libraries the token or `--ns` names are looked at.
- The search server answers only 127.0.0.1 and the vØrk range 198.18.0.0/16.
- Repo docs, comments and commits in English; commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **Albums split over disc folders** (`Album/CD1`, `Album/Disc 2`) should be one album, not two half-albums that each score low. Test: Task 3 `discs_in_sibling_folders_are_one_album`.
2. **Compilations** (album artist "Various Artists", each track its own artist) should be one album. Test: Task 3 `compilation_is_one_album`.
3. **Names differing only in punctuation, case or dashes** ("85–92" vs "85-92", "The Beatles" vs "Beatles, The") should still match. Test: Task 4 `names_match_across_punctuation`.
4. **Tracks without `duration` yet** (vork-extractd hasn't reached them) should leave the album for later, with nothing written. Test: Task 6 `album_without_lengths_waits`.
5. **MusicBrainz down or refusing (503)** should write nothing and try the album again later. Test: Task 6 `catalogue_error_writes_nothing`.

---

### Task 1: vork-extractd keeps other programs' blocks and reads MusicBrainz IDs

**Files:**
- Modify: `crates/vork-extract/src/lib.rs` (new `pub fn merge_blocks`; `media()` reads MB IDs)
- Modify: `crates/vork-extract/src/bin/vork-extractd.rs:190-205` (use `merge_blocks` where `blocks = Some(caps)` is built)
- Test: `crates/vork-extract/src/lib.rs` tests module

**Interfaces:**
- Produces: `pub fn merge_blocks(old: &[String], old_attrs: &[(String, AttrValue)], own: Vec<String>, own_roles: &[&str]) -> (Vec<String>, Vec<(String, AttrValue)>)`. `old` is the record's block caps and `old_attrs` its attributes. `own` holds the extractor's caps: content first, then one per role in `own_roles` (`["thumb", "preview"]`). It returns the new cap list and the `block:<role>` attributes to set. Blocks named by other roles (`block:cover`, …) are kept after the extractor's own, renumbered. Task 6 uses it.
- Produces: attributes `audio.mb.release` and `audio.mb.recording` (Str), from lofty `ItemKey::MusicBrainzReleaseId` and `ItemKey::MusicBrainzRecordingId`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn other_programs_blocks_are_kept() {
    let old = vec!["content".into(), "thumb0".into(), "prev0".into(), "cover".into()];
    let attrs = vec![("block:thumb".into(), AttrValue::Int(1)), ("block:preview".into(), AttrValue::Int(2)), ("block:cover".into(), AttrValue::Int(3))];
    let (caps, set) = merge_blocks(&old, &attrs, vec!["content".into(), "thumb1".into(), "prev1".into()], &["thumb", "preview"]);
    assert_eq!(caps, vec!["content", "thumb1", "prev1", "cover"]);
    assert!(set.contains(&("block:cover".into(), AttrValue::Int(3))));
    assert!(set.contains(&("block:thumb".into(), AttrValue::Int(1))));
}

#[test]
fn a_cover_added_before_thumbnails_moves_after_them() {
    let old = vec!["content".into(), "cover".into()];
    let attrs = vec![("block:cover".into(), AttrValue::Int(1))];
    let (caps, set) = merge_blocks(&old, &attrs, vec!["content".into(), "t".into(), "p".into()], &["thumb", "preview"]);
    assert_eq!(caps, vec!["content", "t", "p", "cover"]);
    assert!(set.contains(&("block:cover".into(), AttrValue::Int(3))));
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test --release -p vork-extract other_programs_blocks`
Expected: FAIL, `merge_blocks` not found.

- [ ] **Step 3: Implement `merge_blocks` and use it in `update()`**

In `update()`, replace `blocks = Some(caps)` and the two `block:thumb`/`block:preview` pushes with `merge_blocks(&r.blocks, &r.attrs, caps, &["thumb", "preview"])`, then push its attributes. In `media()`, when `tags` is true, add `audio.mb.release` and `audio.mb.recording` from the ItemKeys above (`audio.` is already in `KEYS`).

- [ ] **Step 4: Run the crate's tests**

Run: `cargo test --release -p vork-extract`
Expected: all pass (13 before + 2).

- [ ] **Step 5: Commit**

```bash
git add crates/vork-extract
git commit -m "vork-extractd: keep other programs' blocks; MusicBrainz IDs from tags"
```

### Task 2: Crate skeleton and the records' view of an album

**Files:**
- Create: `crates/vork-classify/Cargo.toml` (deps: `libvork` path, `vork-extract` path, `ureq = { version = "2", default-features = false, features = ["tls", "json"] }`, `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`, `tiny_http = "0.12"`, `tokio = { version = "1", features = ["rt"] }`)
- Create: `crates/vork-classify/src/lib.rs` (`pub mod album; pub mod score; pub mod catalogue; pub mod write;`)
- Create: `crates/vork-classify/src/album.rs`
- Modify: root `Cargo.toml` (add `crates/vork-classify` to `members` and `default-members`)

**Interfaces:**
- Produces, in `album.rs`:
  - `pub struct Track { pub id: String, pub title: String, pub artist: String, pub disc: u32, pub number: u32, pub secs: Option<u32>, pub mb_release: Option<String>, pub mb_recording: Option<String>, pub by_person: bool, pub source: Option<String> }`
  - `pub struct Album { pub key: String, pub title: String, pub artist: String, pub tracks: Vec<Track> }` with tracks sorted by (disc, number, path). `key` is a stable id: the album's folder (the parent of disc folders) plus `\0` plus the normalized title.
  - `pub fn track(r: &RecordView) -> Option<Track>`: None without `audio.album`.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn a_record_becomes_a_track() {
    let r = rec("id1", &[("path", s("/Aphex Twin/SAW 85-92/01 Xtal.flac")), ("audio.album", s("Selected Ambient Works 85-92")),
        ("audio.artist", s("Aphex Twin")), ("audio.track", i(1)), ("duration", i(293)), ("audio.mb.release", s("abc"))]);
    let t = track(&r).unwrap();
    assert_eq!((t.number, t.disc, t.secs, t.mb_release.as_deref()), (1, 1, Some(293), Some("abc")));
    assert!(track(&rec("id2", &[("path", s("/x.flac"))])).is_none());
}
```
(`rec`, `s` and `i` are small test helpers that build a `RecordView`.)

- [ ] **Step 2: Run to see it fail**: `cargo test --release -p vork-classify a_record_becomes`. Expected: FAIL (doesn't compile).
- [ ] **Step 3: Implement `track()`**. `disc` defaults to 1, and so does `number` when absent. `by_person` is `media.by == "person"`.
- [ ] **Step 4: Run**: same command. Expected: PASS.
- [ ] **Step 5: Commit**: `git add Cargo.toml Cargo.lock crates/vork-classify && git commit -m "vork-classify: crate, a record's view as a track"`

### Task 3: Grouping tracks into albums

**Files:**
- Modify: `crates/vork-classify/src/album.rs`

**Interfaces:**
- Consumes: `Track`, `track()` (Task 2).
- Produces: `pub fn albums(records: &[RecordView]) -> Vec<Album>`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn discs_in_sibling_folders_are_one_album() {
    // /A/Album/CD1/01.flac, /A/Album/CD2/01.flac, album "Album", artist "A", audio.disc 1 and 2
    let a = albums(&[track_rec("1", "/A/Album/CD1/01.flac", "Album", "A", 1, 1), track_rec("2", "/A/Album/CD2/01.flac", "Album", "A", 2, 1)]);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].tracks.len(), 2);
}

#[test]
fn compilation_is_one_album() {
    // albumartist "Various Artists", two tracks by different artists in one folder
    let a = albums(&compilation_records());
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].artist, "Various Artists");
}

#[test]
fn same_title_in_two_folders_is_two_albums() {
    // "Greatest Hits" by A in /A/Greatest Hits and by B in /B/Greatest Hits
    assert_eq!(albums(&two_greatest_hits()).len(), 2);
}
```

- [ ] **Step 2: Run to see them fail**: `cargo test --release -p vork-classify albums`. Expected: FAIL.
- [ ] **Step 3: Implement `albums()`**. Group by (album folder, normalized `audio.album`, album artist). Use `audio.albumartist` when present, else the artist the tracks share. The album folder is the track's parent folder, or that folder's parent when the parent's name matches `(?i)^(cd|disc|disk)\s*\d+$`.
- [ ] **Step 4: Run**: same. Expected: PASS.
- [ ] **Step 5: Commit**: `git commit -am "vork-classify: tracks grouped into albums"`

### Task 4: Scoring an album against a release

**Files:**
- Create: `crates/vork-classify/src/score.rs`

**Interfaces:**
- Produces:
  - `pub struct Release { pub id: String, pub title: String, pub artist: String, pub year: Option<i64>, pub tracks: Vec<ReleaseTrack> }`
  - `pub struct ReleaseTrack { pub recording: String, pub title: String, pub disc: u32, pub number: u32, pub secs: Option<u32> }`
  - `pub fn normalize(s: &str) -> String`
  - `pub fn score(album: &Album, release: &Release) -> f64`

The scoring formula decides what "sure" means, so it is pinned here:

```
name    = (normalize(album.title) == normalize(release.title)) as f64 * 0.5
        + (normalize(album.artist) == normalize(release.artist)) as f64 * 0.5
lengths = if album.tracks.len() != release.tracks.len() { 0 }
          else { share of positions (in disc, number order) whose lengths
                 differ by at most max(3 s, 2 %); a track without a length
                 on either side counts as not agreeing }
score   = 0.2 * name + 0.8 * lengths
```

`normalize`: lowercase; Unicode dashes become `-`; drop punctuation other than `-`; collapse whitespace; move a leading "the " to nothing; drop a trailing ", the".

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn exact_release_scores_one() { assert_eq!(score(&ten_track_album(), &matching_release()), 1.0); }
#[test] fn one_length_off_in_ten() { assert!((score(&ten_track_album(), &release_with_one_track_30s_longer()) - 0.92).abs() < 1e-9); }
#[test] fn other_track_count_keeps_only_the_name() { assert!((score(&ten_track_album(), &eleven_track_deluxe()) - 0.2).abs() < 1e-9); }
#[test] fn names_match_across_punctuation() {
    assert_eq!(normalize("Selected Ambient Works 85–92"), normalize("Selected Ambient Works 85-92"));
    assert_eq!(normalize("The Beatles"), normalize("Beatles, The"));
}
```

- [ ] **Step 2: Run to see them fail**: `cargo test --release -p vork-classify score`. Expected: FAIL.
- [ ] **Step 3: Implement `normalize` and `score`** as above.
- [ ] **Step 4: Run**: same. Expected: PASS.
- [ ] **Step 5: Commit**: `git commit -am "vork-classify: scoring an album against a release"`

### Task 5: The catalogue: MusicBrainz and the Cover Art Archive

**Files:**
- Create: `crates/vork-classify/src/catalogue.rs`
- Create: `crates/vork-classify/tests/fixtures/mb-search.json`, `mb-release.json` (real answers saved once by the implementer: a search for `release:"Selected Ambient Works 85-92" AND artist:"Aphex Twin"`, and the lookup of its first result)

**Interfaces:**
- Consumes: `Release`, `ReleaseTrack` (Task 4).
- Produces:
  - `pub trait Catalogue { fn search(&self, artist: &str, title: &str, tracks: Option<usize>) -> Result<Vec<String>, String>; fn release(&self, id: &str) -> Result<Release, String>; fn cover(&self, id: &str) -> Result<Option<Vec<u8>>, String>; }`. `search` returns release ids, best first.
  - `pub struct MusicBrainz` with `pub fn new(user_agent: &str) -> Self`, implementing `Catalogue`.
  - `pub fn parse_search(json: &str) -> Result<Vec<String>, String>`
  - `pub fn parse_release(json: &str) -> Result<Release, String>`

Requests:
- search: `GET https://musicbrainz.org/ws/2/release?query=<lucene>&fmt=json&limit=10`, with `tracks:<n>` added when known;
- lookup: `GET /ws/2/release/<id>?inc=recordings+artist-credits&fmt=json`;
- cover: `GET https://coverartarchive.org/release/<id>/front-500`, where a 404 means `Ok(None)`.

A `Mutex<Instant>` spaces MusicBrainz requests at least 1 s apart. The release's year is the first four digits of `date`. Track lengths are `length` in milliseconds, rounded to seconds.

- [ ] **Step 1: Write the failing tests** (on the fixtures, no network)

```rust
#[test]
fn release_from_musicbrainz_json() {
    let r = parse_release(include_str!("../tests/fixtures/mb-release.json")).unwrap();
    assert_eq!(normalize(&r.artist), "aphex twin");
    assert_eq!(r.tracks.len(), 13);
    assert!(r.tracks.iter().all(|t| t.secs.is_some() && t.recording.len() == 36));
}
#[test]
fn search_lists_ids() { assert!(!parse_search(include_str!("../tests/fixtures/mb-search.json")).unwrap().is_empty()); }
```
(13 is the original release's track count. If the saved lookup is another edition, assert its own count.)

- [ ] **Step 2: Run to see them fail**: `cargo test --release -p vork-classify musicbrainz`. Expected: FAIL.
- [ ] **Step 3: Implement the parsers and `MusicBrainz`**.
- [ ] **Step 4: Run**: same. Expected: PASS.
- [ ] **Step 5: Commit**: `git commit -am "vork-classify: MusicBrainz and Cover Art Archive client"`

### Task 6: Deciding and writing an album

**Files:**
- Create: `crates/vork-classify/src/write.rs`

**Interfaces:**
- Consumes: `Album` (Task 2), `score` and `Release` (Task 4), `Catalogue` (Task 5), `vork_extract::merge_blocks` (Task 1).
- Produces:
  - `pub enum Outcome { Wait, Matched { release: Release, score: f64 } }`
  - `pub fn decide(album: &Album, cat: &dyn Catalogue) -> Result<Outcome, String>`:
    - `Wait` when any track lacks `secs`;
    - with a file's `mb_release`, that release scores 1.0;
    - otherwise search, look up the first 5 results and take the best score.
  - `pub fn steps(album: &Album, release: &Release, score: f64, cover: Option<&str>, records: &[RecordView], by_person: bool) -> Vec<TxStep>`: one `TxStep::Set` per track. It skips tracks with `by_person` unless `by_person` is true (a person's choice). It sets the keys from Global Constraints, `media.match = score`, `media.recording` by position, `media.year`, and `block:cover` through `merge_blocks` when `cover` (a cap) is given. On a person's choice it also sets `media.by = "person"` and `media.match = 1.0`.

- [ ] **Step 1: Write the failing tests** (with a fake `Catalogue`)

```rust
#[test] fn album_without_lengths_waits() { assert!(matches!(decide(&album_missing_a_length(), &Fake::with(release_ok())).unwrap(), Outcome::Wait)); }
#[test] fn catalogue_error_writes_nothing() { assert!(decide(&ten_track_album(), &Fake::failing()).is_err()); }
#[test] fn files_own_release_id_wins() {
    let Outcome::Matched { score, release } = decide(&album_with_mb_ids("rel-1"), &Fake::with(other_release_first())).unwrap() else { panic!() };
    assert_eq!((score, release.id.as_str()), (1.0, "rel-1"));
}
#[test] fn persons_choice_is_not_overwritten() {
    let steps = steps(&album_with_one_person_track(), &matching_release(), 1.0, None, &records(), false);
    assert_eq!(steps.len(), album_with_one_person_track().tracks.len() - 1);
}
#[test] fn a_low_score_is_still_written() {
    let steps = steps(&ten_track_album(), &eleven_track_deluxe(), 0.2, None, &records(), false);
    assert!(set_attr(&steps[0], "media.match") == Some(AttrValue::Float(0.2)));
}
```

- [ ] **Step 2: Run to see them fail**: `cargo test --release -p vork-classify write`. Expected: FAIL.
- [ ] **Step 3: Implement `decide` and `steps`**.
- [ ] **Step 4: Run**: same. Expected: PASS.
- [ ] **Step 5: Commit**: `git commit -am "vork-classify: deciding an album and its record writes"`

### Task 7: The daemon loop

**Files:**
- Create: `crates/vork-classify/src/bin/vork-classify.rs`

**Interfaces:**
- Consumes: everything above.
- Produces: the program `vork-classify [--store DIR] [--token-file FILE] [--ns NS[,NS]] [--every SECS] [--once] [--listen ADDR]`.
  - Connecting, retry and the `Watch` change counts work as in `vork-extractd.rs` `main()`.
  - Per library: `Query { terms: vec!["has:audio.album".into()] }`, then `albums()`.
  - It skips an album whose tracks all have a `media.source` already. Low scores are retried after 30 days: `media.checked` holds the time, as Int ms, and is written with each result.
  - For each album: `decide`. On `Matched`, the cover is fetched and `Put` (`public: false`, `record: Some(first track id)`), then one `Transaction` per album.
  - Errors are logged as `<ns> <album title>: <error>`.
- `--listen` starts Task 8's server on a thread.

- [ ] **Step 1: Write the failing test**: `fn album_needs_work()`, a pure function `needs_work(album: &Album, checked_ms: Option<i64>, now_ms: i64, score: Option<f64>) -> bool`. Cases:
  - no source → true;
  - source with score 1.0 → false;
  - score 0.4 checked 31 days ago → true;
  - score 0.4 checked 1 day ago → false;
  - all tracks `by_person` → false.


- [ ] **Step 2: Run to see it fail**: `cargo test --release -p vork-classify needs_work`. Expected: FAIL.
- [ ] **Step 3: Implement `needs_work` and `main()`**.
- [ ] **Step 4: Run all**: `cargo test --release -p vork-classify`. Expected: PASS. Then on the PC, run `cargo run --release -p vork-classify -- --ns music --once` against the PC's own vorkd, where the `music` library is public and allowed. Expected: lines `music <album>: matched <score>`, and `vork-storage query music "has:media.source"` lists records.
- [ ] **Step 5: Commit**: `git commit -am "vork-classify: the library loop"`

### Task 8: Live search and a person's choice over vØrk

**Files:**
- Create: `crates/vork-classify/src/serve.rs`

**Interfaces:**
- Consumes: `Catalogue`, `score`, `steps(..., by_person = true)`, `albums()`.
- Produces:
  - `pub fn trusted(ip: std::net::IpAddr) -> bool`: true for 127.0.0.1, ::1 and 198.18.0.0/16.
  - `pub fn serve(addr: &str, conn: ...)`: a `tiny_http` server.
  - `GET /search?ns=<ns>&album=<album key>&q=<free text>`. The query is the album's own title and artist when `q` is empty. The answer is JSON: `[{"source": "musicbrainz:release/<id>", "title", "artist", "year", "tracks": <n>, "score"}]`, scored against that album, best first, at most 10.
  - `POST /choose` with body `{"ns", "album", "source"}`. It writes with `by_person = true` and fetches the cover. The answer is `{"ok": true}` or an error with status 400 or 502.
  - Anything from an untrusted address gets 403.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn only_own_devices() {
    assert!(trusted("198.18.126.168".parse().unwrap()));
    assert!(trusted("127.0.0.1".parse().unwrap()));
    assert!(!trusted("192.168.0.30".parse().unwrap()));
    assert!(!trusted("198.19.0.1".parse().unwrap()));
}
#[test] fn search_answer_is_ranked() { /* search_answer(&album, &Fake::with_two()) returns the better-scoring release first */ }
```

- [ ] **Step 2: Run to see them fail**: `cargo test --release -p vork-classify serve`. Expected: FAIL.
- [ ] **Step 3: Implement `trusted`, a pure `search_answer(album, cat) -> serde_json::Value`, and `serve`**.
- [ ] **Step 4: Run**: same. Expected: PASS. Then with `--listen 127.0.0.1:8743`, run `curl "http://127.0.0.1:8743/search?ns=music&album=..."`. Expected: a JSON list.
- [ ] **Step 5: Commit**: `git commit -am "vork-classify: live search and a person's choice"`

### Task 9: Packaging and TrueNAS

**Files:**
- Modify: `packaging/docker/build-tarballs.sh` (add `-p vork-classify` and `vork-classify` to the copied binaries)
- Modify: `packaging/docker/storage.yaml` (service `vork-storage-classify`: same image and volumes as `vork-storage-extract`, bridge network, `ports: ["8743:8743"]`, command `["/data/bin/vork-classify", "--store", "/data/store", "--token-file", "/data/classify.token", "--listen", "0.0.0.0:8743"]`, commented out by default with a line saying to name the libraries in the token)
- Modify: `docs/adr/0039-classify.md` status line ("Step music built (<commit>)")

- [ ] **Step 1: Build**: run the Linux build as in `build-tarballs.sh` for x86_64 only. Expected: `vork-classify` in the output folder.
- [ ] **Step 2: Ask the user before the TrueNAS change** (a production change). Once they agree:
  - make a token: `vork-storage app add classify --ns <their libraries> --write --keys media.*,block:*`, saved to `/mnt/Storage/vork-storage/classify.token`;
  - copy the binary to `bin/`;
  - add the container with `midclt call -j app.update vork-storage` (back up the old config first, as `/home/admin/vs-config-<date>.json`).
- [ ] **Step 3: Check**: in the container log, albums are matched; from the PC, `curl http://198.18.109.235:8743/search?...` answers, and `curl` from a LAN address gets 403.
- [ ] **Step 4: Commit**: `git commit -am "vork-classify: packaging; on TrueNAS"`

Out of this plan, and next: in vØrk Media, show `media.title` and the cover, show a "possible match" below 0.9, and add a "correct" screen that calls `/search` and `/choose` (vork-media repo). After that, films and series (TMDB, the user's API key) and audiobooks, each as their own plan.
