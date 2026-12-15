# State on Disk Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** vorkd keeps each library's merge state in the index (one `StampedRecord` per record) instead of in memory, so memory no longer grows with libraries and start loads nothing.

**Architecture:**
- vork-core splits the CRDT into per-record rules (`StampedRecord` apply/join/visible) and a small `Control` part (timeline, rights, metadata).
- vork-store gets a merge engine over two new tables:
  - `STATE` (`ns ‖ generation ‖ id → StampedRecord`);
  - `NS_MERGE` (per library: control, high stamp, applied points, generation).

  It applies commits in bounded batches, each one write transaction that also writes the record view, the attribute index and the change log.
- vorkd walks chains and calls the engine. The in-memory `State`, parking and resume go.

**Tech Stack:** Rust, redb 2.6 (quick repair on), existing vork-core msgpack encodings.

**Spec:** `docs/adr/0042-state-on-disk.md` (Decisions 1–15).

## Global Constraints

- What other nodes read is unchanged: commits, operations, checkpoint encoding, Prolly tree shape, record format. A checkpoint made from `STATE` must have the same root as one made from `State` for the same history.
- Every node computes what it computes today (ADR-0042 §10):
  - misdated commits (before the writer's last applied, or more than `MAX_CLOCK_AHEAD_MS` ahead) cause a rebuild;
  - `accepted()` drops the same commits;
  - control operations apply before data;
  - a control operation older than the highest data stamp means a rebuild.
- A batch ends at **1 000 commits, 20 000 operations, or ~250 ms of work**, whichever comes first (§3, §14).
- `STATE` and `NS_MERGE` live in the same redb database as `RECORDS`, `ATTRS` and the change log. A batch is one transaction over all of them.
- No reader ever sees a half-built library (§11). Rebuilds and the upgrade build a shadow generation and swap it in with one transaction.
- A lazily held library never replays to a whole state and never checkpoints from `STATE` (§6, §12).
- `State` stays for history replay (`rec history`, `--at VERSION`) and `verify_checkpoint`, in memory, on demand (§15).
- Channel namespaces (`ch-…`) are out of scope.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Code, comments and docs are in English.

## Review Focus

1. **A crash between batches** (the process killed mid-import, as Android does). Expected: on restart the library is exactly as of the last whole batch, its applied points match the view, and the rest applies. Tested in Task 3 (`a_batch_left_unfinished_leaves_the_last_one`).
2. **A late revoke on a phone-size library while apps read it.** Expected: apps keep seeing the old records until the rebuilt state is swapped in. Then they get only real differences in the change log, never an empty or partial library. Tested in Task 3 (`a_shadow_is_invisible_until_swapped`) and Task 5.
3. **The upgrade on a node with a checkpoint that won't load** (as eesti-kohad's on the phone). Expected: it builds from the chains if they are whole. Otherwise it keeps the old view and marks the library as needing history, never an empty view. Tested in Task 5.
4. **A lazily held library that gets new leaves after newer commits touched the same record.** Expected: the field-by-field join keeps the newer stamp, whichever arrived first. Tested in Task 1 (`join_keeps_the_newer_stamp_either_way`) and Task 6.
5. **Two writes to one library at once** (the user's own write during a sync batch). Expected: the second waits at most one batch (~250 ms) and both apply. Neither is lost and neither sees the other half-applied. Tested in Task 4 (`own_write_waits_one_batch`).

---

### Task 1: Per-record CRDT rules and `Control` in vork-core

**Files:**
- Create: `crates/vork-core/src/merge.rs` (module `merge`, re-exported in `lib.rs`)
- Modify: `crates/vork-core/src/ops.rs` (`State` uses the new rules; `StampedRecord` gains methods)
- Test: `crates/vork-core/tests/merge.rs`

**Interfaces:**
- Produces:
  - `impl StampedRecord { pub fn apply(&mut self, s: Stamp, op: &Op) -> bool }`: applies one data op of a writer already allowed. It returns whether the record changed. These are the exact rules of today's `State::apply` after its rights check.
  - `impl StampedRecord { pub fn join(&mut self, other: &StampedRecord) }`: per field, blocks, `live` and `deleted`, the newer stamp wins.
  - `impl StampedRecord { pub fn visible(&self, id: RecordId) -> Option<Record> }`: what `State::record` returns for it.
  - `impl StampedRecord { pub fn prunable(&self, reach: &[(WriterKey, u64, u64)]) -> bool }`: the per-record test of `State::prunable`.
  - `pub struct Control` with these items:
    - `pub fn new(creator: &WriterKey, control: Vec<(Stamp, Op)>, high: Option<Stamp>) -> Control`;
    - `pub fn add(&mut self, s: Stamp, op: Op) -> bool` (today's `add_control`);
    - `pub fn allows(&self, s: &Stamp, op: &Op) -> bool` (today's rights and limits check in `apply`);
    - `pub fn note_data(&mut self, s: Stamp)` (raises `high`);
    - `pub fn high(&self) -> Option<Stamp>`;
    - `pub fn control(&self) -> &[(Stamp, Op)]`;
    - `pub fn has_grant(&self, writer: &WriterKey, at: &Stamp) -> bool`;
    - `pub fn merged_meta(&self) -> Merged` (today's `State::merged_meta`);
    - `pub fn encode(&self) -> Vec<u8>` and `pub fn decode(creator: &WriterKey, bytes: &[u8]) -> Result<Control, RecordError>` (control ops and high, in the encoding checkpoints use for them).
  - `pub fn split_commits(commits: &[(WriterKey, &WriterCommit)]) -> (Vec<(Stamp, Op)>, Vec<(Stamp, Op)>)`: control ops and data ops with their stamps, control sorted by stamp.
  - `State` keeps its whole public API, now built on `Control` and a `BTreeMap<RecordId, StampedRecord>`.

- [ ] **Step 1: Write the failing tests** in `crates/vork-core/tests/merge.rs`:
  - `per_record_rules_match_state`: for 200 seeded random histories (3 writers, grants and a revoke, Set/Unset/Blocks/Delete on 20 ids, shuffled), replaying with `Control::allows` + `StampedRecord::apply` gives the same `visible` records as `State::build(...).records()`.
  - `join_keeps_the_newer_stamp_either_way`: `a.join(&b)` equals `b.join(&a)` field by field, for records whose fields were set by different stamps.
  - `control_round_trips`: `Control::decode(&creator, &c.encode())` gives the same `merged_meta()` and `high()`.
- [ ] **Step 2: Run** `cargo test --release -p vork-core --test merge`. Expected: does not compile (`merge` module missing).
- [ ] **Step 3: Implement** `crates/vork-core/src/merge.rs` and move `State`'s rules onto it. `State::apply` becomes `control.allows` + `note_data` + per-record `apply`.
- [ ] **Step 4: Run** `cargo test --release -p vork-core`. Expected: all pass, the existing ops and checkpoint tests included.
- [ ] **Step 5: Commit** `vork-core: the CRDT's rules per record, and its control part on its own (ADR-0042)`.

### Task 2: A Prolly tree built from a stream, and checkpoints from one

**Files:**
- Modify: `crates/vork-core/src/prolly.rs`, `crates/vork-core/src/checkpoint.rs`
- Test: `crates/vork-core/tests/prolly_stream.rs`

**Interfaces:**
- Consumes: `Control` (Task 1).
- Produces:
  - `pub struct Builder<'a, S: Store, const K: usize>` with:
    - `pub fn new(store: &'a mut S, secret: &ConvergenceSecret) -> Self`;
    - `pub fn push(&mut self, key: [u8; K], value: Vec<u8>) -> Result<(), TreeError<S::Error>>` (keys strictly ascending, else `TreeError::Corrupt("unsorted")`);
    - `pub fn finish(self) -> Result<Option<Root>, TreeError<S::Error>>`.

    Leaves are written as their boundary is reached. Only the list of leaf roots is kept (~65 bytes a leaf). `build` becomes a loop over `Builder`.
  - `impl Checkpoint { pub fn save_streamed<S: Store>(store: &mut S, secret: &ConvergenceSecret, control: &Control, frontier: Vec<Frontier>, entries: impl Iterator<Item = (RecordId, StampedRecord)>) -> Result<Checkpoint, TreeError<S::Error>> }`
  - `impl Checkpoint { pub fn for_each_present<S: Store>(&self, store: &S, f: impl FnMut(RecordId, StampedRecord)) -> Result<(), TreeError<S::Error>> }` and `for_each` (the whole tree), streaming instead of `read_all` into a `Vec`.

- [ ] **Step 1: Write the failing tests:**
  - `streamed_tree_has_the_same_root`: for 0, 1, 1 000 and 50 000 entries, `Builder` pushes give the root `build` gives.
  - `streamed_checkpoint_matches_one_from_state`: `save_streamed` from a `State`'s `stamped()` gives the same `Checkpoint::encode()` as `Checkpoint::save` from that `State`.
  - `unsorted_push_is_refused`.
- [ ] **Step 2: Run** `cargo test --release -p vork-core --test prolly_stream`. Expected: does not compile.
- [ ] **Step 3: Implement** `Builder`, `save_streamed`, `for_each` and `for_each_present`.
- [ ] **Step 4: Run** `cargo test --release -p vork-core`. Expected: all pass.
- [ ] **Step 5: Commit** `vork-core: Prolly trees and checkpoints built from a stream (ADR-0042)`.

### Task 3: The merge engine in vork-store

**Files:**
- Create: `crates/vork-store/src/merge.rs` (tables `STATE`, `NS_MERGE`; the engine)
- Modify: `crates/vork-store/src/db.rs` (view writes shared with the engine; drop stray shadows at open), `crates/vork-store/src/lib.rs`
- Test: `crates/vork-store/tests/merge.rs`

**Interfaces:**
- Consumes:
  - from Task 1: `Control`, `StampedRecord::{apply, join, visible}` and `split_commits`;
  - from vork-store: `changes::log_change`, `changes::log_fresh` and the view's `index_keys`.
- Produces, on `SlabStore`:
  - `pub fn merge_meta(&self, ns: &str) -> Result<Option<MergeMeta>, StoreError>`, where `pub struct MergeMeta { pub control: Vec<u8>, pub applied: BTreeMap<WriterKey, (u64, u64, Cid)>, pub generation: u32, pub building: Option<u32>, pub needs_history: bool }`.
  - `pub fn apply_batch(&self, ns: &str, creator: &WriterKey, control: &mut Control, commits: &[(WriterKey, Arc<WriterCommit>, Cid)]) -> Result<BatchOutcome, StoreError>`:
    - one transaction;
    - control first, data after;
    - for each touched id: read `STATE`, apply, write `STATE`, write the visible record into `RECORDS`/`ATTRS` (removed when not visible);
    - log the changed ids;
    - write `NS_MERGE` with the new applied points and `control.encode()`.

    `pub enum BatchOutcome { Applied { changed: usize, count: u64 }, NeedsRebuild, Damaged { id: RecordId } }`. `NeedsRebuild` (a control op older than `control.high()`) changes nothing. `Damaged` (a `STATE` entry that won't decode) changes nothing either; the caller repairs the library.
  - `pub fn begin_shadow(&self, ns: &str) -> Result<u32, StoreError>`, `pub fn apply_shadow_batch(&self, ns: &str, generation: u32, control: &mut Control, commits: &[…]) -> Result<(), StoreError>` (writes `STATE` of that generation only, no view, no log), `pub fn join_into_shadow(&self, ns: &str, generation: u32, entries: impl Iterator<Item = (RecordId, StampedRecord)>) -> Result<(), StoreError>`.
  - `pub fn swap_in(&self, ns: &str, generation: u32, control: &Control, applied: BTreeMap<WriterKey, (u64, u64, Cid)>) -> Result<(), StoreError>`: one transaction. It makes `generation` current. The old generation is deleted afterwards in batches.
  - `pub fn reconcile_view(&self, ns: &str, max: usize) -> Result<usize, StoreError>`: compares `STATE` (current) with `RECORDS` by id and writes up to `max` differing records per call, logging them. Returns how many it wrote. 0 means done.
  - `pub fn join_state(&self, ns: &str, entries: impl Iterator<Item = (RecordId, StampedRecord)>) -> Result<u64, StoreError>`: joins into the current generation and updates the view and the log (lazy leaves).
  - `pub fn for_each_state(&self, ns: &str, f: impl FnMut(RecordId, StampedRecord) -> bool) -> Result<(), StoreError>`: current generation, id order, one read transaction.
  - `pub fn prune_state(&self, ns: &str, reach: &[(WriterKey, u64, u64)]) -> Result<usize, StoreError>`.
  - `pub fn set_needs_history(&self, ns: &str, v: bool) -> Result<(), StoreError>`.
  - Constants: `pub const BATCH_COMMITS: usize = 1_000; pub const BATCH_OPS: usize = 20_000; pub const BATCH_TIME: Duration = Duration::from_millis(250);` (the caller cuts batches; `apply_batch` checks `BATCH_TIME` between commits and returns early with the commits it applied counted in `applied`).
  - `SlabStore::open` deletes `STATE` entries of a `building` generation and clears `building` (a crash mid-build).

- [ ] **Step 1: Write the failing tests** in `crates/vork-store/tests/merge.rs`, all on a real `SlabStore` in a temp dir:
  - `batches_give_what_state_gives`: a seeded history of 5 000 commits applied in batches of `BATCH_COMMITS` gives `records(ns)` equal to `State::build(...).records()`.
  - `a_batch_left_unfinished_leaves_the_last_one`: after `apply_batch` of batch 1, drop the store without applying batch 2. On reopen, `merge_meta(ns).applied` is batch 1's and `records(ns)` is batch 1's state.
  - `late_control_asks_for_a_rebuild_and_changes_nothing`: `NeedsRebuild`, and `records(ns)` and `change_count(ns)` are unchanged.
  - `a_shadow_is_invisible_until_swapped`: during `apply_shadow_batch`, `records(ns)` stays the old. After `swap_in` and `reconcile_view` until it returns 0, it equals the shadow's state, and the change log lists only the ids that differed.
  - `a_stray_shadow_is_dropped_at_open`.
  - `a_damaged_entry_is_reported_not_applied`: overwrite one `STATE` entry with junk bytes. A batch touching that id returns `Damaged { id }`, and `records(ns)` and `change_count(ns)` are unchanged.
  - `joined_leaves_update_the_view`: `join_state` of an entry with a newer field changes the record and logs it; an older one changes nothing.
  - `memory_stays_bounded` (`#[ignore]`, run by hand in Task 7): 300 000 ops applied; peak resident memory under 300 MB where `/proc` tells it.
- [ ] **Step 2: Run** `cargo test --release -p vork-store --test merge`. Expected: does not compile.
- [ ] **Step 3: Implement** `crates/vork-store/src/merge.rs`. Encode keys as `ns_prefix(ns) ‖ generation (u32 BE) ‖ id`. A batch keeps the records it touched in a `BTreeMap` until commit.
- [ ] **Step 4: Run** `cargo test --release -p vork-store`. Expected: all pass.
- [ ] **Step 5: Commit** `vork-store: a library's merge state on disk, applied in batches with its view (ADR-0042)`.

### Task 4: vorkd merges through the engine

**Files:**
- Modify: `crates/vork-storage-node/src/bin/vorkd.rs`: `NsCache`, `materialize`, `apply_view`, `resume`, `park_idle`, `park`, `park_for_room`, `ns_view_made`, the callers that set `e.state = None`.
- Modify: `crates/vork-storage-node/src/bin/vorkd/startup.rs` (remove `view_stays`, `check_after_catching_up`, `memory_short`, `memory_now` and their tests; keep `OneAtATime`, `lazy_checkpoints`).
- Test: `crates/vork-storage-node/src/bin/vorkd/startup.rs` (`own_write_waits_one_batch`, below)

**Interfaces:**
- Consumes: Task 3's `SlabStore` API; `Control` (Task 1).
- Produces:
  - `NsCache` holds `control: Option<Control>` (loaded from `merge_meta` on first use), `applied`, `floors`, `gaps`, `fetch_whole`, `changed_at`, `since_checkpoint`, `ops_since_checkpoint`, `checkpoint_unusable`. It no longer holds `state`, `chains` operations, `view_built`, `check_view`, `parked` or `unparked`.
  - `fn materialize(d: &Daemon, ns: &str) -> Result<Merged, String>` keeps its signature. It:
    - walks commits after `applied` (as `walk_ops_chain` does);
    - cuts them into batches (`BATCH_COMMITS` / `BATCH_OPS`);
    - calls `apply_batch` for each, flagging misdated commits for a rebuild exactly as today;
    - answers `control.merged_meta()`.

    A walk keeps a batch's commits in memory, not the chain.
  - `fn library_deleted_word(d: &Daemon, ns: &str, ids: &[RecordId]) -> Result<bool, String>`: replaces the `says_deleted` closure. It reads the `type` field's stamp from `STATE` and checks it with `Control::has_grant`.
  - `park_idle`, `park`, `park_for_room`, `resume`, `PARK_AFTER` and the `parked` path in `materialize` are removed.

- [ ] **Step 1: Write the failing test** `own_write_waits_one_batch` in `startup.rs`. Two threads call `SlabStore::apply_batch` on one library: one with a batch of `BATCH_COMMITS` commits, the other with one commit. Both apply, and the second returns within `BATCH_TIME` plus 1 s after the first started.
- [ ] **Step 2: Run** `cargo test --release -p vork-storage-node --bin vorkd startup`. Expected: FAIL (the time limit isn't honoured yet, or the test doesn't compile against Task 3's API if a name differs: fix the test to Task 3's names).
- [ ] **Step 3: Implement** the vorkd changes above, deleting the in-memory state paths.
- [ ] **Step 4: Run** `cargo test --release --lib --bins --tests` (vork-storage workspace). Expected: all pass. `grep -n "\.state = None\|park_for_room\|fn resume" crates/vork-storage-node/src/bin/vorkd.rs` returns nothing.
- [ ] **Step 5: Commit** `vorkd: libraries merge on disk; their state is no longer held in memory (ADR-0042)`.

### Task 5: Rebuilds and the upgrade through a shadow generation

**Files:**
- Modify: `crates/vork-storage-node/src/bin/vorkd.rs` (`materialize`'s rebuild path, `sync_ns`, `verify_checkpoint`, `restore_own`, start-up)
- Test: `crates/vork-store/tests/merge.rs` (engine-level cases below)

**Interfaces:**
- Consumes: `begin_shadow`, `apply_shadow_batch`, `join_into_shadow`, `swap_in`, `reconcile_view`, `set_needs_history` (Task 3); `Checkpoint::for_each` (Task 2).
- Produces:
  - `fn rebuild(d: &Daemon, ns: &str, from_checkpoint: bool) -> Result<(), String>` in vorkd:
    - `begin_shadow`;
    - if `from_checkpoint`, stream the local checkpoint's entries with `join_into_shadow`;
    - then stream every chain's commits from the floor (or from the start), in batches, via `apply_shadow_batch` with control first;
    - `swap_in`;
    - `reconcile_view` in steps of 1 000 until 0, showing progress `"Rebuilding its records"`.

    It never runs for a lazily held library: there it sets nothing and leaves `advance_lazy` to bring a newer checkpoint (§12).
  - Where a rebuild needs history before the checkpoint that isn't held, `set_needs_history(ns, true)` and the view stays. Sync clears it after fetching the history and calls `rebuild(d, ns, false)`.
  - Repair:
    - `BatchOutcome::Damaged` makes vorkd log `"<ns>: damaged state at <id>, rebuilding"` and call `rebuild(d, ns, false)` (or `true` when the chains aren't whole).
    - A new request `Request::LibraryRepair { ns }` (libvork) and the CLI `vork-storage library repair LIB` do the same on demand, answering when the swap is done.
  - The upgrade: at start, a library with no `merge_meta` gets `rebuild(d, ns, true)` (or `false` with no usable checkpoint). This happens before its first sync round and one library at a time (the `merging` turns). Apps meanwhile read the old view.

- [ ] **Step 1: Write the failing tests** (vork-store, engine level):
  - `upgrade_builds_from_a_checkpoint_and_commits`: a store with only `RECORDS` (as today) plus a checkpoint plus 50 commits since; after a shadow build from both and a swap, `records(ns)` equals `State` of the full history. The change log lists only the 50 commits' ids.
  - `rebuild_with_missing_history_keeps_the_view`: `set_needs_history(true)` leaves `records(ns)` and `generation` untouched.
  - `repair_rebuilds_a_damaged_library` (vork-store): after junk in one `STATE` entry, a shadow build from the chains plus a swap gives `records(ns)` equal to `State` of the history, and the junk entry is gone.
- [ ] **Step 2: Run** `cargo test --release -p vork-store --test merge upgrade rebuild repair`. Expected: FAIL.
- [ ] **Step 3: Implement** `rebuild`, the start-up upgrade, and switch `sync_ns`, `verify_checkpoint` and `restore_own` from `e.state = None` to `rebuild`.
- [ ] **Step 4: Run** `cargo test --release --lib --bins --tests`. Expected: all pass.
- [ ] **Step 5: Commit** `vorkd: rebuilds and the upgrade build a shadow and swap it in (ADR-0042)`.

### Task 6: Checkpoints and lazy leaves from and into `STATE`

**Files:**
- Modify: `crates/vork-storage-node/src/bin/vorkd.rs` (`save_checkpoint`, `install_checkpoint`, `fetch_paths`, `fill_lazy`, `advance_lazy`, `hold_records_if_small`)
- Test: `crates/vork-store/tests/merge.rs`

**Interfaces:**
- Consumes: `for_each_state`, `prune_state`, `join_state`, `join_into_shadow`, `swap_in` (Task 3); `Checkpoint::save_streamed`, `for_each`, `for_each_present` (Task 2).
- Produces:
  - `save_checkpoint` streams `for_each_state` into `Checkpoint::save_streamed` after `prune_state` with the frontier's reach. Only a whole library (not lazy) does this, as today.
  - `install_checkpoint` (non-lazy) builds a shadow from the checkpoint and swaps it in. For a lazy library it joins `for_each_present` into `STATE` with `join_state`.
  - A check against other nodes, in `startup.rs`: `pub fn checkpoints_disagree(own: &Checkpoint, theirs: &Checkpoint) -> bool`. It is true when both have the same frontier and different roots. When vorkd fetches a peer's checkpoint (`install_checkpoint`, `advance_lazy`) and it disagrees with the node's own checkpoint at that frontier, vorkd:
    - logs `"<ns>: checkpoint differs from <peer>, rebuilding"`;
    - rebuilds once from the chains;
    - and, if its new checkpoint still differs, logs `"<ns>: still differs from <peer> after a rebuild"` and does not rebuild again for that peer and frontier (kept in memory, so a restart may check once more).
  - `fetch_paths`, `fill_lazy` and `advance_lazy` join the newly present leaves with `join_state` instead of dropping the state.

- [ ] **Step 1: Write the failing tests:**
  - `checkpoint_from_state_matches_the_old_one`: for a history applied with `apply_batch`, `for_each_state` into `save_streamed` gives the same encoded checkpoint as `Checkpoint::save(State::build(...))` after the same pruning.
  - `late_leaves_join_without_losing_newer_fields`: a record changed by a commit, then its older leaf joined, keeps the commit's fields.
  - In `startup.rs`: `checkpoints_disagree` is true for the same frontier with different roots, and false for the same root or for different frontiers.
- [ ] **Step 2: Run** `cargo test --release -p vork-store --test merge checkpoint late_leaves`. Expected: FAIL.
- [ ] **Step 3: Implement** the vorkd changes above.
- [ ] **Step 4: Run** `cargo test --release --lib --bins --tests`. Expected: all pass.
- [ ] **Step 5: Commit** `vorkd: checkpoints made from, and leaves joined into, the state on disk (ADR-0042)`.

### Task 7: Measure, record, and leave deployment to the user

**Files:**
- Modify: `docs/adr/0042-state-on-disk.md` (Status with measurements), `CHANGELOG` if present

- [ ] **Step 1:** Run `memory_stays_bounded` by hand on Linux (Docker `rust:1-bookworm`): `cargo test --release -p vork-store --test merge memory_stays_bounded -- --ignored`. Expected: PASS, with the peak printed.
- [ ] **Step 2:** Build the Android storage APK as a debuggable release, built the same way as the 2026-12-15 test builds (a temporary `isDebuggable = true // TEMP-DIAG` line that is reverted after the build). Install it on the phone (`adb -s fa14528f`) and sample vorkd's `VmRSS` every 3 s for 5 minutes from a cold start.

   Expected:
   - the upgrade completes and shows progress;
   - peak RSS under 600 MB;
   - after the upgrade, RSS under 300 MB with no reloads in the log.

   Record the upgrade time per library from the log.
- [ ] **Step 3:** Write the figures into ADR-0042's Status (proposed → accepted only when the user says so).
- [ ] **Step 4: Commit** `ADR-0042: measured on the phone`.
- [ ] **Step 5:** Stop. Deploying to the PC, TrueNAS, cafa and RTR-2, and the phone's release build, are production changes: ask the user first.
