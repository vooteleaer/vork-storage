# vØrk Media on live views (ADR-0041, part 5) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The vØrk Media Android app (phone and Android TV) never reads a whole library: films, series, home videos, music and audiobooks come from vorkd's views and group views, live; an item's own screen reads only its records.

**Architecture:** The Rust core (`vork-media/crates/vork-media-core`) builds a view or group-view request per row and screen from the derived keys (`file.*`, `audio.albumkey`, `sort.*`, `find`, `when`) with vork-classify's `media.*` first where both exist. A detail screen reads its item with small queries (the record, its folder's images and subtitles, a series' seasons, an album's tracks). The `Catalog` built from every record (`catalog.rs` `Catalog::build`) goes from the app. Kotlin uses `RowSource`/`GroupSource` copied from vork-music's `live-views` (which windows big group views).

**Tech Stack:** Rust (vork-media-core, JNI crate `android/jni`), libvork views, Kotlin + Jetpack Compose (phone and TV/leanback focus), Media3.

**Spec:** `vork-storage/docs/adr/0041-live-views.md`; derived keys v1 in `vork-storage/crates/vork-core/src/derived.rs`; play state in `vork-media/crates/vork-media-core/src/play.rs`.

## Global Constraints

- Repo `C:\Users\Vootele\Nextcloud\Projektid\vork-media`, worked in a worktree `Projektid\vork-media-live-views` on branch `live-views`. libvork by path from `../vork-storage` (main).
- Kinds by `file.kind` (path-derived, v1): `movie`, `episode`, `personal`, `music`, `audiobook`. Filters use `file.kind` (filters take one key); what is shown and grouped takes `media.*` first: title `media.title|file.title`, year `media.year|file.year`, series `media.series|file.series`, season `media.season|file.season`, episode `media.episode|file.episode`.
- Rows and their requests:
  - Films: view `file.kind=movie`, order `sort.title`; "Recently added" row: same filter, order `mtime desc`, length 20.
  - Series: group view `file.kind=episode`, key `media.series|file.series`, bucket `value`; a series' seasons: group view `[file.kind=episode, <series key>="<v>"]` by `media.season|file.season`; a season's episodes: view with both filters, order `media.episode|file.episode`.
  - Home videos: view `file.kind=personal`, order `when desc`.
  - Music: album group view `file.kind=music` by `audio.albumkey` (as vork-music); artists by `sort.artist`; an album's tracks read as vork-music's `Library::album` does (cue sheets apply).
  - Audiobooks: group view `file.kind=audiobook` by `file.title`, order by value; a book's parts: view `[file.kind=audiobook, file.title="<v>"]` order `path`.
  - Search: each word ≥ 2 characters as `find^=<word>` over every shown library, one view of all kinds, order `sort.title`.
  - Continue watching: view `[type=media.play, media.played=false]` over the shown libraries, order `media.at desc`, length 20; the items they name read by record ID. Next up: for the 10 newest played episodes' series, the first unplayed episode after the last played, from the season/episode views (not from a whole read).
- Values put into terms are quoted (`="<v>"`). Rows in pages of 200; group views whole when ≤ 2000 groups, else windowed.
- Images: an item's poster `block:poster`, else its folder's image named as `POSTER` lists (one `path^="<folder>/"` query per shown item, cached), else `block:thumb`/`block:cover`; backdrops by `BACKDROP` names. Subtitles: files in the video's folder whose name starts with the video's stem (one query when the item opens).
- Play state stays as `play.rs` writes it (one record per item). Downloads keep working offline (they hold what they need when downloaded).
- No whole-library read in the Android app when done: `Core.catalog`, `Library::files` on a whole library, `changeCounts`, `waitChange` gone from Kotlin. The Jellyfin-compatible server crate (`vork-jellyfin`, `crates/vork-media` server) is out of scope (ADR-0041: removed later with `QueryCache`).
- First screen ≤ 2 s on a release build, logged `vork-media: first rows in N ms`; measured on the phone and on the Mi Box (2 GB, Android TV) when it is installed.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. No Google services. The user's phone: reading only; play-state writes made by testing are undone or are the user's own.

## Review Focus

1. **A file classify matched differently from its folder** ("Bean" in a series folder that classify called a film): it shows once, under its `file.kind` row, titled and pictured by `media.*`; it does not vanish or appear twice.
2. **Series with seasons as numbers in two keys** (`media.season` from classify for some episodes, `file.season` for others): one season row per season number, episodes in order, specials (season 0) last.
3. **TV focus**: every list and grid is reachable with the D-pad, and focus survives a list's live update (an inserted row doesn't throw focus to the top).
4. **A library still without derived keys**: its files don't appear in rows; the drawer says how many are not yet sorted; nothing crashes (as Music does).
5. **Continue watching across devices**: a position written on the phone shows on the TV's row within one wait, and the TV resumes there.

---

### Task 1: Core requests and item reads

