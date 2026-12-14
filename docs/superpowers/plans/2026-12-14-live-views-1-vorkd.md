# Live views, part 1: vorkd and libvork — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** vorkd answers live, windowed, ordered views and group views over one or more libraries, with deltas, and libvork and the CLI can use them.

**Architecture:** A view is materialized in vorkd as a sorted list of `(order key bytes, library, record id)` built from the existing `ATTRS` index (no record decoding at open), filtered by the existing terms. It catches up lazily from the ADR-0040 change log whenever it is read or waited on, producing position-based ops kept in a short ring. Group views are built the same way and keep counts and a representative per group. Views live in a registry in the daemon, keyed by their definition so clients share them, and are dropped when idle.

**Tech Stack:** Rust; redb (vork-store); tokio (vorkd); serde/msgpack API (libvork).

**Spec:** `docs/adr/0041-live-views.md` (Decisions 1, 2, 3, 7, 8).

Not in this part: answering local requests before vorkd has reached the vØrk node (ADR-0041 Decision 7), which part 3 measures on the Mi Box and fixes if the 2 s goal needs it; views over a Link to an own node.

Part 2 (derived keys v1 in vork-core with vectors, written by vork-extractd) and part 3 (vork-photos on views) are separate plans; Music, Media, Map, Contacts, Calendar and the `QueryCache` removal follow those.

## Global Constraints
- Filter: the existing terms, AND-ed; a term may list alternatives for one key separated by ` | ` (`type^=image/ | type=photo`), the only OR. Alternatives on different keys are an error.
- Order: one or more `(key, asc|desc)`; a key may name fallbacks `a|b` evaluated per record in that order; ties broken by library name then record ID; records without any order key come last. A list value orders by its first element. Values of different types order by the store's type tag (ints before strings), as the index does.
- Windows are by position (exact, from the materialized list) or by anchor; a client never receives a whole set unless it asks for a window that big.
- Deltas: `Insert{pos,row}`, `Remove{pos}`, `Update{pos,row}`, plus the total count; more than 256 ops since the client's version, or a library rewrite (the change log says "read it all"), answer `Reset`.
- Group buckets: `value` (as is), `year`, `month`, `day` (of an Int in ms since the epoch, or of an ISO-8601 string's leading `YYYY-MM-DD`), `dir` (a path's parent folder), `prefix(n)` (first n chars, case folded), and `keys(p)` (group by attribute *names* starting with `p`, for `person:*`).
- App tokens: a view over a library needs read rights on every library it names (same check as `Query`).
- Repo docs, code comments and commits in English; commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus
1. A record that changes so it leaves the filter while its library's log was reset meanwhile: the view must answer `Reset`, never keep a stale row (Task 3 test `reset_when_log_starts_afresh`).
2. Two clients on one shared view with different versions: each gets the ops since its own version (Task 3 test `two_clients_catch_up_independently`).
3. A record in two albums (list value) under `value` grouping counts in both; removing it from one album updates only that group (Task 4 test `list_values_group_under_each`).
4. A view over a library the app token can't read is refused, even when another library in the same view is allowed (Task 6 test `view_needs_read_on_every_library`).
5. A view nobody touches for 120 s is dropped, and a later wait on its ID answers "no such view" so the client reopens (Task 6 test `idle_view_is_dropped`).

---

### Task 1: View definition and the materialized order (vork-store)

**Files:**
- Create: `crates/vork-store/src/views.rs`
- Modify: `crates/vork-store/src/lib.rs` (add `mod views; pub use views::{Filter, Order, OrderKey, ViewSet, Entry};`), `crates/vork-store/src/db.rs` (make `sort_key`, `index_values`, `attr_prefix`, `after` `pub(crate)`)
- Test: `crates/vork-store/tests/views.rs`

