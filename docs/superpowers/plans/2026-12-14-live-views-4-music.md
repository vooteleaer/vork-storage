# vork-music on live views (ADR-0041, part 4) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The vork-music Android app never reads a whole library: albums, artists and songs come from vorkd's views and group views, live.

**Architecture:** The app's Rust core (`vork-music/core`) builds the view and group-view requests for each screen from the derived keys of ADR-0041 part 2 (`file.kind`, `audio.albumkey`, `sort.artist`, `sort.title`, `find`, `file.*`). An album's own screen is small: its tracks are read with one `Query` on `audio.albumkey` plus the folder's covers and cue sheets, and the existing `albums_of` builds it. Kotlin reuses vork-photos' `RowSource`/`GroupSource` (copied, package renamed) for the long lists.

**Tech Stack:** Rust (vork-music core, JNI crate `android/jni`), libvork (`View`, `GroupView`, `Request::ViewOpen/GroupOpen`), Kotlin + Jetpack Compose, Media3.

**Spec:** `vork-storage/docs/adr/0041-live-views.md` (Decisions 1–8), with derived keys v1 in `vork-storage/crates/vork-core/src/derived.rs` (module doc).

## Global Constraints

- Repo: `C:\Users\Vootele\Nextcloud\Projektid\vork-music`, worked in a worktree `Projektid\vork-music-live-views` on branch `live-views`. libvork comes by path from `../vork-storage` (main, 1d96274 or later).
- Music records: filter `file.kind=music` (derived v1). Audiobooks (`file.kind=audiobook`) are not Music's.
- Album group key: `audio.albumkey` (`fold(sort_form(artist))` U+001F `fold(sort_form(album))` U+001F year). Values put into terms are quoted: `audio.albumkey="<value>"`, `sort.artist="<value>"`.
- Artist group key: `sort.artist`; shown name: the representative's `file.artist`.
- Songs order: `sort.title`, then `file.artist`.
- Search: each word of the query, lowercased, as a term `find^=<word>` (all must match). Words shorter than 2 characters are dropped.
- Album covers, in order (as `albums_of` has them): an image with `cover.album = album_key(file.artist, file.album)` (vork-music's sha256 key; one `Query` per shown album), else an image in the album's folder named as `COVER_NAMES` lists (best first), else the representative's `block:cover`. Artist picture: an image in the artist's folder (`COVER_NAMES` plus `artist`), else `block:artist`, else the newest album's cover.
- Windows: rows in pages of 200; group views read whole when total ≤ 2000, else windowed like rows.
- No whole-library read anywhere in the Android app when done: `Core.albums`, `Core.records`/`Library::records` on a whole library, `changeCounts`, `waitChange` are gone from Kotlin.
- The 2 s first-screen goal (ADR-0041) is measured on a release build on the phone; logged as `vork-music: first albums in N ms`.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Code, comments and commits in English. No Google services.
- The user's phone: reading only; any test favourite is undone.

## Review Focus

1. **A library whose records lack derived keys** (a friend's on an old extractd, or before the first pass reached it): Music shows nothing for it and doesn't crash; the drawer says how many songs it has without keys ("not yet sorted"). Test: core request for library counts includes a `has:path` audio count; Kotlin shows the hint when keyed = 0 and files > 0.
2. **A whole-album file with a cue sheet**: its album screen shows the sheet's tracks (as before), and in Songs it is one row titled by the album. Test in core: `album()` over a cue fixture gives the parts.
3. **The same album in two libraries**: one entry in Albums (group values merge across libraries); its screen lists the tracks of both, each playable from its own library.
4. **A favourite set elsewhere / a new album synced in** while the app is open: the album grid and the open album screen update without a reload (group upsert → the album screen re-reads).
5. **Album or artist names with quotes, `|`, `=` or that look like numbers**: their screens open with their tracks (values quoted in terms).

---

### Task 1: Core requests and the album read

**Files:**
- Create: `core/src/views.rs`
- Modify: `core/src/lib.rs` (pub mod views; `Library::view_*`, `group_*`, `album`, `folder_images`, `counts`)
- Test: `core/src/views.rs` (unit tests), `core/tests/album.rs`

**Interfaces:**
- Produces (Rust, `vork_music_core::views`):
  - `pub enum Spec { Songs { search: String }, Library }` and `pub enum GroupSpec { Albums { search: String }, Artists { search: String }, ArtistAlbums { artist: String } }`.
  - `pub fn view_request(libraries: &[String], spec: &Spec, pos: u64, len: u64) -> Request`; `pub fn group_request(libraries: &[String], spec: &GroupSpec, pos: u64, len: u64) -> Request`.
  - `pub const MUSIC_FILTER: &str = "file.kind=music"`; `pub fn search_terms(q: &str) -> Vec<String>`.
  - `Library::album(&self, libraries: &[String], key: &str) -> Result<Option<Album>, String>`: `Query` with `[MUSIC_FILTER, audio.albumkey="key"]` over each library, then for each distinct folder of those tracks `path^="<folder>/"` (images and `.cue` records), then `albums_of` on all of them; returns the album whose tracks came from the key (one album; cue parts applied).
  - `Library::folder_cover(&self, ns: &str, folder: &str, names: &[&str]) -> Option<Cover>`: the best-ranked image in that folder.
  - `Album.key` keeps being `album_key(artist, name)` for playback ids; a new field `Album.group: String` holds the `audio.albumkey`.
- Consumes: libvork `Request::{ViewOpen, GroupOpen, Query}`, `WindowSpec::Start{pos,len}`; vork-music's existing `albums_of`, `Track`, `Cover`, `COVER_NAMES`.

- [ ] **Step 1: Write the failing tests**
  - `requests_for_each_spec`: `group_request(["music"], &GroupSpec::Albums{search:""}, 0, 200)` is `GroupOpen{ terms: ["file.kind=music"], key: "audio.albumkey", bucket: "value", order: [], desc: false, keys ⊇ ["file.album","file.artist","file.year","path","block:cover","block:artist"], blocks: true, window: Start{0,200} }`; `Artists` → key `sort.artist`; `ArtistAlbums{artist:"queen"}` → terms `["file.kind=music", "sort.artist=\"queen\""]`, key `audio.albumkey`; `Songs{search:"bohemian rh"}` → `ViewOpen{ terms: ["file.kind=music","find^=bohemian","find^=rh"], order: ["sort.title","file.artist"], blocks: true }`; `Library` → len 0.
  - `search_terms_drop_short_words`: `search_terms(" A  Night ")` == `["find^=night"]`.
  - `quoted_values_survive`: `ArtistAlbums{artist:"2019"}` and `{artist:"a | b"}` give `sort.artist="2019"` and `sort.artist="a | b"` as single terms. (Note: vorkd splits alternatives on ` | `; the test documents that such a name must not contain ` | ` and the request replaces ` | ` with `|` inside the value.)
  - `core/tests/album.rs` `album_from_cue_sheet`: records for `/Finisterre/XXV/XXV.flac` (`file.kind=music`, `audio.albumkey=K`, duration 2400) and `/Finisterre/XXV/XXV.cue` (`cue.tracks` with 3 parts) and `/Finisterre/XXV/cover.jpg` (thumb block) → `album_of_records(&recs, "K")` gives one album with 3 tracks and the cover. (Split `Library::album` into the vorkd reads and a pure `album_of_records(recs, key) -> Option<Album>` for the test.)

- [ ] **Step 2: Run them, see them fail**
Run: `cargo test --release -p vork-music-core` → FAIL (module `views` not found).

- [ ] **Step 3: Implement `views.rs` and the `Library` methods** as the Interfaces block says.

- [ ] **Step 4: Run**
Run: `cargo test --release -p vork-music-core` → all pass.

- [ ] **Step 5: Commit** `Music core: view and group requests per screen, an album read by its key (ADR-0041)`

### Task 2: JNI handles and the Kotlin sources

**Files:**
- Modify: `android/jni/src/lib.rs`, `android/app/src/main/java/org/vork/music/Core.kt`
- Create: `android/app/src/main/java/org/vork/music/Views.kt` (from vork-photos' `Views.kt` at e3dd476: `RowSource`, `GroupSource`, `ViewApi`, `CoreViewApi`, `Trouble`; package `org.vork.music`; photo-specific parts dropped), `android/app/src/test/java/org/vork/music/ViewsTest.kt` (the matching vork-photos tests, adapted)
- Modify: `android/app/build.gradle.kts` (junit + org.json test deps, as vork-photos has)

**Interfaces:**
- Produces (JNI, all return JSON strings; errors as `{"error": "..."}`): `viewOpen(libraries: String, spec: String, pos: Long, len: Long)`, `viewRead(id: Long, pos: Long, len: Long)`, `viewWait(id: Long, version: Long, pos: Long, len: Long, timeoutMs: Long)`, `viewClose(id: Long)`, same four for `group*`; `album(libraries: String, key: String)` → the album JSON as `Core.albums` gave it plus `"group"`; `folderCover(ns, folder, names)`. Spec JSON: `{"songs": "<search>"}`, `{"library": true}`, `{"albums": "<search>"}`, `{"artists": "<search>"}`, `{"artistAlbums": "<sort.artist value>"}`.
- Row JSON: `{library, id, key(base64), attrs{...}, blocks[...]}`; group JSON: `{value, count, first: <row>}` — the same shapes vork-photos' JNI gives.
- Consumes: Task 1.

- [ ] **Step 1:** Copy the vork-photos tests that pin `RowSource` (page loading, ops applied once per version, reopen on `no such view`) and `GroupSource`; run `.\gradlew :app:testDebugUnitTest` in `android/` → FAIL (classes missing).
- [ ] **Step 2:** Add `Views.kt` and the JNI functions; keep the old `albums`, `changeCounts`, `waitChange` exports until Task 3 removes their last use.
- [ ] **Step 3:** `.\gradlew :app:testDebugUnitTest` → PASS; `powershell -Command "& .\build-apk.ps1 -Abis arm64-v8a"` → BUILD SUCCESSFUL.
- [ ] **Step 4: Commit** `Android: view and group-view handles, RowSource/GroupSource from vork-photos`

### Task 3: Screens on views

**Files:**
- Modify: `MainActivity.kt`, `Screens.kt`, `Model.kt`, `Player.kt`, `Core.kt`, `android/jni/src/lib.rs`, `core/src/lib.rs` (remove whole-library paths)

**Interfaces:**
- `Collection` keeps the library list and hidden set; loses `albums`, `tracks`, `byLibrary`, `load` of everything. New: `albums: GroupSource`, `artists: GroupSource`, `songs: RowSource` (each over the shown libraries), `counts: Map<String, Pair<Int, Int>>` (music files keyed / all audio files with a path, per library).
- `Playing.play(tracks, start, album: Album?)` takes the album instead of looking it up in a collection.

- [ ] **Step 1: Albums tab** from `collection.albums`: grid cells from group rows (name `first.file.album`, artist `first.file.artist`, count, cover per Global Constraints with `folderCover` loaded lazily per visible cell and cached). Search box sets `{"albums": q}` and reopens.
- [ ] **Step 2: Artists tab** from `collection.artists` (name `first.file.artist`, picture per Global Constraints). Artist screen: group view `artistAlbums` → album grid.
- [ ] **Step 3: Songs tab** from `collection.songs` (title `file.title`, artist, album; a cue file is one row titled by `file.album`); tapping plays from that song on in list order (the next 200 loaded rows), its album looked up with `Core.album` when it has `audio.albumkey`.
- [ ] **Step 4: Album screen** = `Core.album(shown libraries, group)`; re-read when its group's count or representative changes in `collection.albums` (Review Focus 4).
- [ ] **Step 5: Drawer counts** from `Library` views per library: keyed music count, and when it is 0 but `has:path` audio > 0 the hint "not yet sorted (its owner's vork-extractd is older)" (Review Focus 1).
- [ ] **Step 6: Live**: one coroutine per source under `repeatOnLifecycle(STARTED)` waiting on its view (as vork-photos' Gallery does); favourites apply at once locally and from the view's update after.
- [ ] **Step 7:** remove `Core.albums`, `changeCounts`, `waitChange`, `Collection.load`'s whole read, and `Library::records`' last whole-library caller; log `vork-music: first albums in N ms` at the first group rows after `onCreate`.
- [ ] **Step 8:** unit tests pass; debug APK builds; install on the phone (adb `198.18.126.168:<port>` if connected) and check albums, an album, artists, songs, search, a cue album (Finisterre XXV), favourite on/off (undo it), background 130 s and back.
- [ ] **Step 9: Commit** `Android Music on live views: albums, artists and songs never read a whole library (ADR-0041)`

### Task 4: Measure and record

**Files:**
- Create: `android/measure-start.ps1` (vork-photos' script, package `org.vork.music`, log line `first albums`)
- Modify: `vork-storage/docs/adr/0041-live-views.md` (Status: Music's figures)

- [ ] **Step 1:** Release build (`build-apk.ps1 -Abis arm64-v8a -Release`), install, `.\measure-start.ps1 -Serial <adb serial> -Runs 5` → five `first albums in N ms`, and PSS.
- [ ] **Step 2:** Record the median, the cold run and PSS with the library sizes in ADR-0041's Status line; commit both repos.