**Files:** Create `crates/vork-media-core/src/views.rs`; modify `crates/vork-media-core/src/lib.rs`; tests in `views.rs` and `crates/vork-media-core/tests/items.rs`.

**Interfaces (produces):**
- `pub enum Spec { Films { order: FilmOrder }, Episodes { series: String, season: i64 }, HomeVideos, BookParts { title: String }, Search { q: String }, Continue, Library, Unsorted }` with `FilmOrder { Title, Added }`; `pub enum GroupSpec { Series, Seasons { series: String }, Albums, Artists, ArtistAlbums { artist: String }, Books }`.
- `view_request(libraries, &Spec, pos, len) -> Request`, `group_request(libraries, &GroupSpec, pos, len) -> Request` with the filters, keys and orders of Global Constraints.
- `Library::item(&self, ns: &str, id: &str) -> Result<Option<Item>, String>`: the record by ID plus its folder's images and subtitles (pure part `item_of_records(record, folder_records) -> Item`, tested).
- `Library::album(libraries, key)` as vork-music's (copy, with its root-folder guard and own-folder filter).
- `Library::next_up(libraries, plays: &[Play]) -> Vec<Item>` from season/episode views only.
- **Tests:** request shapes for each spec (filters, fallback keys `media.series|file.series`, quoting a series named `2019`); `item_of_records` picks `block:poster` over a folder `poster.jpg` over `block:thumb`, finds `Film.en.srt` and `Film.et.forced.srt` beside `Film.mkv` with their languages and forced flag; next-up picks S01E03 after S01E02 was played and skips a played S01E03.

- [ ] Write the tests; run `cargo test --release -p vork-media-core` → FAIL; implement; run → PASS; commit `Media core: view and group requests per row, an item read with its folder (ADR-0041)`.

### Task 2: JNI handles and Kotlin sources

**Files:** `android/jni/src/lib.rs`, `android/app/src/main/java/org/vork/media/Core.kt`, create `Views.kt` and `src/test/.../ViewsTest.kt` from vork-music `live-views` (package `org.vork.media`), test deps in `android/app/build.gradle.kts`.

**Interfaces:** JNI `viewOpen/Read/Wait/Close`, `groupOpen/Read/Wait/Close` (spec JSON: `{"films":"title"|"added"}`, `{"episodes":{"series":s,"season":n}}`, `{"homeVideos":true}`, `{"bookParts":t}`, `{"search":q}`, `{"continue":true}`, `{"library":true}`, `{"unsorted":true}`, `{"series":true}`, `{"seasons":s}`, `{"albums":true}`, `{"artists":true}`, `{"artistAlbums":a}`, `{"books":true}`), `item(ns,id)`, `album(libraries,key)`, `nextUp(libraries, plays)`; errors as `{"error":…}`. Old `catalog`, `changeCounts`, `waitChange` stay until Task 3.

- [ ] Copy the tests → `.\gradlew :app:testDebugUnitTest` FAIL; implement → PASS; debug APK builds; commit `Android: view and group-view handles for Media`.

### Task 3: Home, rows and lists on views

**Files:** `Model.kt`, `Screens.kt`, `MainActivity.kt`, `Sources.kt`, `MiniPlayer.kt`, `Playback.kt`, JNI, core `lib.rs` (remove the whole-library read).

- [ ] Home: Continue watching, Next up, Recently added, Films, Series, Home videos, Music albums, Audiobooks — each a source; "All" screens page through the same views. Search screen on `Spec::Search`.
- [ ] Drawer: per library counts and the unsorted hint (Review Focus 4).
- [ ] Live: one wait loop per source under `repeatOnLifecycle(STARTED)`; play-state changes update Continue watching and Next up.
- [ ] TV: D-pad focus through rows and grids; focus kept on the same item across a live insert (Review Focus 3).
- [ ] Remove `Core.catalog`, `changeCounts`, `waitChange`, the `Catalog::build` call path from Android; log `vork-media: first rows in N ms`.
- [ ] Unit tests pass; APK builds; commit.

### Task 4: Detail screens and playback

**Files:** `Screens.kt` (Details, SeriesDetails, AlbumDetails, PlayableDetails), `Model.kt`, `PlayerActivity.kt`, `Playback.kt`, `Downloads.kt`.

- [ ] Film/video/episode details from `Core.item`; series → seasons group view → episodes view; album from `Core.album`; book → parts view. "Play next" / auto-advance from the episode and part views.
- [ ] Downloads: started from an item as now; the downloaded list needs no vorkd read.
- [ ] Review Focus 1, 2, 5 checked by tests where they live in core, by hand on the device otherwise.
- [ ] Unit tests pass; APK builds; install on the phone if connected and check (reading only); commit.

### Task 5: Measure and record

- [ ] Release build; `android/measure-start.ps1` (from vork-music, package `org.vork.media`, line `first rows`) on the phone, 5 runs, PSS; on the Mi Box when installed (2026-12-15).
- [ ] Record in ADR-0041's Status; commit both repos.
