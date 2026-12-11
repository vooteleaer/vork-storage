# vork-classify per-library settings Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** vork-classify takes, per library, a list of tasks (scrapers now, translators later) from its own settings file, runs every scraper of a library with the highest score winning, and serves a settings page on its search port.

**Architecture:** A new `settings` module owns `classify.json` (keyed by library address, tasks kept as JSON so unknown kinds survive). The `Catalogue` trait gains a name, so sources are `<name>:release/<id>`; `decide_all` runs a library's catalogues and picks the winner. The binary's loop and the HTTP server both read the settings; saving wakes the loop.

**Tech Stack:** Rust, serde_json, tiny_http (as now). No new dependencies.

**Spec:** `docs/adr/0039-classify.md`, section "Addendum 2026-12-11: tasks chosen per library".

## Global Constraints
- Settings file: `--settings FILE`, default `<store>/classify.json`; keyed by library address; task `{"type":"scraper","scraper":"musicbrainz"}`; unknown types and scrapers kept as written and skipped.
- Only libraries whose `NsInfo` answers and whose writers give this node `write` are written; an `NsInfo` error means not available (not "try", as now).
- A library not in the settings does nothing. `--ns` overrides: MusicBrainz on the named libraries, settings ignored.
- Tie: the current source's scraper stays, else the first in the list. A scraper failing doesn't hold the others back: the best match among those that answered is written; only when no scraper matched and one failed is it an error (left for the next pass).
- `POST /settings` JSON only (415 otherwise), own devices only (`trusted`), as `/choose`.
- Code comments and commits in English; commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus
- A hand-edited or half-written `classify.json` (bad JSON): the program keeps running with nothing chosen and never overwrites the file on load; saving from the page replaces it whole (Task 1 test `a_broken_file_is_an_error`).
- A library renamed or joined under another local name: settings follow the address (Task 3 test `libraries_are_chosen_by_address`).
- Two scrapers with equal scores on every pass: the written source doesn't change (Task 2 test `a_tie_keeps_the_current_source`).
- A page posting a scraper this build doesn't know, or to a read-only library: 400, file unchanged (Task 4 tests).
- Settings saved while a pass runs: the next pass sees them; nothing written for a library just turned off after its current album (Task 3, by reading settings at the start of each library).

---

### Task 1: The settings file

**Files:**
- Create: `crates/vork-classify/src/settings.rs`
- Modify: `crates/vork-classify/src/lib.rs` (add `pub mod settings;`)

**Interfaces:**
- Produces: `pub struct Settings { pub libraries: BTreeMap<String, Library> }`, `pub struct Library { pub name: String, pub tasks: Vec<serde_json::Value> }` (both Serialize/Deserialize/Default/Clone, `#[serde(default)]`); `pub fn load(path: &Path) -> Result<Settings, String>` (missing file → default); `pub fn save(path: &Path, s: &Settings) -> Result<(), String>` (write `<path>.tmp`, rename); `impl Settings { pub fn scrapers(&self, address: &str) -> Vec<String> }` (the `scraper` of each task whose `type` is `"scraper"`, in order, duplicates dropped).

- [ ] **Step 1: Write failing tests** in `settings.rs`: `a_missing_file_is_empty` (load of a nonexistent path → `libraries.is_empty()`); `a_broken_file_is_an_error` (file `{` → Err, file left as `{`); `unknown_tasks_are_kept` (save a library with tasks `[{"type":"scraper","scraper":"musicbrainz"},{"type":"translator","to":["et"]}]`, load → both tasks equal, `scrapers(addr) == ["musicbrainz"]`); `scrapers_come_in_order_once` (tasks musicbrainz, discogs, musicbrainz → `["musicbrainz","discogs"]`).
- [ ] **Step 2:** `cargo test -p vork-classify settings` → FAIL (module missing).
- [ ] **Step 3:** Implement as in Interfaces.
- [ ] **Step 4:** `cargo test -p vork-classify settings` → 4 passed.
- [ ] **Step 5:** Commit `vork-classify: a settings file of tasks per library`.

### Task 2: Named catalogues, the best of several

**Files:**
- Modify: `crates/vork-classify/src/catalogue.rs` (trait gains `fn name(&self) -> &'static str;`, MusicBrainz answers `"musicbrainz"`; add `pub const SCRAPERS: &[(&str, &str)] = &[("musicbrainz", "MusicBrainz (music)")];` and `pub fn scraper(name: &str, user_agent: &str) -> Option<Arc<dyn Catalogue + Send + Sync>>`)
- Modify: `crates/vork-classify/src/write.rs` (sources from the name; `decide_all`)
- Modify: test fakes in `write.rs` and `serve.rs` (each gets a `name`)

**Interfaces:**
- Produces: `pub fn source(cat: &str, release: &str) -> String` → `"<cat>:release/<release>"`; recordings `"<cat>:recording/<id>"`. `write_release(..)` and `steps(..)` gain a first parameter `catalogue: &str`. `pub fn decide_all(album: &Album, cats: &[Arc<dyn Catalogue + Send + Sync>]) -> Result<(Outcome, usize), String>` — the outcome and the index of the catalogue that gave it (0 for Wait/NotFound).
- Tie rule: equal scores → the catalogue named by the prefix (before `:`) of the album's first track's `source`, if among the tied; else the lowest index.

