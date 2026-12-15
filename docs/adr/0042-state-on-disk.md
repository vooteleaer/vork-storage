# ADR-0042: A library's merge state lives on disk, not in memory

- **Status:** proposed, 2026-12-15.
- **Measured 2026-12-15** (phone M2101K6G, 7 libraries incl. photos 23 170 records, eesti-aadressid, eesti-kaart, music; previously killed by Android at >3.5 GB):
  - one-time upgrade from a cold start: every library built its state, the longest eesti-aadressid in 117 s, eesti-kaart 65 s, music 58 s, photos 16 s; peak RSS 415 MB, no kill;
  - warm restart after the upgrade: no rebuilds, RSS 96–250 MB, peak 399 MB (target was under 300 MB for the peak: not met; the peaks come during sync rounds, not at start);
  - CPU still comes in bursts of 100–250 % every ~30 s while photos takes in new commits and leases are stamped; a separate follow-up;
  - Linux test `memory_stays_bounded` passes.
- **Date:** 2026-12-15
- **Irreversible:** no. The tables are the node's own index. What other nodes read is unchanged: commits, operations, checkpoints, and the record format.

## Context
vorkd merges a library's writer chains into a CRDT state (`vork_core::ops::State`). For every record it holds:
- each field's value with its stamp;
- the blocks;
- the `live` and `deleted` stamps.

It holds this for every library, in memory, from the first merge until the library is parked (10 min idle).

The record view in the index (`RECORDS` and `ATTRS`) is a second copy, written from the state. On restart it is checked against the checkpoint and rewritten when they differ.

Measured on the user's phone (M2101K6G, 5.5 GB) on 2026-12-15:

| Library | Records | State in memory |
|---|---|---|
| photos | 23 000 | ~450 MB (~20 KB a record, since derived keys added dozens of fields) |
| eesti-kaart | 95 000 | ~350 MB |
| music | 17 000 | ~200 MB |
| eesti-aadressid (old checkpoint) | 22 500 | ~1.3 GB of chains: 311 000 operations, replayed |

On start the node loaded them all. It passed 3.5 GB within a minute and Android killed it, on every start, all day. That cost the battery too, and the network node went down with it.

Two stopgaps were made the same day (branch `memory-at-start`):
- turns per library;
- an unusable lazy checkpoint is replaced;
- the view is checked after catching up;
- libraries are parked when the process holds over a quarter of the device's memory.

With them the phone runs at 0.5–1.5 GB. But a parked library that changes is loaded again, 10–15 s of CPU each time. Memory still grows with the libraries, and a friend's 500 000-record library (ADR-0041's goal) could not be merged on a phone at all.

## Decision
**The merge state is a table in the index, one entry per record, and it is the only copy.** The record view and its attribute index are written from it in the same transaction. Memory no longer depends on a library's size.

1. **Table `STATE`: `ns ‖ record id → StampedRecord`.**
   - `StampedRecord` is the existing per-record CRDT state: field stamps and values, blocks, `live` and `deleted`. It is encoded as checkpoints already encode it.
   - Tombstones are entries too, until they are pruned.
2. **Table `NS_MERGE`: per library, the small part.**
   - The control timeline (every control operation by stamp).
   - The highest data stamp.
   - Each writer's applied point: sequence, time, commit.
   - These are loaded into memory: rights, identities, nodes, rekeys and `merged_meta()` come from them. They are kilobytes, not records.
3. **Applying commits is one write transaction per batch.** For each record an operation touches:
   - read its `StampedRecord` (a batch keeps the ones it touched in memory);
   - apply the operation by the same rules as `State::apply` (the rules move to code shared by both, so the CRDT is defined once);
   - write the entry back;
   - write the visible record into `RECORDS` and `ATTRS`;
   - log the ids in the change log (ADR-0040).

   The writers' applied points go into `NS_MERGE` in the same transaction. A crash leaves the library as of the last whole batch.

   A batch is at most **1 000 commits or 20 000 operations**, whichever comes first, so an import of 300 000 operations never sits in memory at once.
4. **Restart loads nothing but `NS_MERGE`.** There is no resume from a checkpoint and no comparing of counts: the view is the state's.
5. **A control operation older than applied data** (a late revoke) rebuilds the library from its chains, as today. The rebuild:
   - builds a new `STATE` from every chain's commits, streamed from the store a batch at a time;
   - applies control first, as `State::build` does;
   - swaps the new `STATE` in when it is whole, then brings the view in line (see 11).
