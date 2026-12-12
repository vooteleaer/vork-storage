# vork-classify review page Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A "Review" view on vork-classify's page (port 8743) listing unsure and not-found matches, lowest first, where a person confirms the current match or searches and chooses another, for albums and videos.

**Architecture:** A pure `review` module turns a library's records into review items; `serve.rs` gains `GET /review`, `POST /confirm`, and video forms of `GET /search` and `POST /choose` (TMDB). The page (`src/page.html`) gets a second tab; cover thumbnails and release titles are fetched by the browser itself from Cover Art Archive and MusicBrainz (both answer CORS), nothing stored.

**Tech Stack:** Rust (tiny_http, serde_json, libvork), plain HTML/JS in `page.html`.

**Spec:** ADR-0039 (`docs/adr/0039-classify.md`) and the design agreed in conversation on 2026-12-12 (recorded in the ADR addendum written in Task 4).

## Global Constraints

- Unsure means `media.match < 0.9` (`SURE` in `write.rs`); not found means `media.checked` set and no `media.source`.
- A person's choice is final: `media.by = "person"`, `media.match = 1.0`; nothing a person chose is listed for review.
- Writes go through `WRITES` lock and one `Request::Transaction`, as `choose` does today.
- POSTs need `Content-Type: application/json` (existing 415 rule); only trusted addresses and good `Host` (existing).
- The page's text is English (as the settings page is); no Google.

## Review Focus

- A library with thousands of albums: `/review` must answer from one query per kind, not one per album.
- An album where some tracks are a person's and some not: listed only by its open tracks; confirm touches only those.
- Confirm on an item with no current match (not found): refused with 400, not a write.
- A video chosen as a film when its path parsed as an episode (the "Bean" case): `as=film` search and a `tmdb:movie/` choice must work for any video.
- TMDB not configured (no key): video search/choose answer 400 "no TMDB key", the page shows it, albums still work.

---

### Task 1: Review items

**Files:**
- Create: `crates/vork-classify/src/review.rs`
- Modify: `crates/vork-classify/src/lib.rs` (add `pub mod review;`)

**Interfaces:**
- Consumes: `album::albums(&[RecordView]) -> Vec<Album>`, `video::videos(&[RecordView]) -> Vec<Video>`, `write::SURE`.
- Produces: `pub fn review(albums: &[Album], videos: &[Video]) -> Vec<serde_json::Value>`; each item `{"kind": "album"|"video", "key": <album key | record id>, "path": <first track's folder | video path>, "title", "artist" (albums; "" for videos), "tracks": n (albums; 1 for videos), "score": f64|null, "source": string|null}`; sorted by score ascending, null (not found) first, then by path.

- [ ] **Step 1: Write the failing tests** in `review.rs`: `lists_unsure_and_not_found_lowest_first` (albums: sure 1.0 → absent; 0.2 → present; checked without source → present with score null and first; never checked without source → absent), `a_persons_choice_is_not_listed` (all tracks `by_person` → absent; one open track at 0.5 → present with `tracks` = open count), `videos_are_listed_like_albums` (video 0.61 present with kind "video", key = id; video 0.95 absent).
- [ ] **Step 2: Run** `cargo test -p vork-classify review` — Expected: FAIL (module missing).
- [ ] **Step 3: Implement `review`.** Album score = `matched` of the first open track with a source; album source likewise.
- [ ] **Step 4: Run** `cargo test -p vork-classify` — Expected: all pass.
- [ ] **Step 5: Commit** `vork-classify: review items (unsure and not-found matches, lowest first)`.

### Task 2: Confirm

**Files:**
- Modify: `crates/vork-classify/src/review.rs`, `crates/vork-classify/src/serve.rs`

**Interfaces:**
- Produces: `pub fn confirm_steps(albums: &[Album], videos: &[Video], kind: &str, key: &str) -> Result<Vec<TxStep>, String>`: for each open track/the video with a source, `TxStep::Set` with `media.by = "person"`, `media.match = 1.0`; Err("no match to confirm") when none has a source, Err("no such item") when the key is unknown.
- Route `POST /confirm` body `{"ns","kind","key"}` → `{"ok": true}`; Err → 400.

