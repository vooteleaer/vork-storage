# Live views, part 3: vork-photos (Android) on views — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** vork-photos on Android never reads a whole library: its timeline, albums, people, viewer and library counts come from vorkd's live views, and it opens to its first screen within 2 s cold on the Mi Box.

**Architecture:** vork-photos' Rust core sends the view requests of part 1 (`ViewOpen`/`ViewRead`/`ViewWait`/`ViewClose`, `GroupOpen`/…) through its existing `Library` client and turns rows into the photo JSON the app already parses; the JNI layer exposes them as handle calls; Kotlin keeps only a paged window of rows per view (`RowSource`), lays the timeline out from a day group view (`TimelineLayout`), and applies the live ops. The desktop front ends (Windows, GTK, Haiku) keep `Library::photos` until a later plan.

**Tech Stack:** Rust (vork-photos core + `android/jni`, libvork from `../vork-storage`), Kotlin/Jetpack Compose, JUnit 4 for JVM unit tests, vorkd from vork-storage `main`.

**Spec:** `vork-storage/docs/adr/0041-live-views.md` (Decisions 1, 2, 3, 7, 8; Goals). Part 1 (views in vorkd/libvork) and part 2 (derived keys, `when`) are merged in vork-storage `main`.

## Global Constraints

- "An app opens to its first screen **within 2 s on the Mi Box**, cold (app and vorkd freshly started), with any library size." Measured from launching the app, with the device's vorkd already running (ADR-0041 Decision 7).
- "Each app is done when it never reads a whole library." (Decision 8) — on Android: no `Core.photos`, `photosBegin/Page/End` or `Library::photos` call remains in the app.
- Kotlin keeps "a window around the visible position (a paged list adapter) and applies deltas" (Decision 8). Nothing is cached on the client across starts (Decision 3).
- The photo filter is the one item `type^=image/ | type^=video/ | type=image | type=photo` (the four types `Library::photos` reads today, as one alternatives group; ADR Decision 1).
- The timeline order is `when|taken desc` (derived `when`, falling back to `taken` on records not yet derived), ties by record ID (vorkd does that).
- Views are global handles in vorkd, closed by `ViewClose`/`GroupClose` or after 120 s unused; any call naming a closed one answers an error containing `no such view`.
- vork-photos has someone else's uncommitted work in its main working copy (`core/src/lib.rs`, `android/jni/src/lib.rs`, `Core.kt`, `MainActivity.kt`, `People.kt`, `Viewer.kt`, `windows/src/app.rs`, `Cargo.lock`). Never commit, stash, reset or overwrite it. Tasks 2–5 work in a separate worktree, `Projektid/vork-photos-live-views` on branch `live-views` from `HEAD` (383545f), so `../vork-storage` resolves as in the main copy.
- Code, comments, commits and docs in English; commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- No Google in the apps (no new Google libraries beyond the AndroidX/Compose already used). Never write to the PC's real vorkd during development; tests use a scratch vorkd.

## Review Focus

