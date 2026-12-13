# Lasting changes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An app's start asks vorkd only what changed since it last ran, even across vorkd and app restarts, and vork-photos' list no longer crosses JNI as one string.

**Architecture:** vork-store keeps each library's change count and log in the index, written in the transaction that applies the records. vorkd answers `Watch`/`Changes` from it instead of its in-memory log. libvork's shared `QueryCache` is saved to and loaded from a file; Android apps name the file, desktop programs get a default one. vork-photos' JNI keeps the photo list as a snapshot and hands Kotlin pages.

**Tech Stack:** Rust (redb, tokio, rmp-serde), Kotlin (Android), JNI.

**Spec:** `docs/adr/0040-lasting-changes.md`

## Global Constraints
- Protocol unchanged: `Request::Watch`, `Request::Changes`, `Response::Changed`, `Response::ChangesSince` keep their fields and meaning.
- Log limit `CHANGE_LOG_MAX = 50_000` record IDs per library, oldest dropped first.
- A new log starts at `max(now_ms, store's highest count so far + 1)`.
- Cache file: MessagePack via `rmp_serde`, written to `<file>.<pid>.tmp` then renamed; a file that won't decode is ignored.
- Cache writes: outside the cache's lock, at most every 5 s while dirty, and on `flush_query_cache()`.
- Photos pages: 2000 per page, from one snapshot.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. vork-photos has someone else's uncommitted work in `Core.kt`, `MainActivity.kt`, `People.kt`, `Viewer.kt`, `android/jni/src/lib.rs`, `core/src/lib.rs`, `windows/src/app.rs`: commit only this plan's hunks (stage with `git apply --cached` from a diff of just them), never theirs.

## Review Focus
- vorkd restarted between two `Changes` calls: the second answers the touched records, not "read it all" (Task 1 test `log_survives_reopen`).
- A clock set back between two log starts: the new log's start is still above every older count (Task 1 test `fresh_log_starts_above_every_earlier_count`).
- A library leaving and joining again: an app's count from before the leave gets "read it all", never a partial answer (Task 1 test `leaving_drops_the_log`).
- A corrupt or truncated cache file: the app starts as with no file (Task 3 test `a_broken_file_is_ignored`).
- Photos changing between two pages: pages come from one snapshot (Task 5 test `pages_come_from_one_snapshot`).

---

### Task 1: The change log in vork-store

**Files:**
- Create: `crates/vork-store/src/changes.rs`
- Modify: `crates/vork-store/src/db.rs` (`apply_records`, `replace_namespace`, `open_tables`), `crates/vork-store/src/namespaces.rs` (`leave_namespace`), `crates/vork-store/src/lib.rs` (mod, re-exports)
- Test: `crates/vork-store/tests/changes.rs`

**Interfaces:**
- Produces (on `SlabStore`):
  - `pub const CHANGE_LOG_MAX: usize = 50_000;`
  - `pub enum LogAs { Change, Fresh }`
  - `pub fn apply_records(&self, ns: &str, changes: &[(RecordId, Option<Record>)]) -> Result<u64, StoreError>`: now returns the library's change count after it; logs the touched IDs as one change (`LogAs::Change`) in the same write transaction. Empty `changes`: no write, returns the current count.
  - `pub fn replace_namespace(&self, ns: &str, records: &[Record]) -> Result<u64, StoreError>`: logs the differing records; more than `CHANGE_LOG_MAX` differ → the log starts afresh.
  - `pub fn change_count(&self, ns: &str) -> Result<u64, StoreError>`: creates the log at first use.
  - `pub fn changes_since(&self, ns: &str, since: u64) -> Result<(u64, Option<Vec<RecordId>>), StoreError>`: `(count, Some(sorted unique IDs))`, `Some(empty)` when `since == count`, `None` when `since < from` or `since > count`.
  - `pub fn log_afresh(&self, ns: &str) -> Result<u64, StoreError>`: starts the log afresh (deleted, undeleted, channel replaced).
- Tables: `CHANGE_META: TableDefinition<&str, (u64, u64)>` (ns → (from, count)), key `""` holds `(0, highest count the store gave)`; `CHANGE_LOG: TableDefinition<&[u8], &[u8]>` (ns ‖ 0x00 ‖ count BE → concatenated 16-byte IDs).