- [ ] **Step 1: Failing tests** `confirm_marks_open_tracks_as_the_persons` (two open tracks + one person's: 2 steps, each sets exactly those two keys), `confirm_refuses_without_a_match`, `confirm_a_video`.
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement** `confirm_steps`; in `serve.rs` add a `fetch(conn, ns) -> Result<(Vec<Album>, Vec<Video>), (u16,String)>` that queries `has:audio.album` and `type^=video/` once each, and the `/confirm` and `GET /review?ns=` routes (`/review` answers `review(...)`); add `/confirm` to the JSON-only POST list.
- [ ] **Step 4: Run** `cargo test -p vork-classify` — Expected: all pass.
- [ ] **Step 5: Commit** `vork-classify: /review and /confirm`.

### Task 3: Video search and choose

**Files:**
- Modify: `crates/vork-classify/src/serve.rs`, `crates/vork-classify/src/bin/vork-classify.rs` (pass the TMDB client to `serve`)

**Interfaces:**
- Consumes: `VideoCatalogue`, `vmatch::{film_score, series_score, episode_pick, video_step, VOutcome}`.
- Produces:
  - `pub fn video_search_answer(v: &Video, cat: &dyn VideoCatalogue, q: &str, as_: &str) -> Result<Value, String>`: `as_` "film" | "series" | "" (= what the path says). Films: `{"source": "<name>:movie/<id>", "title", "year", "score": film_score}`; series: `{"source": "<name>:tv/<id>", "title": name, "year", "score": series_score}`; query `q` replaces the parsed title when not blank; at most 10, best first.
  - `pub fn video_choice(v: &Video, cat: &dyn VideoCatalogue, source: &str) -> Result<VOutcome, String>`: `…:movie/<id>` → `VOutcome::Film{film: cat.film(id), score}`; `…:tv/<id>` → the file's season and episode via `cat.season` + `episode_pick` → `VOutcome::Episode`; Err for a film path chosen as a series ("not an episode") or episode missing.
  - `serve(addr, conn, all, video: Option<Arc<dyn VideoCatalogue + Send + Sync>>, settings, wake)`.
  - `GET /search?ns&video=<id>[&q][&as]`; `POST /choose {"ns","video","source"}` writes `video_step(.., by_person=true)` with the poster stored once via `conn.put`, under `WRITES`. Without TMDB: 400 "no TMDB key".

- [ ] **Step 1: Failing tests** with a fake `VideoCatalogue`: `video_search_ranks_films`, `video_search_as_film_for_an_episode_path` (episode path, `as_="film"` → film results), `video_choice_film`, `video_choice_episode_takes_the_files_numbers`, `video_choice_series_for_a_film_path_is_refused`.
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement** both functions and the routes; `Tmdb` must be `Send + Sync` to share (wrap in `Arc`).
- [ ] **Step 4: Run** `cargo test -p vork-classify` — Expected: all pass.
- [ ] **Step 5: Commit** `vork-classify: search and choose for films and episodes`.

### Task 4: The page and the ADR

**Files:**
- Modify: `crates/vork-classify/src/page.html`, `docs/adr/0039-classify.md`

- [ ] **Step 1:** Tabs "Libraries" | "Review". Review: library picker (writable libraries with any scraper), list from `/review`: score (or "not found"), path, title/artist, track count, source link (`https://musicbrainz.org/release/<id>`, `https://www.themoviedb.org/movie/<id>` / `/tv/<id>`), album cover `<img src="https://coverartarchive.org/release/<id>/front-250">` (hidden on error). Buttons "Correct" (POST /confirm, row disappears), "Search" (inline: query box, for videos a film/series switch; results with score and "Choose" → POST /choose, row disappears). Errors shown on the row.
- [ ] **Step 2:** Verify by running vork-classify locally against the PC's store (`--listen 127.0.0.1:8743`) and opening the page with Playwright/Chrome: tab renders, list loads, search returns results. Expected: screenshot shows rows.
- [ ] **Step 3:** ADR-0039 addendum "2026-12-12: review" (what is listed, confirm, video search/choose, browser-side covers).
- [ ] **Step 4: Commit** `vork-classify: review page`.