1. **The app is left in the background for more than 120 s, then reopened:** vorkd has dropped its views; every screen reopens its views and shows the same place, never an error or an empty grid. (Task 3 `RowSource` test `reopens_after_no_such_view`; Task 4 step.)
2. **A photo is added, deleted or favourited while the timeline is open** (backup running, another device): it appears/disappears/updates without a full reload, and the scroll position stays on the same photos. (Task 3 `applies_ops_and_keeps_window` test.)
3. **Photos without `when` and `taken`** (records extractd hasn't reached) or without content blocks: they show, last, as "No date", with a placeholder thumbnail; they never crash or hide others. (Task 2 test `row_without_blocks_or_date`; Task 3 `TimelineLayout` test with an empty day.)
4. **One album name in different case** (`Budapest` / `budapest`) and **an album or person in several libraries**: one entry with the summed count and one cover. (Task 2 `merge_album_groups` tests.)
5. **Hiding or showing a library from the drawer:** views close and reopen for the new set; nothing of the hidden library stays. (Task 4 step; manual check in Task 5.)

---

### Task 1: Group views carry content blocks (vork-storage)

The album and person covers need their representative's thumbnail (`block:thumb` index plus the block caps); today `GroupOpen` always projects without blocks.

**Files:**
- Modify: `vork-storage/crates/libvork/src/lib.rs` (`Request::GroupOpen` gains `#[serde(default)] blocks: bool`, doc line)
- Modify: `vork-storage/crates/vork-storage-node/src/bin/vorkd/views.rs:309-323` (pass `blocks` instead of `false`; it is part of the definition string only if it changes sharing — it must: add it to `def`)
- Modify: `vork-storage/crates/vork-storage-node/src/bin/vork-storage.rs` (CLI `groups`) and `crates/libvork/examples/view_timing.rs`: `blocks: false` where they build `GroupOpen`
- Test: `vork-storage/crates/vork-storage-node/src/bin/vorkd/views.rs` tests module

**Interfaces:**
- Produces: `Request::GroupOpen { …, blocks: bool, … }` — with `blocks: true` each `GroupRow.first.record.blocks` holds the record's block caps, as `ViewOpen` rows do.

- [ ] **Step 1: Write the failing test** `group_rows_carry_blocks_when_asked` in the vorkd views tests: a library with two records in group `a`, one with a content block; `GroupOpen { key: "g", bucket: "value", order: ["n desc"], keys: vec!["block:*".into()], blocks: true, … }` → `groups[0].first.record.blocks` is non-empty; the same open with `blocks: false` → empty. Assert the two opens get different view definitions (not shared).
- [ ] **Step 2: Run it** — `cargo test --release -p vork-storage-node group_rows_carry_blocks` → FAIL (no field `blocks`).
- [ ] **Step 3: Implement** the field (serde default `false`, so older clients' requests still parse) and pass it through.
- [ ] **Step 4: Run** `cargo test --release --lib --bins --tests` in vork-storage → all pass.
- [ ] **Step 5: Commit** on a vork-storage branch `photos-views` ("Group views can carry their representatives' blocks (ADR-0041 part 3)").

### Task 2: vork-photos core: view requests and photo rows

**Files:**
- Create: `vork-photos-live-views/core/src/views.rs`
- Modify: `core/src/lib.rs` (`pub mod views;`; make `Library::call` and `client` usable from the module — `pub(crate)`)
- Test: `core/src/views.rs` `#[cfg(test)]`

**Interfaces:**
- Consumes: Task 1's `blocks` on `GroupOpen`; libvork `Request`, `Response`, `WindowSpec`, `ViewRow`, `ViewOp`, `GroupRow`, `GroupOpView`.
- Produces (all in `vork_photos_core::views`):
  - `pub const PHOTO_FILTER: &str = "type^=image/ | type^=video/ | type=image | type=photo";`
  - `pub const TIMELINE_ORDER: &str = "when|taken desc";`
  - `pub const ROW_KEYS: &[&str] = &["when", "taken", "mtime", "title", "path", "name", "type", "mime", "favorite", "block:*", "album", "cover-of", "person:*", "face:*", "duration", "width", "height", "size", "camera", "exif.*", "geo"];` (what `Photo`'s accessors read; `details()` needs the last ones)
  - `pub enum Spec { Timeline, Album(Vec<String>), Person(String), Library }` — the row views the app opens: the timeline; an album's photos (its name variants, see `merge_album_groups`: filter `album=<v1> | album=<v2>…`); a person's photos (`has:person:<id>`); `Library` = the timeline filter, window length 0, for a count.
  - `pub enum GroupSpec { Days, Albums, People, Covers }` — `Days`: key `when|taken`, bucket `day`, desc, keys none; `Albums`: key `album`, bucket `value`, order `TIMELINE_ORDER`, keys `ROW_KEYS`, blocks; `People`: bucket `keys(person:)`, order `TIMELINE_ORDER`, keys `ROW_KEYS`, blocks; `Covers` is not a group view — see below.
  - `impl Library { pub fn view_open(&self, libraries: &[String], spec: &Spec, pos: u64, len: u64) -> Result<Page, String>; pub fn view_read(&self, view: u64, pos: u64, len: u64) -> Result<Page, String>; pub fn view_wait(&self, view: u64, version: u64, pos: u64, len: u64, timeout: Duration) -> Result<Wait, String>; pub fn view_close(&self, view: u64); pub fn group_open(&self, libraries: &[String], spec: &GroupSpec, pos: u64, len: u64) -> Result<Groups, String>; pub fn group_read(…) ; pub fn group_wait(…) -> Result<GroupWait, String>; pub fn group_close(&self, view: u64); pub fn covers(&self, libraries: &[String]) -> Vec<Photo> }` — `covers` is a row view of `has:cover-of` read whole and closed (few records).
  - `pub struct Page { pub view: u64, pub version: u64, pub total: u64, pub start: u64, pub rows: Vec<Photo> }`, `pub enum Wait { Ops { version: u64, total: u64, ops: Vec<Op> }, Reset(Page) }`, `pub enum Op { Insert { pos: u64, photo: Option<Photo> }, Remove { pos: u64 }, Update { pos: u64, photo: Option<Photo> } }`; group counterparts `Groups { view, version, total, start, groups: Vec<Group> }`, `Group { value: String, count: u64, first: Photo }`, `GroupWait`, `GroupOp { Upsert { pos, group }, Remove { pos } }`.
  - `pub fn merge_album_groups(groups: Vec<Group>, covers: &[Photo]) -> Vec<Album>` — groups whose `value` differ only in case are one album (name = the variant with most photos; `count` summed; `variants` = all values); its cover is the photo in `covers` whose `cover_of()` names it (any case), else the newest `first`. `Album` gains `pub variants: Vec<String>`.
  - A row's `Photo` is `Photo::from_record(&row.library, &row.record)`; a row of a record gone meanwhile (no attrs) is a `Photo` with no attrs, kept (the app shows a placeholder).
  - Errors are the daemon's message; one containing `no such view` is passed through unchanged (the app reopens on it).

- [ ] **Step 1: Write the failing tests** (pure functions; no daemon):
  - `merge_album_groups_merges_case_and_sums`: groups `("Budapest", 3, newer)`, `("budapest", 2, older)`, `("Starship", 1, x)` → two albums; `Budapest` count 5, variants `["Budapest","budapest"]`, cover = the newer `first`.
  - `merge_album_groups_takes_the_named_cover`: a cover photo with `cover-of = "budapest"` → it is the `Budapest` album's cover.
  - `spec_requests`: `Spec::Timeline` builds `ViewOpen { terms: [PHOTO_FILTER], order: ["when|taken desc"], keys: ROW_KEYS, blocks: true, window: Start{pos,len} }`; `Spec::Album(vec!["A","a"])` adds the term `album=A | album=a`; `Spec::Person("c1")` adds `has:person:c1`; `GroupSpec::Days` builds `GroupOpen { key: "when|taken", bucket: "day", desc: true, keys: [], blocks: false }`.
  - `row_without_blocks_or_date`: a `ViewRow` whose record has no attrs and no blocks becomes a `Photo` with `when() == ""` and `block("thumb") == None`, without panic.
  - `ops_convert`: `ViewOp::Insert { pos: 3, row: None }` → `Op::Insert { pos: 3, photo: None }`; `GroupOpView::Upsert` keeps value and count.
- [ ] **Step 2: Run** `cargo test --release -p vork-photos-core views` → FAIL (module missing).
- [ ] **Step 3: Implement** `core/src/views.rs` (requests built by private `fn request(…) -> Request` functions that the `spec_requests` test calls; calls go through the existing `Library::call` with a fresh client per call, as every other `Library` method does — views are daemon-global, so no connection must be kept).
- [ ] **Step 4: Run** `cargo test --release -p vork-photos-core` → all pass; `cargo build --release -p vork-photos-core` warns nothing new.
- [ ] **Step 5: Commit** on `live-views` ("Core: photo views and group views over vorkd's live views (ADR-0041)").

### Task 3: JNI handles and Kotlin `RowSource` / `TimelineLayout`

**Files:**
- Modify: `android/jni/src/lib.rs` (new exports; existing `photo_json` reused)
- Modify: `android/app/src/main/java/org/vork/photos/Core.kt` (externals)
- Create: `android/app/src/main/java/org/vork/photos/Views.kt` (`RowSource`, `GroupSource`, `TimelineLayout`)
- Modify: `android/app/build.gradle.kts` (`testImplementation("junit:junit:4.13.2")`)
- Test: `android/app/src/test/java/org/vork/photos/ViewsTest.kt`

**Interfaces:**
- Consumes: Task 2's `Library::view_*`, `group_*`, `covers`, `merge_album_groups`.
- Produces — JNI (`Core.kt`), every answer a JSON string, errors as `{"error": "…"}`:
  - `viewOpen(libraries: String, spec: String, pos: Long, len: Long): String` — `spec` JSON `{"timeline":true}` | `{"album":["A","a"]}` | `{"person":"<id>"}` | `{"library":true}`; answer `{"view":id,"version":v,"total":n,"start":s,"rows":[photo…]}`.
  - `viewRead(view: Long, pos: Long, len: Long): String` — same shape.
  - `viewWait(view: Long, version: Long, pos: Long, len: Long, timeoutMs: Long): String` — `{"version":v,"total":n,"ops":[{"op":"insert"|"remove"|"update","pos":p,"row":photo|null}…]}` or `{"reset":{page}}`.
  - `viewClose(view: Long)`.
  - `groupOpen(libraries: String, spec: String, pos: Long, len: Long): String` — `spec` `"days"|"albums"|"people"`; answer `{"view":id,"version":v,"total":n,"start":s,"groups":[{"value":…,"count":n,"first":photo}…]}`; `groupRead`, `groupWait` (`ops` `upsert`/`remove`), `groupClose` likewise.
  - `albums(libraries: String): String` — `merge_album_groups` over the whole albums group view (opened, read whole — albums are few — and closed) plus `covers`; `[{"name","count","variants":[…],"cover":photo}]`.
  - `Core.photosBegin/photosPage/photosEnd/photos` are removed from `Core.kt` and the JNI (the desktop front ends don't use JNI).
- Produces — Kotlin (`Views.kt`):
  - `class RowSource(val libraries: List<String>, val spec: JSONObject, private val api: ViewApi = CoreViewApi, val pageSize: Int = 200, val keepPages: Int = 8)` with `var total: Int` (Compose state), `fun get(pos: Int): Photo?` (null and schedules a load if its page isn't held), `suspend fun open()`, `suspend fun ensure(pos: Int)`, `suspend fun waitAndApply(timeoutMs: Long)` (one `viewWait` for the window around the last `ensure`d position; applies ops to held pages, shifting positions; on `reset` replaces the window; on an error containing `no such view` reopens and reloads the held pages), `fun close()`, `val version: Int` (bumped on every change, for recomposition).
  - `interface ViewApi` with the JNI calls above, `object CoreViewApi : ViewApi` forwarding to `Core` — the seam the unit tests fake.
  - `class GroupSource(libraries, spec: String, api: ViewApi)` — reads all groups (windows of 500 until `total`), keeps them, `waitAndApply` like `RowSource`.
  - `class TimelineLayout(days: List<Pair<String, Int>>)` — cells: for each day a heading cell then `count` photo cells; `val cells: Int`; `fun at(cell: Int): TimelineCell` (`Heading(day)` or `Pic(row: Int)`); `fun cellOf(row: Int): Int`; `fun monthAt(cell: Int): String`.

- [ ] **Step 1: Write the failing JVM tests** in `ViewsTest.kt` with a fake `ViewApi` holding a list of 1000 fake photo JSONs:
  - `pages_load_on_demand`: `get(450)` is null at first; after `ensure(450)` it is photo 450; only pages 2 (and its neighbours) were read; `total == 1000`.
  - `keeps_at_most_keepPages_pages`: ensuring 20 far-apart positions leaves ≤ 8 pages held.
  - `applies_ops_and_keeps_window`: fake wait answers `insert pos 0 row X`, `remove pos 451`; afterwards `get(0) == X`, the photo formerly at 449 is at 450, `total == 1000`.
  - `reopens_after_no_such_view`: fake `viewWait` answers `{"error":"no such view"}` once; `waitAndApply` reopens (a new `viewOpen` call) and the held page is reloaded; no exception escapes.
  - `layout_cells`: days `[("2024-08-02",3),("2024-08-01",2),("",1)]` → `cells == 9`; `at(0) == Heading("2024-08-02")`, `at(1) == Pic(0)`, `at(4) == Heading("2024-08-01")`, `at(5) == Pic(3)`, `at(7) == Heading("")`, `at(8) == Pic(5)`; `cellOf(3) == 5`; `monthAt(5) == "2024-08"`.
- [ ] **Step 2: Run** `cd android && ./gradlew :app:testDebugUnitTest` (via PowerShell `.\gradlew.bat`) → FAIL (classes missing).
- [ ] **Step 3: Implement** the JNI exports, `Core.kt` externals and `Views.kt`.
- [ ] **Step 4: Run** the unit tests → PASS; `powershell -Command "& .\build-apk.ps1 -Abis arm64-v8a"` builds (screens still use the old calls only where Task 4 replaces them; keep the build green by leaving `Gallery.load` compiling — Task 4 rewrites it).
- [ ] **Step 5: Commit** ("Android: view handles through JNI; RowSource keeps a window of rows, TimelineLayout lays out days (ADR-0041)").

### Task 4: Screens on views

**Files:**
- Modify: `android/app/src/main/java/org/vork/photos/MainActivity.kt` (`Gallery`), `Timeline.kt`, `Albums.kt`, `People.kt`, `Viewer.kt`, `Images.kt` (`face(person, …)`)

**Interfaces:**
- Consumes: Task 3's `RowSource`, `GroupSource`, `TimelineLayout`, `Core.albums`, `Core.people` (unchanged: contacts, read per library as today).
- Produces: `Gallery` without `photos`: `timeline: RowSource`, `days: GroupSource`, `albums: List<Album>` (from `Core.albums`, refreshed when the albums group view changes), `people: List<Person>` with `counts: Map<String, Int>` and `faces: Map<String, Photo>` from the `people` group view, `libraryCounts: Map<String, Int>` (a `{"library":true}` view per shown library, length 0, totals only); `Gallery.rows(spec)` returning a `RowSource` for an album or person (closed when its screen leaves).

- [ ] **Step 1: Gallery.load** opens, for the shown libraries: the timeline `RowSource`, the `days` group view, the `people` group view, `Core.albums`, the library counts. The first screen draws as soon as `days` and the timeline's first page are in (log `vork-photos: first rows in N ms` from process start — `android.os.Process.getStartElapsedRealtime()` — when the first thumbnail row is composed). One coroutine per open view loops `waitAndApply(60_000)`; when the days view changes, the layout is rebuilt and the visible window re-ensured. Hiding/showing a library closes every view and reloads.
- [ ] **Step 2: Timeline** builds its grid from `TimelineLayout` (`items(layout.cells)`), each `Pic(row)` cell calls `ensure(row)` and draws `timeline.get(row)` or a placeholder box; keys are cell indexes; the scrubber maps a fraction to a cell and labels it with `monthAt`. Selection holds `(ns,id)` refs taken from loaded rows.
- [ ] **Step 3: Albums / People / album and person screens:** albums list from `gallery.albums`; an album's grid is a `RowSource(Spec.album(variants))` with the same grid code (no day headings needed: one heading-less layout); People sorted as today using the group counts; `Avatar` uses `gallery.faces[person.id]` (the person group's first row, which carries `face:<id>`) instead of scanning all photos; the drawer's per-library count uses `libraryCounts`.
- [ ] **Step 4: Viewer** pages over a `RowSource` (`pageCount = total`, page i → `get(i)`/`ensure(i)`), opened from the source and position that was tapped; `current()` reads from it.
- [ ] **Step 5: Remove** every use of `gallery.photos`, `Photo.list`/`PHOTO_PAGE` loading and `Core.changeCounts`/`waitChange` (views' waits replace them); grep proves it: `grep -rn "gallery.photos\|photosBegin\|waitChange" android/app/src` → nothing.
- [ ] **Step 6: Build and run** on the phone (adb): timeline scrolls through all of Photos, scrubber to 2014 and back, open a photo and swipe, favourite it (star shows at once and stays after a change arrives), an album and a person open with the right counts, the drawer counts match, hide/show a library. Leave the app in the background 3 min and return: same place, no error.
- [ ] **Step 7: Commit** ("Android: timeline, albums, people and viewer read only what they show (ADR-0041)").

### Task 5: Measure and record

**Files:**
- Create: `android/measure-start.ps1`
- Modify: `vork-storage/docs/adr/0041-live-views.md` (Status line: part 3 measured)

- [ ] **Step 1: Write** `measure-start.ps1 -Serial <adb serial> -Runs 5`: for each run `adb shell am force-stop org.vork.photos`, clear logcat, `adb shell am start -W -n org.vork.photos/.MainActivity`, wait for the `first rows in N ms` line (timeout 30 s), and `adb shell dumpsys meminfo org.vork.photos` TOTAL PSS after 10 s; prints each run and the median.
- [ ] **Step 2: Run** on the phone with all of Photos shown (the storage app's vorkd already running). Expected: median under 2000 ms; PSS reported.
- [ ] **Step 3: Run** on the Mi Box once vØrk, vØrk storage and vork-photos are installed there (the user brings the USB stick on Monday 2026-12-15). Expected: median under 2000 ms. If it misses, the result says by how much, and ADR approach 3 (draw the last first screen while views open) is the next step — not part of this plan.
- [ ] **Step 4: Record** both results in ADR-0041's Status line and commit in vork-storage ("ADR-0041: part 3 measured on the phone and the Mi Box").