- [ ] **Step 1: Failing tests** in `write.rs`: `the_highest_score_wins` (fake "a" gives a 0.2 release, fake "b" a 1.0 one → index 1, score 1.0); `a_tie_keeps_the_current_source` (both 1.0, album's tracks `source = "b:release/x"` → index 1); `a_tie_without_a_source_takes_the_first` (both 1.0, no source → index 0); `a_failing_scraper_doesnt_hold_back_the_others` (a fails, b gives 0.2 → index 1, score 0.2); `a_failure_without_any_match_is_an_error` (a fails, b finds nothing → Err); `sources_name_the_scraper` (`steps("discogs", ..)` writes `media.source = "discogs:release/<id>"`). Existing tests updated to pass `"musicbrainz"`.
- [ ] **Step 2:** `cargo test -p vork-classify` → the new tests FAIL (compile errors first, then assertion failures once stubs exist).
- [ ] **Step 3:** Implement; `serve.rs` search answer uses `source(cat.name(), id)`.
- [ ] **Step 4:** `cargo test -p vork-classify` → all pass.
- [ ] **Step 5:** Commit `vork-classify: scrapers named, the best of several wins`.

### Task 3: The loop follows the settings

**Files:**
- Modify: `crates/vork-classify/src/bin/vork-classify.rs`
- Create: `crates/vork-classify/src/libraries.rs` (pure selection, testable)

**Interfaces:**
- Consumes: `settings::{load, Settings}`, `catalogue::scraper`, `write::decide_all`.
- Produces: `pub struct Lib { pub name: String, pub address: String, pub writable: bool }`; `pub fn chosen(s: &Settings, libs: &[Lib]) -> Vec<(String, Vec<String>)>` — (local name, scrapers) for each writable library with at least one known scraper (unknown scraper names dropped against `SCRAPERS`); `pub fn list(conn: &mut Conn) -> Vec<Lib>` — `Namespaces`, then `NsInfo` per name; a name whose `NsInfo` fails is left out; `me` left out.
- Binary: `--settings FILE`; settings loaded at the start of each library's pass (a broken file → logged, nothing chosen); the wait between passes is `recv_timeout(every)` on an `mpsc::Receiver<()>` whose sender goes to the server; a wake clears `seen`.

- [ ] **Step 1: Failing tests** in `libraries.rs`: `libraries_are_chosen_by_address` (settings keyed `"addr1"`, library named `"musik"` with address `"addr1"` → chosen `("musik", ["musicbrainz"])`); `read_only_libraries_are_left_alone` (writable false → not chosen); `unknown_scrapers_are_skipped` (tasks discogs only → not chosen); `libraries_not_in_the_settings_do_nothing`.
- [ ] **Step 2:** `cargo test -p vork-classify libraries` → FAIL.
- [ ] **Step 3:** Implement `libraries.rs`; rewrite the binary's loop to use `list` + `chosen` (or `--ns` with musicbrainz), `decide_all` with the library's catalogues, and the wake channel.
- [ ] **Step 4:** `cargo test -p vork-classify` → all pass; `cargo build -p vork-classify --release` → builds.
- [ ] **Step 5:** Commit `vork-classify: libraries and scrapers from the settings file`.

### Task 4: Settings page, search across scrapers

**Files:**
- Modify: `crates/vork-classify/src/serve.rs`
- Create: `crates/vork-classify/src/page.html` (served at `/` via `include_str!`)

**Interfaces:**
- Consumes: `libraries::{list, Lib}`, `settings::{load, save}`, `catalogue::{SCRAPERS, scraper}`.
- `serve(addr, conn, settings_path: PathBuf, user_agent: String, wake: mpsc::Sender<()>)`.
- `GET /settings` → `{"scrapers":[{"id","name"}], "libraries":[{"name","address","writable","tasks":[…]}]}` — built by `pub fn settings_answer(s: &Settings, libs: &[Lib]) -> Value`.
- `POST /settings` body `{"address", "tasks"}` → `pub fn apply(s: &mut Settings, libs: &[Lib], body: &Value) -> Result<(), (u16, String)>`: 400 for an address not in `libs`, a read-only library, or a scraper task naming a scraper not in `SCRAPERS`; tasks of other types kept as sent. On Ok: `save`, `wake.send(())`, answer `{"ok":true}`.
- `/search?ns&album&q`: the album's library's scrapers (by its address); answers from all, merged, ranked by score, each with its `source`. `/choose`: catalogue by the source's prefix; a prefix not among `SCRAPERS` → 400.
- Page: plain HTML + script, no external files; a row per library (name, read-only label, a checkbox per scraper), saving on change; text in English.

- [ ] **Step 1: Failing tests** in `serve.rs`: `settings_answer_lists_writability`; `a_read_only_library_is_refused` (400, settings unchanged); `an_unknown_scraper_is_refused` (400); `other_tasks_are_kept_as_sent` (a translator task survives `apply`); `search_ranks_answers_of_every_scraper` (two fakes, sources `a:release/…` and `b:release/…`, ranked by score); existing tests adjusted.
- [ ] **Step 2:** `cargo test -p vork-classify serve` → FAIL.
- [ ] **Step 3:** Implement; the page.
- [ ] **Step 4:** `cargo test -p vork-classify` → all pass. Run the binary on the PC with `--listen 127.0.0.1:8743 --settings <scratch>/classify.json` and check `GET /`, `GET /settings`, a `POST /settings` turning MusicBrainz on for `meedia-test`, and that a pass starts.
- [ ] **Step 5:** Commit `vork-classify: a settings page, search across a library's scrapers`; update `packaging/docker/storage.yaml`'s commented service with `--settings /data/classify.json`.