**Interfaces:**
- Produces:
  - `pub struct Filter(pub Vec<Vec<Term>>)`; `Filter::parse(terms: &[String]) -> Result<Filter, String>`; `Filter::matches(&self, r: &Record) -> bool`.
  - `pub struct OrderKey { pub keys: Vec<String>, pub desc: bool }`; `pub struct Order(pub Vec<OrderKey>)`; `Order::parse(spec: &[String]) -> Result<Order, String>` where a spec item is `"taken|mtime desc"` or `"title"` (asc default).
  - `pub struct Entry { pub key: Vec<u8>, pub ns: String, pub id: RecordId }` — `key` is the composed sort bytes (per order key: the value's `sort_key`, inverted bytewise for desc, with a terminator so prefixes order right; missing → after all values).
  - `pub struct ViewSet { pub libs: Vec<String>, pub filter: Filter, pub order: Order, pub entries: Vec<Entry>, pub counts: HashMap<String, u64> }` sorted by `(key, ns, id)`.
  - `SlabStore::build_view(&self, libs: &[String], filter: Filter, order: Order) -> Result<ViewSet, StoreError>`: candidate IDs from the filter's index scans (union within an OR group, intersection across groups; no filter → all records of the library via `RECORDS` keys), order values from the order keys' `ATTRS` ranges, never decoding records except to resolve list values; `counts` = each library's `change_count` at build time.
  - `ViewSet::position(&self, ns: &str, id: &RecordId) -> Option<usize>`.

- [ ] **Step 1: Write the failing tests** in `crates/vork-store/tests/views.rs` (records made with the existing test helpers in `tests/db.rs`):
  - `orders_by_key_desc_with_ties_by_id`: three records `taken` = 10, 30, 20 → view `taken desc` IDs in order 30, 20, 10.
  - `fallback_key_orders_records_missing_the_first`: A `taken=5`, B only `mtime=7`, C neither → `taken|mtime desc` gives B, A, C.
  - `alternatives_are_or_within_one_key`: `type^=image/ | type=photo` keeps `image/png` and `photo`, drops `video/mp4`; `Filter::parse(["a=1 | b=2"])` is `Err`.
  - `merges_libraries`: two libraries, `title` asc → interleaved by title, ties by library name.
  - `missing_order_key_sorts_last_in_desc_too`.
- [ ] **Step 2: Run** `cargo test -p vork-store --test views` — Expected: FAIL (unresolved `views`).
- [ ] **Step 3: Implement** `views.rs` as in Interfaces. The composed key must order: per order key, values asc or desc (desc by inverting the value's sort-key bytes), a shorter value before a longer one it prefixes (in asc; after, in desc), and a missing value after every value of that key, `Null` included, in both directions. Pick an escaping that gives these and test it (`missing_order_key_sorts_last_in_desc_too`, plus a case with values `"a"` and `"ab"` both ways).
- [ ] **Step 4: Run** `cargo test -p vork-store --test views` — Expected: PASS; then `cargo test -p vork-store` — Expected: all pass.
- [ ] **Step 5: Commit** `vork-store: views, an ordered and filtered list of a library's records (ADR-0041)`.

### Task 2: Windows and projection

**Files:**
- Modify: `crates/vork-store/src/views.rs`
- Test: `crates/vork-store/tests/views.rs`

**Interfaces:**
- Consumes: `ViewSet`, `Entry` (Task 1).
- Produces:
  - `pub enum Window { Start(usize, usize), End(usize), After(Anchor, usize), Before(Anchor, usize) }` — `Start(pos, len)`; `End(len)` = the last `len`; anchors exclusive.
  - `pub struct Anchor { pub ns: String, pub id: RecordId }` (resolved by `position`; an anchor no longer in the view answers from the position it would have had, by its old key if known, else from the start).
  - `ViewSet::window(&self, w: &Window) -> (usize, &[Entry])` (start position, entries).
  - `SlabStore::project(&self, ns: &str, id: &RecordId, keys: &[String], with_blocks: bool) -> Result<Option<Record>, StoreError>` — a record with only the asked keys (`prefix*` matches attribute names by prefix: `person:*`); blocks kept whole when `with_blocks`, else empty.

- [ ] **Step 1: Failing tests:** `window_start_and_end` (10 records: `Start(3,4)` → positions 3..7; `End(2)` → 8..10); `window_after_anchor` (`After(rec#4, 3)` → 5..8); `anchor_gone_answers_from_its_place` (remove rec#4 from the view list, `After(rec#4,2)` → entries at old position 4..6); `project_keeps_only_asked_keys` (`["taken","person:*"]` keeps `taken`, `person:a`, `person:b`, drops `path`; blocks empty unless `with_blocks`).
- [ ] **Step 2: Run** `cargo test -p vork-store --test views` — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — Expected: PASS.
- [ ] **Step 5: Commit** `vork-store: view windows and projected records`.

### Task 3: Catching up from the change log

**Files:**
- Modify: `crates/vork-store/src/views.rs`
- Test: `crates/vork-store/tests/views.rs`

**Interfaces:**
- Consumes: `SlabStore::changes_since(ns, since) -> (u64, Option<Vec<RecordId>>)` (ADR-0040), `Filter::matches`, `ViewSet`.
- Produces:
  - `pub enum Op { Insert(usize, String, RecordId), Remove(usize), Update(usize, String, RecordId) }`.
  - `pub struct Live { pub set: ViewSet, pub version: u64, ops: VecDeque<(u64, Op)> }` with `OPS_KEPT = 256`.
  - `Live::catch_up(&mut self, store: &SlabStore) -> Result<bool, StoreError>` — for each library whose `change_count` moved: `None` IDs → rebuild the set and clear the ring (version jumps, ring empty); else per changed ID: decode the record (`get_record`), remove its old entry (found via an `id → key` map kept beside `entries`), insert the new one if it matches; push one op per position change (a moved record is `Remove` then `Insert`; same position, changed record → `Update`). Returns whether anything changed.
  - `pub enum Since { Ops(Vec<Op>), Reset }`; `Live::since(&self, version: u64) -> Since` — `Reset` if `version` is older than the ring's oldest kept op or the ring was cleared after it.

- [ ] **Step 1: Failing tests:**
  - `insert_and_remove_produce_ops`: view `taken desc` of 3; add a record with the newest `taken` → `since(v0)` = `[Insert(0, ns, id)]`, count 4; delete the middle one → `Remove(2)` (positions after the insert).
  - `update_in_place_and_move`: change a non-order key → `Update(pos)`; change `taken` to the oldest → `Remove(old)`, `Insert(last)`.
  - `leaves_filter_is_removed`: `type=photo` view; set `type=video` → `Remove`.
  - `reset_when_log_starts_afresh`: force the log afresh (`log_afresh`) after a change → `since(v0)` = `Reset`, and the set equals a fresh `build_view`.
  - `two_clients_catch_up_independently`: versions v1 and v3 get ops after their own versions.
  - `more_than_kept_ops_is_reset`: 300 inserts → `since(v0)` = `Reset`.
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p vork-store` — Expected: all pass.
- [ ] **Step 5: Commit** `vork-store: live views catch up from the change log`.

### Task 4: Group views

**Files:**
- Create: `crates/vork-store/src/groups.rs`
- Modify: `crates/vork-store/src/lib.rs` (`mod groups; pub use groups::{Bucket, GroupSet, Group, GroupOp};`)
- Test: `crates/vork-store/tests/groups.rs`

**Interfaces:**
- Consumes: `Filter`, `Order`, `ViewSet` (the representative is a group's first record in the view's order), `Live::catch_up` pattern.
- Produces:
  - `pub enum Bucket { Value, Year, Month, Day, Dir, Prefix(usize), Keys(String) }`; `Bucket::parse(&str)` for `value|year|month|day|dir|prefix(N)|keys(P)`.
  - `pub struct Group { pub value: String, pub count: u64, pub first: (String, RecordId) }` — `value` rendered as text (`2024-08`, `/Music/Asia`, `person:4f…`).
  - `pub struct GroupSet { … groups ordered by value asc or desc … }`; `SlabStore::build_groups(&self, libs, filter, key: Vec<String> /*fallbacks*/, bucket: Bucket, order: Order, desc: bool) -> Result<GroupSet, StoreError>`.
  - `pub enum GroupOp { Upsert(usize, Group), Remove(usize) }`; `GroupSet::catch_up` and `since(version) -> Since<GroupOp>` as in Task 3 (make `Since` generic over the op type).

- [ ] **Step 1: Failing tests:** `months_of_ms_and_iso` (`mtime` Int ms and `taken` ISO string both bucket to `2024-08`); `dir_groups_by_parent_folder`; `list_values_group_under_each` (photo with `album=["A","B"]` counts in A and B; set `album=["A"]` → B's count drops, `Upsert` for B, A unchanged); `keys_groups_by_attribute_names` (`person:x`, `person:y`); `representative_is_first_in_order` (group's `first` is its newest by `taken desc`); `empty_group_is_removed`.
- [ ] **Step 2: Run** `cargo test -p vork-store --test groups` — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p vork-store` — Expected: all pass.
- [ ] **Step 5: Commit** `vork-store: group views with counts and buckets`.

### Task 5: The API (libvork)

**Files:**
- Modify: `crates/libvork/src/lib.rs`
- Test: `crates/libvork/src/lib.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces requests (serde, `snake_case` like the rest):
  - `ViewOpen { libraries: Vec<String>, terms: Vec<String>, order: Vec<String>, keys: Vec<String>, #[serde(default)] blocks: bool, window: WindowSpec }`
  - `ViewRead { view: u64, window: WindowSpec }`
  - `ViewWait { view: u64, version: u64, window: WindowSpec, timeout_ms: u64 }`
  - `ViewClose { view: u64 }`
  - `GroupOpen { libraries, terms, key: String /* "a|b" */, bucket: String, order: Vec<String>, desc: bool, keys: Vec<String>, window: WindowSpec }`, `GroupRead`, `GroupWait`, `GroupClose` with the same fields as the row forms.
  - `pub enum WindowSpec { Start { pos: u64, len: u64 }, End { len: u64 }, After { library: String, id: String, len: u64 }, Before { library: String, id: String, len: u64 } }`.
- Produces responses:
  - `View { view: u64, version: u64, total: u64, start: u64, rows: Vec<ViewRow> }` where `pub struct ViewRow { pub library: String, pub record: RecordView }`.
  - `ViewChanged { version: u64, total: u64, ops: Option<Vec<ViewOp>> }` — `None` = reset, read the window again; `pub enum ViewOp { Insert { pos: u64, row: Option<ViewRow> }, Remove { pos: u64 }, Update { pos: u64, row: Option<ViewRow> } }` (`row` only when `pos` is inside the window the wait named).
  - `Groups { view: u64, version: u64, total: u64, start: u64, groups: Vec<GroupRow> }`, `GroupsChanged { version, total, ops: Option<Vec<GroupOpView>> }`; `pub struct GroupRow { pub value: String, pub count: u64, pub first: ViewRow }`.
  - Error text for an unknown view: `"no such view"`.
- Client helpers: `pub struct View { client, id, version, total, start, rows }` with `View::open(client, ViewOpen…)`, `read(&mut self, WindowSpec)`, `wait(&mut self, timeout) -> Result<Option<Vec<ViewOp>>, ClientError>` (applies nothing itself; returns ops or `None` on reset after re-reading the window), `close`. Same for `GroupView`.

- [ ] **Step 1: Failing test** `view_requests_round_trip`: msgpack encode/decode of each new request and response equals the original.
- [ ] **Step 2: Run** `cargo test -p libvork view_requests_round_trip` — Expected: FAIL.
- [ ] **Step 3: Implement** the types and helpers.
- [ ] **Step 4: Run** `cargo test -p libvork` — Expected: all pass.
- [ ] **Step 5: Commit** `libvork: view and group view requests (ADR-0041)`.

### Task 6: vorkd serves views

**Files:**
- Create: `crates/vork-storage-node/src/bin/vorkd/views.rs` if vorkd has a module folder, otherwise a `mod views { … }` block next to `handle` in `vorkd.rs`
- Modify: `crates/vork-storage-node/src/bin/vorkd.rs` (request dispatch beside `Request::Changes` at ~3580; read-rights check beside `Request::LiveQuery` at ~3077; remote cap beside ~3225)
- Test: the `#[cfg(test)] mod tests` in `vorkd.rs`

**Interfaces:**
- Consumes: Tasks 1–5.
- Produces:
  - `struct Views { by_id: HashMap<u64, Arc<Mutex<Entry>>>, by_def: HashMap<String /* canonical definition */, u64> }` in `Daemon`; an entry holds `Live` or the group form, its `keys`/`blocks` projection and `last_touch: Instant`.
  - Opening a definition already open (same libraries, terms, order, key, bucket) shares it; `keys` and `blocks` are per request, not part of the definition.
  - `ViewRead`/`ViewWait`: `catch_up` first (under the entry's lock, store work in `spawn_blocking`); `ViewWait` waits on `d.changed` like `Watch` until `catch_up` reports a change past the client's version or the timeout, then answers `since(version)` with rows for positions inside the wait's window.
  - A sweeper (`worker("views sweep", …)`, every 30 s) drops entries untouched for 120 s.
  - Read rights: every library in `libraries` must pass the same check `Query` uses; remote (`--via`) caps `timeout_ms` like `LiveQuery`.

- [ ] **Step 1: Failing tests** (daemon-level, using the existing test daemon helpers in `vorkd.rs` tests; if none exist for request handling, call `handle` with a `Daemon` built over a temp store as the ADR-0040 test did):
  - `view_open_read_and_wait_sees_an_insert`: open `taken desc`, `Start(0,10)`; write a newer record; `ViewWait` from the version returns `Insert{pos:0,row:Some(..)}` and `total` +1.
  - `view_needs_read_on_every_library`: an app scope with read on `a` only; `ViewOpen{libraries:["a","b"]}` → error.
  - `same_definition_shares_one_view`: two opens → same `view` id.
  - `idle_view_is_dropped`: with the sweep's idle limit set to 0 in the test, after a sweep `ViewRead` → `"no such view"`.
  - `group_wait_sees_a_count_change`.
- [ ] **Step 2: Run** `cargo test --release -p vork-storage-node --bin vorkd view` — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --release -p vork-storage-node --bin vorkd` and `cargo test -p vork-store -p libvork` — Expected: all pass.
- [ ] **Step 5: Commit** `vorkd: serves live views and group views`.

### Task 7: CLI and a measurement on real libraries

**Files:**
- Modify: `crates/vork-storage-node/src/bin/vork-storage.rs` (beside `"changes" =>` at ~408), `docs/10-command-line.md`, `docs/07-api.md`
- Create: `crates/libvork/examples/view_timing.rs`

**Interfaces:**
- Consumes: libvork `View`, `GroupView`.
- Produces:
  - `vork-storage view LIB[,LIB] [--where TERM]… --order "K desc" [--keys K,K] [--from N] [--len N] [--follow]` prints the window as `pos id key=value…`; `--follow` prints ops as they come.
  - `vork-storage groups LIB --key K --bucket B [--where …] [--order …]` prints `value count`.
  - `examples/view_timing.rs LIB`: times `ViewOpen` of `mtime desc` window 200 and a `month` group view of `mtime`, twice (cold, then shared).

- [ ] **Step 1: Write the CLI and example** (thin wrappers; no new logic).
- [ ] **Step 2: Run on the PC** `vork-storage view photos --order "mtime desc" --len 5` and `vork-storage groups photos --key mtime --bucket month --len 5` — Expected: five newest records; five months with counts.
- [ ] **Step 3: Run** `cargo run --release -p libvork --example view_timing photos` — Expected: printed times; record them in the commit message and the ADR's status line (the 2 s goal is checked on the Mi Box in part 3).
- [ ] **Step 4: Document** the requests in `docs/07-api.md` and the commands in `docs/10-command-line.md`.
- [ ] **Step 5: Commit** `vork-storage view and groups; API docs for views`.