- [ ] **Step 1: Write the failing tests** in `crates/vork-store/tests/changes.rs` (store helper as in `tests/db.rs`, `rec(id, attrs)` likewise):
  - `changes_are_counted_and_told`: `c0 = change_count("p")`; `apply_records` puts ids 1, 2 → `c1 == c0 + 1`; delete 1 → `c2 == c1 + 1`; `changes_since("p", c0) == (c2, Some(vec![[1;16],[2;16]]))`; `changes_since("p", c1) == (c2, Some(vec![[1;16]]))`; `changes_since("p", c2) == (c2, Some(vec![]))`; `changes_since("p", c0 - 1).1 == None`; `changes_since("p", c2 + 1).1 == None`.
  - `log_survives_reopen`: write, note count, drop the store, `SlabStore::open` the same dir, `changes_since(ns, old)` still `Some`, `change_count` unchanged.
  - `fresh_log_starts_above_every_earlier_count`: `apply_records` 3 times on "a"; `log_afresh("b")` and `change_count("c")` both `> change_count("a")`; `log_afresh("a") > ` the earlier count of "a", and `changes_since("a", earlier) .1 == None`.
  - `the_oldest_changes_drop_past_the_limit`: one change touching `CHANGE_LOG_MAX` IDs then one touching 1 → `changes_since(first count - 1).1 == None`, `changes_since(first count) == Some(1 id)`.
  - `replace_logs_only_what_differs`: records 1, 2, 3; `replace_namespace` with 1 unchanged, 2 changed, 3 gone, 4 new → since before it: `Some([2,3,4])`.
  - `leaving_drops_the_log`: write, note count, `leave_namespace`, then `changes_since(ns, count).1 == None`.
- [ ] **Step 2: Run** `cargo test -p vork-store --test changes`. Expected: compile errors (functions missing).
- [ ] **Step 3: Implement** `changes.rs` (tables, `log_change(w, ns, ids) -> u64`, `log_fresh(w, ns) -> u64`, reads) with all writes taking the caller's `WriteTransaction`; change `apply_records`/`replace_namespace` to call them inside their transaction; `leave_namespace` removes the ns's meta and log rows; `open_tables` opens both tables. A new log's `from` = its first count; the start rule from Global Constraints uses the `""` row.
- [ ] **Step 4: Run** `cargo test -p vork-store`. Expected: all pass (the old `tests/db.rs` too).
- [ ] **Step 5: Commit** `vork-store: each library's change log kept in the index (ADR-0040)`.

### Task 2: vorkd answers from the lasting log

**Files:**
- Modify: `crates/vork-storage-node/src/bin/vorkd.rs` (`Daemon.changes`, `changes_base`, `change_log`, `ChangeLog`, `ns_changed_records`, `ns_changed`, `changes_since`, `Request::Watch`, the apply at ~7400, the rewrite at ~7406, the channel at ~7944, `leave_now` ~1499, the uses at ~1931 and ~7068), `crates/vork-storage-node/src/bin/vork-storage.rs` (new `changes LIB SINCE`)

**Interfaces:**
- Consumes: Task 1's `apply_records -> u64`, `replace_namespace -> u64`, `change_count`, `changes_since`, `log_afresh`.
- Produces: `ns_changed_records(d, ns, count: u64)`: only records the count in `d.changes` and wakes watchers. `changes_base`, `change_log` and `ChangeLog` are gone. CLI `vork-storage changes LIB SINCE` prints `count N` then one changed ID per line, or `read it all`.

- [ ] **Step 1:** Replace the in-memory log: the apply site passes the count `apply_records` returns; `replace_namespace` likewise; `ns_changed` calls `d.store.log_afresh(ns)`; `Request::Changes` uses `d.store.changes_since`; `Watch` reads `d.changes` and falls back to `d.store.change_count(ns)`; `leave_now` keeps removing `d.changes[ns]` (the store drops the log).
- [ ] **Step 2: Run** `cargo test -p vork-storage-node` and `cargo build --release -p vork-storage-node`. Expected: pass, no warnings about unused items.
- [ ] **Step 3: Verify live** on the PC: install the new `vorkd.exe` (keep `vorkd.exe.prev-20261213`), `vork-storage changes photos 0` → `read it all`; take `count N` from `vork-storage changes photos 1`; `vork-storage stop` (vork-storage-run restarts it); `vork-storage changes photos N` → `count N` (or more) and IDs, not `read it all`.
- [ ] **Step 4: Commit** `vorkd: Watch and Changes from the lasting log; vork-storage changes LIB SINCE`.

### Task 3: QueryCache kept in a file

**Files:**
- Modify: `crates/libvork/src/lib.rs` (`QueryCache`)
- Test: in `crates/libvork/src/lib.rs` `#[cfg(test)]`