6. **Checkpoints are made from `STATE`,** read in id order and streamed into the Prolly tree builder. Joining from a checkpoint streams its leaves into `STATE`. A lazily held library holds only the entries of the leaves it fetched, as now. It never checkpoints from them.
7. **Pruning tombstones** walks the library's `STATE` at checkpoint time, as `State::prunable` does on the whole state now.
   - Each writer's reach is its applied point's seq with its `last_time` (its last accepted commit's time, from `MergeMeta.accepted`), not the frontier commit's own time (ADR-0018 addendum 2026-12-15).
8. **Upgrading:** the first start of the new vorkd builds `STATE` for each library once, before serving it.
   - It starts from the local checkpoint, streamed, plus the commits since. With no usable checkpoint, it starts from the chains.
   - Batches as in 3.
   - It shows the index progress that apps already display.
9. **What goes:**
   - `NsCache.state`;
   - parking (`park_idle`, `park_for_room`, `parked`, `unparked`);
   - `resume`, and `view_built` / `check_view`;
   - the `chains` cache's operations.

   The memory budget of the stopgap goes with them. `State` itself stays for history replay (`rec history`, `--at VERSION`), which builds versions in memory on demand.

## Details settled before planning (Claude's calls, 2026-12-15, for the user to check)
These came up in a builder's read of this document.

10. **No change to what any node computes.** The rules that every node must agree on, so that checkpoints match, are kept exactly. These rules include:
    - misdated commits (before the writer's last, or more than a day ahead) still cause a rebuild, as now;
    - `accepted()` drops the same commits;
    - control comes before data.

    The quirk where a commit dated too far ahead is never applied stays too. Fixing it is a separate decision.
11. **No half-built library is ever visible.**
    - A rebuild (5) and the upgrade (8) build the new `STATE` under a shadow key (`ns ‖ generation`). When the shadow is whole, one transaction swaps it in.
    - The view is then reconciled against it in batches, writing only the records that differ. Readers see the old view until then, and the change log lists only real differences.
    - A crash mid-build leaves the old generation in use and the shadow is dropped at start.
    - Cost: the library's `STATE` twice on disk while it builds. That is the stamped records only, not the view: ~140 MB for photos.
12. **Where a rebuild can't replay everything, it doesn't.**
    - A node that lacks the history before its checkpoint keeps `STATE` as it is. It marks the library `needs history` in `NS_MERGE` and rebuilds once sync has fetched it, as `needs_history` does now.
    - A lazily held library never replays to a whole state. On a late control operation it waits for a grant holder's newer checkpoint (`advance_lazy`), and the view keeps what it has meanwhile.
    - **Exception (Claude, 2026-12-15):** a lazily held library with no usable checkpoint has nothing newer to wait for. It replays its chains once, streamed in batches like any rebuild, and its meta then records that it did (`replayed`), so it doesn't replay again.
    - While a rebuild waits for the history, the state built from what's here (or the checkpoint alone) is swapped in with the view left as it is: a view never loses records that only the missing history would explain. The rebuild after the history arrives brings the view in line once.
13. **A fetched leaf or a newer checkpoint is merged into a lazy library's `STATE` entry by entry, field by field, by stamp.** This is the CRDT join of two `StampedRecord`s and moves into the shared rules beside `apply`. Tombstones the checkpoint pruned may remain in a lazy library's `STATE`. They are invisible and cost a little disk.
    - **Only where a join is the same state (Claude, 2026-12-15).** A newer checkpoint joins a lazy library's state only when two things hold:
      - the library has applied every writer's commits up to the checkpoint's frontier, since a commit in between may have deleted a record whose tombstone the checkpoint pruned, and its leaves can't say so;
      - the control operations each side lacks are no older than the other side's data.

      Otherwise (behind the frontier, a late revoke, or a library waiting for a newer checkpoint), the newer checkpoint's leaves held here become the state alone, built aside and swapped in. The view then changes in two ways:
      - The records in those leaves are brought in line with them.
      - A record whose ID falls between a held leaf's first and last ID but which the leaf lacks leaves the view.

      What stays as it was is the view of records outside every held leaf's span. That includes a record deleted and pruned whose ID falls between two leaves. It goes once a commit touches it, or once its leaf is fetched: a fetched leaf's span is dropped the same way. Until then the view may show a record the checkpoint no longer has.
    - Records leave a held leaf's span only after a catch-up that applied every commit held: no rebuild asked for, none held back, not waiting for a newer checkpoint or the history. Until then a commit not yet applied may be what explains a record (§12), so the spans are kept and dropped after the next clean merge. The kept spans are in memory only: after a restart, records they covered stay in the view until a commit touches them, their leaf is fetched again, or the next newer checkpoint is taken.
    - A join lets the library's turn go between batches. If, meanwhile, a merge swaps another state in (a repair), a rebuild starts, or the library starts waiting for a newer checkpoint, the join stops and the library starts from the checkpoint instead.
      - If a rebuild is still under way, that start is refused and a rebuild is asked for after it. For a lazily held library that leads to waiting for a newer checkpoint, so the checkpoint is fetched and taken again.
      - Once the join has set its merge point, the new checkpoint is the library's, so a later repair starts from it.
      - A checkpoint becomes the library's only after its file's chunks are pinned and served, so the library's checkpoint is never one that may be evicted. A lazily held library without its checkpoint would replay its chains.
    - A fetched leaf joins only the records below the nodes that were missing on its path, not every leaf held again.
14. **`STATE` and `NS_MERGE` are in the same redb database as the view and the change log,** so one transaction covers them. A batch is also bounded in time: it commits after ~250 ms of work, whatever its size, so chunk writes during sync and the user's own writes wait at most that long.
    - **An own write merges only its own commits** (one batch). It takes in every fetched commit's control operations first, so a grant, revoke or rekey just fetched counts for it. What a sync fetched is the sync's merge to apply. A sync's catch-up lets the library's turn go before each batch, so an own write that comes meanwhile waits for one batch.
    - **A rebuild an own write would need** (a misdated commit or a late control operation, just fetched) is left to the next full merge, when the write can't depend on it: its own commits are dated right, nothing fetched revokes this node or rekeys the library, and the control held still lets it write. Otherwise the write rebuilds before publishing, as before.
    - **Exception, measured (Claude, 2026-12-15):** a write's control scan reads each fetched commit's operations file once. A merge's walk (the sync's catch-up included) counts as that read, and the place reached is kept in memory. So the first own write after a large fetch that no merge has walked yet, or the first after a restart, reads every new commit once in its turn. On the PC (release build), with 5,000 one-operation commits of another writer fetched and not merged: the first own write waited 340 ms, the next two 103 ms and 102 ms (`control_scan_waits`, an ignored test run by hand). Larger operations files make that first scan proportionally longer. The write is still applied; only its wait is longer than one batch.
    - **Exception, the upgrade (Claude, 2026-12-15):** the one-time upgrade of a library with no merge meta yet (8) doesn't let the turn go. A write that came in meanwhile would find no state in use to merge onto. So an own write to a library being upgraded waits for the whole upgrade, once per library. Every later rebuild lets the turn go: while it walks the chains, joins a checkpoint's records, loads and applies its batches (each stopped at ~250 ms), and reconciles the view. An own write that a rebuild under way can't leave for later (a revoke of this node, a rekey, its own misdated commit) gives the turn back and waits for that rebuild to finish, then merges again before it publishes.
15. **History replay (`rec history`, `--at VERSION`) is left as it is,** in memory and on demand. Making it bounded (one record's history from its operations) is later work. Channel namespaces (`ch-…`) are out of scope: their view is written from snapshots, not from a merge.

## Repair (the user, 2026-12-15)

The chains are the journal and `STATE` is derived from them, so repair is a rebuild (Decision 11's shadow and swap). It is started in three ways:

- **A `STATE` entry that won't decode.** The batch changes nothing, and vorkd rebuilds the library.
- **A peer's checkpoint that disagrees.** When a checkpoint fetched from a peer has the same frontier as the node's own checkpoint and a different root, one of them is wrong. vorkd rebuilds once from the chains. If its checkpoint still differs, it logs the difference and does not try again for that peer and frontier.
  - The peer's checkpoint is not taken.
  - **A lazily held library only refuses it (the coordinator, 2026-12-15).** It logs "checkpoint differs from <peer>", once per peer and frontier, and neither rebuilds nor waits. Its own checkpoint is a grant holder's, and a rebuild would only make it wait for a newer one, its merges stopped meanwhile.
  - For any other library, the rebuild goes through the rebuilds asked for (so one under way doesn't lose it), and the next merge makes a checkpoint of its own at once, so the next fetch of the peer's compares against it. What was tried is kept in memory only: a restart may check once more.
- **By hand:** `vork-storage library repair LIB`.

A repair starts from the local checkpoint and the commits since when the checkpoint loads and those commits go on from it (none misdated, no control operation older than its data), so the history before it needn't be fetched; otherwise from the chains. A lazily held library repaired from its checkpoint keeps its view and, if what came since needs the whole chains, waits for a newer checkpoint (§12). The answer to `library repair` comes once the new state is swapped in.

The index file itself is protected by redb's checksums and quick repair.

## Consequences
- Memory is bounded by a batch, not by libraries. Start is instant. A change to one record costs reading and writing that record, not loading the library.
- More disk: field stamps are stored (~60 bytes a field). For photos (23 000 records with ~100 fields) that is ~140 MB, against a 3.2 GB index on the phone.
- Writes are slower per operation than in memory: a read-modify-write in redb instead of a map insert. Imports are batched, so the cost is per batch; to be measured on the phone.
- The view and the state cannot disagree, so the rewrites and count checks of 2026-12-15 disappear.
- One-time rebuild on upgrade: minutes on a NAS with large libraries.

## Approaches considered
1. **State replaces the view (chosen, the user, 2026-12-15).** One source of truth. The view is derived in the same transaction. Costs an index rebuild on upgrade.
2. **State in its own table beside the view.** A smaller change, but two copies on disk, and the same kind of drift between them that caused the rewrites.
3. **Keep the state in memory, park harder** (the stopgap). It bounds memory only by reloading libraries over and over, which is the CPU and battery cost seen on the phone.