**Interfaces:**
- Produces:
  - `pub fn keep_query_cache(path: std::path::PathBuf)`: names the file; loads it into `shared_query_cache()` if that is still empty; starts (once) a thread that every 5 s writes the cache when dirty.
  - `pub fn flush_query_cache()`: writes now if dirty.
  - `QueryCache::to_bytes(&self) -> Vec<u8>` and `QueryCache::from_bytes(b: &[u8]) -> Option<QueryCache>` (answers and order; `no_changes` not kept); `dirty: bool` set when `query` changed an answer.
  - Default on desktop: the first `shared_query_cache()` use with no file named picks `<cache dir>/vork/<exe stem>-queries.bin` (`%LOCALAPPDATA%`, `$XDG_CACHE_HOME` or `~/.cache`, Haiku `~/config/cache`); none on Android (`target_os = "android"`).
- [ ] **Step 1: Write failing tests:** `the_cache_comes_back_from_its_bytes` (two answers with records round-trip equal, counts kept); `a_broken_file_is_ignored` (`from_bytes(b"junk") == None`, and `keep_query_cache` on a file of junk leaves the cache empty and doesn't panic); `a_written_file_replaces_the_old_whole` (write via the flush path to a temp dir; no `.tmp` left; file decodes).
- [ ] **Step 2: Run** `cargo test -p libvork query_cache`. Expected: FAIL (missing).
- [ ] **Step 3: Implement.** Serialize under the lock into bytes, write and rename outside it.
- [ ] **Step 4: Run** `cargo test -p libvork`. Expected: PASS.
- [ ] **Step 5: Commit** `libvork: the shared query cache kept in a file across starts (ADR-0040)`.

### Task 4: Android apps name the file

**Files:**
- Modify: each app's `android/jni/src/lib.rs` (`keepQueryCache(path)`, `flushQueryCache()`), its `Core.kt` (the externals), and where it calls `Core.init` (then `Core.keepQueryCache(File(context.cacheDir, "queries.bin").path)`), plus `flushQueryCache()` in its main activity's `onStop`: vork-media (`Vork.kt`), vork-music (`Vork.kt`), vork-photos (`VorkStorage.kt`), vork-contacts, vork-map. Each app's `Cargo.lock` for the libvork bump.

**Interfaces:** Consumes Task 3's `keep_query_cache`, `flush_query_cache`.

- [ ] **Step 1:** Add the two JNI functions and calls per app.
- [ ] **Step 2: Build** each APK (`build-apk.ps1 -Abis arm64-v8a`). Expected: BUILD SUCCESSFUL each.
- [ ] **Step 3: Verify** on the phone (adb): start Media, close it, `am force-stop` vorkd's app and Media, start Media again: its log shows no whole read of the music library (time to the home screen well under the first start's).
- [ ] **Step 4: Commit** per repo `Android: the query cache kept in the app's cache folder (ADR-0040)`.

### Task 5: vork-photos' list in pages

**Files:**
- Modify: `vork-photos/android/jni/src/lib.rs`, `vork-photos/android/app/src/main/java/org/vork/photos/Core.kt`, `MainActivity.kt` (`load()`)
- Test: `vork-photos/android/jni/src/lib.rs` `#[cfg(test)]`

**Interfaces:**
- Produces: JNI `photosBegin(libraries: String): String` → `{"count": N}` or `{"error": "…"}` (keeps the list as the snapshot); `photosPage(offset: Int, limit: Int): String` → JSON array of `photo_json` of `snapshot[offset .. offset+limit]`; pure helper `fn page<T: Clone>(all: &[T], offset: usize, limit: usize) -> Vec<T>`.
- [ ] **Step 1: Write failing tests:** `pages_cover_the_list_once` (5 items, pages of 2 → 2,2,1, then empty); `pages_come_from_one_snapshot` (begin with list A, replace the source, pages still from A until the next begin).
- [ ] **Step 2: Run** `cargo test` in `vork-photos/android/jni`. Expected: FAIL.
- [ ] **Step 3: Implement**; `load()` calls `photosBegin` per library, then `photosPage` in steps of 2000, adding to `all` as now.
- [ ] **Step 4: Run** the tests and build the APK. Expected: PASS, BUILD SUCCESSFUL.
- [ ] **Step 5: Commit only these hunks** (see Global Constraints) `Android: the photo list reaches Kotlin in pages of 2000 (ADR-0040)`.

### Task 6: Deploy and update the ADR
- [ ] TrueNAS and cafa vorkd: after Task 2 passes on the PC, with the owner's OK (production).
- [ ] ADR-0040 status: built, with the commits; point 3 notes that desktop programs get the default file.
