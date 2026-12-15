//! A library's merge state on disk, applied in batches with its view (ADR-0042).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use vork_core::{
    merge::Control,
    ops::{Op, Right, State, StampedRecord, WriterCommit, WriterKey},
    record::{Record, RecordId, Value},
    Cid, FileRef, Seed,
};
use vork_store::{BatchOutcome, SlabStore, BATCH_COMMITS, BATCH_OPS};

const CREATOR: WriterKey = [1; 32];
const WRITER: WriterKey = [2; 32];
const STRANGER: WriterKey = [3; 32];
const T0: u64 = 1_700_000_000_000;

type Commit = (WriterKey, Arc<WriterCommit>, Cid);

fn store(dir: &std::path::Path) -> SlabStore {
    let mut st = SlabStore::open(dir).unwrap();
    st.set_sync(false);
    st
}

/// A small deterministic generator (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn id(n: u64) -> RecordId {
    let mut id = [0u8; 16];
    id[8..].copy_from_slice(&n.to_be_bytes());
    id
}

/// A seeded history: the creator grants `WRITER`, later revokes and grants
/// again; `STRANGER` is never granted. Times rise from commit to commit.
fn history(seed: u64, commits: usize, records: u64, ops_per_commit: u64, t0: u64) -> Vec<Commit> {
    let mut rng = Rng(seed);
    let mut seqs: BTreeMap<WriterKey, u64> = BTreeMap::new();
    let mut out = Vec::new();
    for i in 0..commits {
        let time = t0 + i as u64 * 10;
        let (w, ops) = if i == 0 {
            (CREATOR, vec![Op::Grant(WRITER, vec![Right::Write])])
        } else if i == commits / 3 {
            (CREATOR, vec![Op::Revoke(WRITER)])
        } else if i == commits / 2 {
            (CREATOR, vec![Op::Grant(WRITER, vec![Right::Write]), Op::Identity([7; 64])])
        } else {
            let w = [CREATOR, WRITER, WRITER, STRANGER][rng.below(4) as usize];
            let n = 1 + rng.below(ops_per_commit);
            let ops = (0..n)
                .map(|_| {
                    let r = id(rng.below(records));
                    let key = ["a", "b", "c", "tags"][rng.below(4) as usize].to_string();
                    match rng.below(10) {
                        0 => Op::Delete(r),
                        1 => Op::Unset(r, key),
                        2 => Op::Blocks(r, vec![FileRef { root: Cid::of(&rng.next().to_le_bytes()), seed: Seed([5; 32]), size: rng.below(1000) }]),
                        3 => Op::Set(r, key, Value::List(vec![Value::Str("x".into()), Value::Int(rng.below(5) as i64)])),
                        4 => Op::Set(r, key, Value::Str(format!("s{}", rng.below(50)))),
                        _ => Op::Set(r, key, Value::Int(rng.below(100) as i64)),
                    }
                })
                .collect();
            (w, ops)
        };
        let seq = seqs.entry(w).or_insert(0);
        *seq += 1;
        let c = WriterCommit { seq: *seq, time_ms: time, ops };
        let cid = Cid::of(&[&w[..], &seq.to_be_bytes(), &time.to_be_bytes()].concat());
        out.push((w, Arc::new(c), cid));
    }
    out
}

fn chains(commits: &[Commit]) -> BTreeMap<WriterKey, Vec<WriterCommit>> {
    let mut m: BTreeMap<WriterKey, Vec<WriterCommit>> = BTreeMap::new();
    for (w, c, _) in commits {
        m.entry(*w).or_default().push((**c).clone());
    }
    m
}

fn built(commits: &[Commit]) -> Vec<Record> {
    let now = commits.iter().map(|(_, c, _)| c.time_ms).max().unwrap_or(T0) + 1;
    State::build(&CREATOR, &chains(commits), now).records()
}

fn applied_points(commits: &[Commit]) -> BTreeMap<WriterKey, (u64, u64, Cid)> {
    commits.iter().map(|(w, c, cid)| (*w, (c.seq, c.time_ms, *cid))).collect()
}

/// Applies `commits` in batches of `BATCH_COMMITS`, each continued until whole.
fn apply_all(st: &SlabStore, ns: &str, control: &mut Control, commits: &[Commit]) {
    for chunk in commits.chunks(BATCH_COMMITS) {
        let mut rest = chunk;
        while !rest.is_empty() {
            match st.apply_batch(ns, &CREATOR, control, rest).unwrap() {
                BatchOutcome::Applied { applied, .. } => {
                    assert!(applied > 0, "a batch applies at least one commit");
                    rest = &rest[applied..];
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}

fn new_control() -> Control {
    Control::new(&CREATOR, Vec::new(), None)
}

#[test]
fn batches_give_what_state_gives() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let commits = history(1, 5_000, 300, 6, T0);
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &commits);
    let want = built(&commits);
    assert!(want.len() > 50, "the history leaves records: {}", want.len());
    assert_eq!(st.records("lib").unwrap(), want);
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert_eq!(meta.applied, applied_points(&commits));
    assert_eq!(meta.control, control.encode());
    assert_eq!(meta.building, None);
    assert!(!meta.needs_history);
    // The state walked in id order gives the same records.
    let mut from_state = Vec::new();
    st.for_each_state("lib", |id, r| {
        from_state.extend(r.visible(id));
        true
    })
    .unwrap();
    assert_eq!(from_state, want);
}

#[test]
fn a_batch_left_unfinished_leaves_the_last_one() {
    let dir = tempfile::tempdir().unwrap();
    let commits = history(2, 2 * BATCH_COMMITS, 200, 4, T0);
    let (first, _second) = commits.split_at(BATCH_COMMITS);
    {
        let st = store(dir.path());
        let mut control = new_control();
        apply_all(&st, "lib", &mut control, first);
        // Batch 2 never comes: the store is dropped here.
    }
    let st = store(dir.path());
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert_eq!(meta.applied, applied_points(first));
    assert_eq!(st.records("lib").unwrap(), built(first));
}

#[test]
fn late_control_asks_for_a_rebuild_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let commits = history(3, 200, 50, 4, T0);
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &commits);
    let (records, count, meta) = (st.records("lib").unwrap(), st.change_count("lib").unwrap(), st.merge_meta("lib").unwrap());
    let before = control.encode();
    // A revoke stamped before data already applied, with data after it.
    let late = WriterCommit { seq: 100, time_ms: T0 + 5, ops: vec![Op::Revoke(WRITER), Op::Set(id(1), "a".into(), Value::Int(1))] };
    let late = (CREATOR, Arc::new(late), Cid::of(b"late"));
    let fresh = WriterCommit { seq: 1, time_ms: T0 + 1_000_000, ops: vec![Op::Set(id(2), "z".into(), Value::Int(9))] };
    let fresh = (WRITER, Arc::new(fresh), Cid::of(b"fresh"));
    let out = st.apply_batch("lib", &CREATOR, &mut control, &[fresh, late]).unwrap();
    assert!(matches!(out, BatchOutcome::NeedsRebuild), "{out:?}");
    assert_eq!(st.records("lib").unwrap(), records);
    assert_eq!(st.change_count("lib").unwrap(), count);
    assert_eq!(st.merge_meta("lib").unwrap(), meta);
    assert_eq!(control.encode(), before, "the caller's control is unchanged too");
}

#[test]
fn a_shadow_is_invisible_until_swapped() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let old = history(4, 600, 100, 4, T0);
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &old);
    let old_records = st.records("lib").unwrap();
    let count = st.change_count("lib").unwrap();

    // The rebuild: another history, control first as State::build does.
    let new = history(5, 600, 100, 4, T0);
    let generation = st.begin_shadow("lib").unwrap();
    assert_eq!(st.merge_meta("lib").unwrap().unwrap().building, Some(generation));
    let all: Vec<(WriterKey, &WriterCommit)> = new.iter().map(|(w, c, _)| (*w, &**c)).collect();
    let (ctl, _) = vork_core::merge::split_commits(&all);
    let mut shadow_control = Control::new(&CREATOR, ctl, None);
    for chunk in new.chunks(150) {
        st.apply_shadow_batch("lib", generation, &mut shadow_control, chunk).unwrap();
        assert_eq!(st.records("lib").unwrap(), old_records, "the shadow is not visible");
        assert_eq!(st.change_count("lib").unwrap(), count, "nor logged");
    }
    st.swap_in("lib", generation, &shadow_control, applied_points(&new)).unwrap();
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert_eq!((meta.generation, meta.building), (generation, None));
    assert_eq!(meta.applied, applied_points(&new));
    assert_eq!(meta.control, shadow_control.encode());
    while st.reconcile_view("lib", 7).unwrap() > 0 {}
    let want = built(&new);
    assert_eq!(st.records("lib").unwrap(), want);

    // Only the records that differ are logged.
    let old_map: BTreeMap<RecordId, &Record> = old_records.iter().map(|r| (r.id, r)).collect();
    let new_map: BTreeMap<RecordId, &Record> = want.iter().map(|r| (r.id, r)).collect();
    let ids: BTreeSet<RecordId> = old_map.keys().chain(new_map.keys()).copied().collect();
    let differ: Vec<RecordId> = ids.into_iter().filter(|i| old_map.get(i) != new_map.get(i)).collect();
    assert!(!differ.is_empty());
    let (_, logged) = st.changes_since("lib", count).unwrap();
    assert_eq!(logged, Some(differ));
    // The old generation is gone: the state walked is the new one alone.
    let mut n = 0;
    st.for_each_state("lib", |_, _| {
        n += 1;
        true
    })
    .unwrap();
    let state_entries = {
        let now = new.iter().map(|(_, c, _)| c.time_ms).max().unwrap() + 1;
        State::build(&CREATOR, &chains(&new), now).stamped().len()
    };
    assert_eq!(n, state_entries);
}

fn state_ids(st: &SlabStore, ns: &str) -> BTreeSet<RecordId> {
    let mut ids = BTreeSet::new();
    st.for_each_state(ns, |id, _| ids.insert(id) || true).unwrap();
    ids
}

#[test]
fn reconcile_is_bounded_and_does_not_rescan() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let old = history(8, 600, 300, 4, T0);
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &old);
    let old_state = state_ids(&st, "lib");
    let old_records = st.records("lib").unwrap();

    // The rebuild leaves out the last few commits: few records differ.
    let new = &old[..590];
    let generation = st.begin_shadow("lib").unwrap();
    let all: Vec<(WriterKey, &WriterCommit)> = new.iter().map(|(w, c, _)| (*w, &**c)).collect();
    let mut shadow_control = Control::new(&CREATOR, vork_core::merge::split_commits(&all).0, None);
    st.apply_shadow_batch("lib", generation, &mut shadow_control, new).unwrap();
    st.swap_in("lib", generation, &shadow_control, applied_points(new)).unwrap();
    let new_state = state_ids(&st, "lib");
    let compared: BTreeSet<RecordId> = new_state.iter().copied().chain(old_records.iter().map(|r| r.id)).collect();

    // Each call drops or compares at most `max` entries, and the walk
    // covers each entry once: old ones dropped, every id compared once.
    let mut total = 0;
    loop {
        let n = st.reconcile_view("lib", 7).unwrap();
        assert!(n <= 7, "a call did {n}");
        if n == 0 {
            break;
        }
        total += n;
    }
    assert_eq!(total, old_state.len() + compared.len(), "no entry is visited twice");
    assert_eq!(st.reconcile_view("lib", 7).unwrap(), 0, "done stays done");
    assert_eq!(st.records("lib").unwrap(), built(new));
}

#[test]
fn a_stray_shadow_is_dropped_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let commits = history(6, 100, 30, 3, T0);
    let generation = {
        let st = store(dir.path());
        let mut control = new_control();
        apply_all(&st, "lib", &mut control, &commits[..10]);
        let g = st.begin_shadow("lib").unwrap();
        let mut shadow = new_control();
        st.apply_shadow_batch("lib", g, &mut shadow, &commits).unwrap();
        g
        // A crash mid-build: never swapped in.
    };
    let st = store(dir.path());
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert_eq!(meta.building, None, "the build is forgotten");
    assert_eq!(st.records("lib").unwrap(), built(&commits[..10]));
    // A new build gets the same generation and starts empty: swapped in
    // with nothing applied, the library is empty.
    let g = st.begin_shadow("lib").unwrap();
    assert_eq!(g, generation);
    st.swap_in("lib", g, &new_control(), BTreeMap::new()).unwrap();
    while st.reconcile_view("lib", 1000).unwrap() > 0 {}
    assert_eq!(st.records("lib").unwrap(), Vec::<Record>::new());
}

/// The `STATE` key of a record: `ns ‖ 0x00 ‖ generation (u32 BE) ‖ id`.
fn state_key(ns: &str, generation: u32, id: &RecordId) -> Vec<u8> {
    [ns.as_bytes(), &[0], &generation.to_be_bytes(), id].concat()
}

#[test]
fn a_damaged_entry_is_reported_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let commits = history(7, 100, 20, 3, T0);
    let mut control = new_control();
    {
        let st = store(dir.path());
        apply_all(&st, "lib", &mut control, &commits);
    }
    // Junk in one STATE entry, written past the store.
    let victim = id(3);
    {
        let db = redb::Database::open(dir.path().join("index.redb")).unwrap();
        let w = db.begin_write().unwrap();
        {
            let mut t = w.open_table(redb::TableDefinition::<&[u8], &[u8]>::new("merge_state")).unwrap();
            t.insert(state_key("lib", 0, &victim).as_slice(), b"\xffjunk".as_slice()).unwrap();
        }
        w.commit().unwrap();
    }
    let st = store(dir.path());
    let (records, count, meta) = (st.records("lib").unwrap(), st.change_count("lib").unwrap(), st.merge_meta("lib").unwrap());
    let c = WriterCommit {
        seq: 1000,
        time_ms: T0 + 1_000_000,
        ops: vec![Op::Set(id(4), "a".into(), Value::Int(1)), Op::Set(victim, "a".into(), Value::Int(2))],
    };
    let out = st.apply_batch("lib", &CREATOR, &mut control, &[(CREATOR, Arc::new(c), Cid::of(b"c"))]).unwrap();
    assert!(matches!(out, BatchOutcome::Damaged { id } if id == victim), "{out:?}");
    assert_eq!(st.records("lib").unwrap(), records);
    assert_eq!(st.change_count("lib").unwrap(), count);
    assert_eq!(st.merge_meta("lib").unwrap(), meta);
}

#[test]
fn joined_leaves_update_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let c = WriterCommit { seq: 1, time_ms: T0 + 100, ops: vec![Op::Set(id(1), "a".into(), Value::Int(1)), Op::Set(id(2), "a".into(), Value::Int(2))] };
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &[(CREATOR, Arc::new(c), Cid::of(b"1"))]);
    let count = st.change_count("lib").unwrap();

    let entry = |time: u64, v: i64| {
        let s = (time, CREATOR, 9, 0);
        StampedRecord { fields: BTreeMap::from([("a".to_string(), (s, Some(Value::Int(v))))]), live: Some(s), ..Default::default() }
    };
    // Newer: the record changes and is logged.
    let after = st.join_state("lib", [(id(1), entry(T0 + 200, 10))].into_iter()).unwrap();
    assert_eq!(after, count + 1);
    assert_eq!(st.get_record("lib", &id(1)).unwrap().unwrap().attrs["a"], Value::Int(10));
    assert_eq!(st.changes_since("lib", count).unwrap(), (after, Some(vec![id(1)])));
    // Older: nothing changes.
    let again = st.join_state("lib", [(id(2), entry(T0 + 50, 20))].into_iter()).unwrap();
    assert_eq!(again, after);
    assert_eq!(st.get_record("lib", &id(2)).unwrap().unwrap().attrs["a"], Value::Int(2));
    // A record not there yet arrives.
    let third = st.join_state("lib", [(id(3), entry(T0 + 50, 30))].into_iter()).unwrap();
    assert_eq!(third, after + 1);
    assert_eq!(st.get_record("lib", &id(3)).unwrap().unwrap().attrs["a"], Value::Int(30));
}

#[test]
fn prune_drops_tombstones_no_writer_can_reach() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let ops = vec![Op::Set(id(1), "a".into(), Value::Int(1)), Op::Set(id(2), "a".into(), Value::Int(2))];
    let c1 = WriterCommit { seq: 1, time_ms: T0, ops };
    let c2 = WriterCommit { seq: 2, time_ms: T0 + 10, ops: vec![Op::Delete(id(1))] };
    let mut control = new_control();
    let commits = vec![(CREATOR, Arc::new(c1), Cid::of(b"1")), (CREATOR, Arc::new(c2), Cid::of(b"2"))];
    apply_all(&st, "lib", &mut control, &commits);
    // Applied only up to the first commit: the delete may still be overtaken.
    assert_eq!(st.prune_state("lib", &[(CREATOR, 1, T0)]).unwrap(), 0);
    assert_eq!(st.prune_state("lib", &[(CREATOR, 2, T0 + 10)]).unwrap(), 1);
    let mut ids = Vec::new();
    st.for_each_state("lib", |id, _| {
        ids.push(id);
        true
    })
    .unwrap();
    assert_eq!(ids, vec![id(2)]);
    assert_eq!(st.records("lib").unwrap().len(), 1);
}

/// Review I1: a prune that finds nothing to prune doesn't hold the store's
/// only writer (it did, decoding the whole state, at every checkpoint).
#[test]
fn a_prune_with_nothing_to_prune_takes_no_write_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let ops = (0..1_000).map(|n| Op::Set(id(n), "a".into(), Value::Int(n as i64))).collect();
    let c1 = WriterCommit { seq: 1, time_ms: T0, ops };
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &[(CREATOR, Arc::new(c1), Cid::of(b"1"))]);
    let before = st.write_transactions();
    assert_eq!(st.prune_state("lib", &[(CREATOR, 1, T0)]).unwrap(), 0);
    assert_eq!(st.write_transactions(), before, "no write transaction");
}

/// Review I1: a prune of many tombstones deletes them in bounded write
/// transactions (`BATCH_OPS` entries at most each), with the same result.
#[test]
fn a_prune_deletes_in_bounded_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let gone = 2 * BATCH_OPS as u64 + 5;
    let kept = 10;
    let c1 = WriterCommit { seq: 1, time_ms: T0, ops: (0..gone + kept).map(|n| Op::Set(id(n), "a".into(), Value::Int(n as i64))).collect() };
    let c2 = WriterCommit { seq: 2, time_ms: T0 + 10, ops: (0..gone).map(|n| Op::Delete(id(n))).collect() };
    let mut control = new_control();
    let commits = vec![(CREATOR, Arc::new(c1), Cid::of(b"1")), (CREATOR, Arc::new(c2), Cid::of(b"2"))];
    apply_all(&st, "lib", &mut control, &commits);
    let before = st.write_transactions();
    assert_eq!(st.prune_state("lib", &[(CREATOR, 2, T0 + 10)]).unwrap(), gone as usize);
    let writes = st.write_transactions() - before;
    assert!(writes >= gone.div_ceil(BATCH_OPS as u64), "{gone} entries pruned in {writes} write transaction(s)");
    let ids = state_ids(&st, "lib");
    assert_eq!(ids, (gone..gone + kept).map(id).collect::<BTreeSet<_>>());
    assert_eq!(st.records("lib").unwrap().len(), kept as usize);
    assert_eq!(st.prune_state("lib", &[(CREATOR, 2, T0 + 10)]).unwrap(), 0, "nothing left to prune");
}

/// A lazily held library's view keeps records whose state isn't held here;
/// a swap for it leaves them, and only drops the old generation.
#[test]
fn a_lazy_swap_keeps_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let c = WriterCommit { seq: 1, time_ms: T0, ops: vec![Op::Set(id(1), "a".into(), Value::Int(1)), Op::Set(id(2), "a".into(), Value::Int(2))] };
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &[(CREATOR, Arc::new(c), Cid::of(b"1"))]);
    let held = st.state_record("lib", &id(1)).unwrap().expect("an entry");
    assert_eq!(held.visible(id(1)).unwrap().attrs["a"], Value::Int(1));
    assert_eq!(st.state_record("lib", &id(9)).unwrap(), None);

    // The new generation holds record 1 only (its leaf alone is here).
    let generation = st.begin_shadow("lib").unwrap();
    st.join_into_shadow("lib", generation, [(id(1), held)].into_iter()).unwrap();
    st.swap_in_keeping_view("lib", generation, &control, BTreeMap::new()).unwrap();
    while st.reconcile_view("lib", 1).unwrap() > 0 {}
    assert_eq!(st.records("lib").unwrap().len(), 2, "the view keeps record 2");
    assert_eq!(state_ids(&st, "lib"), BTreeSet::from([id(1)]), "the old generation is gone");
    assert_eq!(st.state_record("lib", &id(2)).unwrap(), None);
}

/// Whether a library's state was built from every chain's start is kept
/// across restarts (a lazily held library may checkpoint only such a state).
#[test]
fn from_start_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let commits = history(9, 20, 10, 3, T0);
    {
        let st = store(dir.path());
        let mut control = new_control();
        apply_all(&st, "lib", &mut control, &commits);
        assert!(!st.merge_meta("lib").unwrap().unwrap().from_start);
        st.set_from_start("lib", true).unwrap();
        st.set_needs_history("lib", true).unwrap();
    }
    let st = store(dir.path());
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert!(meta.from_start && meta.needs_history);
    assert_eq!(meta.applied, applied_points(&commits), "the rest of the meta is intact");
    st.set_from_start("lib", false).unwrap();
    assert!(!st.merge_meta("lib").unwrap().unwrap().from_start);
}

/// A lazily held library's replay of its chains is noted, and the note is
/// kept across restarts: it isn't replayed again on every start.
#[test]
fn replayed_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let commits = history(9, 20, 10, 3, T0);
    {
        let st = store(dir.path());
        let mut control = new_control();
        apply_all(&st, "lib", &mut control, &commits);
        assert!(!st.merge_meta("lib").unwrap().unwrap().replayed);
        st.set_replayed("lib", true).unwrap();
    }
    let st = store(dir.path());
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert!(meta.replayed && !meta.from_start);
    assert_eq!(meta.applied, applied_points(&commits), "the rest of the meta is intact");
    st.set_replayed("lib", false).unwrap();
    assert!(!st.merge_meta("lib").unwrap().unwrap().replayed);
}

/// Each writer's last accepted commit time, kept beside the applied points
/// (this node's own; checkpoints don't carry it).
#[test]
fn accepted_times_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let commits = history(9, 20, 10, 3, T0);
    let accepted: BTreeMap<WriterKey, (u64, u64)> = BTreeMap::from([(WRITER, (7, T0 + 5))]);
    {
        let st = store(dir.path());
        let mut control = new_control();
        apply_all(&st, "lib", &mut control, &commits);
        assert!(st.merge_meta("lib").unwrap().unwrap().accepted.is_empty());
        st.set_accepted("lib", accepted.clone()).unwrap();
    }
    let st = store(dir.path());
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert_eq!(meta.accepted, accepted);
    assert_eq!(meta.applied, applied_points(&commits), "the rest of the meta is intact");
    st.set_accepted("lib", BTreeMap::new()).unwrap();
    assert!(st.merge_meta("lib").unwrap().unwrap().accepted.is_empty());
}

/// The records whose view differs between two record lists, by id.
fn differing(old: &[Record], new: &[Record]) -> Vec<RecordId> {
    let old_map: BTreeMap<RecordId, &Record> = old.iter().map(|r| (r.id, r)).collect();
    let new_map: BTreeMap<RecordId, &Record> = new.iter().map(|r| (r.id, r)).collect();
    let ids: BTreeSet<RecordId> = old_map.keys().chain(new_map.keys()).copied().collect();
    ids.into_iter().filter(|i| old_map.get(i) != new_map.get(i)).collect()
}

/// The upgrade (ADR-0042 §8): a store from before the merge state holds
/// only the view (`RECORDS`). Its state is built aside from the local
/// checkpoint's entries and the commits since, and swapped in with the
/// meta a rebuild sets (applied points, last accepted times, whether it is
/// from the start) in one transaction. The view then changes only where the
/// commits since changed it.
#[test]
fn upgrade_builds_from_a_checkpoint_and_commits() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let all = history(10, 650, 120, 4, T0);
    let (upto, since) = all.split_at(all.len() - 50);
    // The checkpoint: the state as of `upto` (its control operations are all
    // before the 50 commits since).
    let now = upto.iter().map(|(_, c, _)| c.time_ms).max().unwrap() + 1;
    let checkpoint = State::build(&CREATOR, &chains(upto), now);
    st.replace_namespace("lib", &checkpoint.records()).unwrap();
    assert_eq!(st.merge_meta("lib").unwrap(), None, "no merge state yet");
    let count = st.change_count("lib").unwrap();

    let generation = st.begin_shadow("lib").unwrap();
    for part in checkpoint.stamped().chunks(100) {
        st.join_into_shadow("lib", generation, part.iter().cloned()).unwrap();
    }
    let mut control = Control::new(&CREATOR, checkpoint.control().to_vec(), checkpoint.high());
    for chunk in since.chunks(7) {
        st.apply_shadow_batch("lib", generation, &mut control, chunk).unwrap();
    }
    assert_eq!(st.records("lib").unwrap(), checkpoint.records(), "the shadow is not visible");
    let accepted = BTreeMap::from([(WRITER, (3, T0 + 1))]);
    let swap = vork_store::Swap { applied: applied_points(&all), accepted: accepted.clone(), from_start: true, replayed: false, keep_view: false, needs_history: false, refresh_held: false, whole: true };
    st.swap_in_as("lib", generation, &control, swap).unwrap();
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert_eq!((meta.generation, meta.building), (generation, None));
    assert_eq!(meta.applied, applied_points(&all));
    assert_eq!(meta.accepted, accepted, "the accepted times go in with the swap");
    assert!(meta.from_start && !meta.replayed && !meta.needs_history);
    while st.reconcile_view("lib", 1000).unwrap() > 0 {}
    let want = built(&all);
    assert_eq!(st.records("lib").unwrap(), want);

    // Only records the 50 commits changed are logged.
    let touched: BTreeSet<RecordId> = since
        .iter()
        .flat_map(|(_, c, _)| c.ops.iter())
        .filter_map(|op| match op {
            Op::Set(id, ..) | Op::Unset(id, _) | Op::Blocks(id, _) | Op::Delete(id) => Some(*id),
            _ => None,
        })
        .collect();
    let differ = differing(&checkpoint.records(), &want);
    assert!(!differ.is_empty());
    assert!(differ.iter().all(|id| touched.contains(id)));
    let (_, logged) = st.changes_since("lib", count).unwrap();
    assert_eq!(logged, Some(differ));
}

/// A rebuild that needs history not held here leaves the library as it is:
/// marking it changes neither its view nor its generation.
#[test]
fn rebuild_with_missing_history_keeps_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let commits = history(11, 300, 60, 4, T0);
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &commits);
    let (records, count, generation) = (st.records("lib").unwrap(), st.change_count("lib").unwrap(), st.merge_meta("lib").unwrap().unwrap().generation);
    st.set_needs_history("lib", true).unwrap();
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert!(meta.needs_history);
    assert_eq!((meta.generation, meta.building), (generation, None));
    assert_eq!(st.records("lib").unwrap(), records);
    assert_eq!(st.change_count("lib").unwrap(), count);
    // A swap ends the wait: the build it swaps in is the answer.
    let g = st.begin_shadow("lib").unwrap();
    let all: Vec<(WriterKey, &WriterCommit)> = commits.iter().map(|(w, c, _)| (*w, &**c)).collect();
    let mut shadow = Control::new(&CREATOR, vork_core::merge::split_commits(&all).0, None);
    st.apply_shadow_batch("lib", g, &mut shadow, &commits).unwrap();
    st.swap_in_as("lib", g, &shadow, vork_store::Swap { applied: applied_points(&commits), ..Default::default() }).unwrap();
    assert!(!st.merge_meta("lib").unwrap().unwrap().needs_history);
}

/// Repair (ADR-0042, "Repair"): junk in one `STATE` entry; the library is
/// built aside from its chains and swapped in, and the junk is gone.
#[test]
fn repair_rebuilds_a_damaged_library() {
    let dir = tempfile::tempdir().unwrap();
    let commits = history(12, 400, 40, 4, T0);
    let victim = {
        let st = store(dir.path());
        let mut control = new_control();
        apply_all(&st, "lib", &mut control, &commits);
        st.records("lib").unwrap()[3].id
    };
    {
        let db = redb::Database::open(dir.path().join("index.redb")).unwrap();
        let w = db.begin_write().unwrap();
        {
            let mut t = w.open_table(redb::TableDefinition::<&[u8], &[u8]>::new("merge_state")).unwrap();
            t.insert(state_key("lib", 0, &victim).as_slice(), b"\xffjunk".as_slice()).unwrap();
        }
        w.commit().unwrap();
    }
    let st = store(dir.path());
    assert!(st.state_record("lib", &victim).is_err(), "the entry is damaged");

    let g = st.begin_shadow("lib").unwrap();
    let all: Vec<(WriterKey, &WriterCommit)> = commits.iter().map(|(w, c, _)| (*w, &**c)).collect();
    let mut control = Control::new(&CREATOR, vork_core::merge::split_commits(&all).0, None);
    for chunk in commits.chunks(50) {
        st.apply_shadow_batch("lib", g, &mut control, chunk).unwrap();
    }
    st.swap_in_as("lib", g, &control, vork_store::Swap { applied: applied_points(&commits), replayed: true, ..Default::default() }).unwrap();
    while st.reconcile_view("lib", 1000).unwrap() > 0 {}
    assert_eq!(st.records("lib").unwrap(), built(&commits));
    assert!(st.state_record("lib", &victim).unwrap().is_some(), "the junk is gone");
    let mut n = 0;
    st.for_each_state("lib", |_, _| {
        n += 1;
        true
    })
    .unwrap();
    let now = commits.iter().map(|(_, c, _)| c.time_ms).max().unwrap() + 1;
    assert_eq!(n, State::build(&CREATOR, &chains(&commits), now).stamped().len(), "only the new generation is left");
    assert!(st.merge_meta("lib").unwrap().unwrap().replayed);
}

/// A shadow batch stops at its deadline (ADR-0042 §14) after one commit at
/// least, and what's sent again goes on from there: the same state.
#[test]
fn a_shadow_batch_stops_at_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let commits = history(13, 300, 60, 4, T0);
    let all: Vec<(WriterKey, &WriterCommit)> = commits.iter().map(|(w, c, _)| (*w, &**c)).collect();
    let g = st.begin_shadow("lib").unwrap();
    let mut control = Control::new(&CREATOR, vork_core::merge::split_commits(&all).0, None);
    let mut rest = &commits[..];
    let mut calls = 0;
    while !rest.is_empty() {
        // A deadline already past: one commit a call.
        let n = st.apply_shadow_until("lib", g, &mut control, rest, Some(std::time::Instant::now())).unwrap();
        assert_eq!(n, 1);
        rest = &rest[n..];
        calls += 1;
    }
    assert_eq!(calls, commits.len());
    st.swap_in_as("lib", g, &control, vork_store::Swap { applied: applied_points(&commits), ..Default::default() }).unwrap();
    while st.reconcile_view("lib", 1000).unwrap() > 0 {}
    assert_eq!(st.records("lib").unwrap(), built(&commits));
}

/// Chunks in memory, for a checkpoint's tree.
#[derive(Default)]
struct Mem(BTreeMap<Cid, Vec<u8>>);

impl vork_core::manifest::Store for Mem {
    type Error = std::convert::Infallible;
    fn put(&mut self, cid: Cid, ct: Vec<u8>) -> Result<(), Self::Error> {
        self.0.insert(cid, ct);
        Ok(())
    }
    fn get(&self, cid: &Cid) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(self.0.get(cid).cloned())
    }
}

/// ADR-0042 §6: a checkpoint streamed from `STATE` (after `prune_state`
/// with the frontier's reach) is the one `Checkpoint::save` makes from the
/// whole `State` for the same history, byte for byte, tree and all.
#[test]
fn checkpoint_from_state_matches_the_old_one() {
    use vork_core::checkpoint::{state_secret, Checkpoint, Frontier};
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let commits = history(14, 1_500, 200, 5, T0);
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &commits);
    let frontier: Vec<Frontier> =
        applied_points(&commits).into_iter().map(|(writer, (seq, time_ms, commit))| Frontier { writer, seq, time_ms, commit }).collect();
    let reach: Vec<(WriterKey, u64, u64)> = frontier.iter().map(|f| (f.writer, f.seq, f.time_ms)).collect();
    let secret = state_secret(&[9; 32]);

    let now = commits.iter().map(|(_, c, _)| c.time_ms).max().unwrap() + 1;
    let mut old_chunks = Mem::default();
    let old = Checkpoint::save(&mut old_chunks, &secret, &State::build(&CREATOR, &chains(&commits), now), frontier.clone()).unwrap();

    let pruned = st.prune_state("lib", &reach).unwrap();
    assert!(pruned > 0, "the history leaves tombstones to prune");
    let mut chunks = Mem::default();
    let stored = Control::decode(&CREATOR, &st.merge_meta("lib").unwrap().unwrap().control).unwrap();
    let made = st.stream_state("lib", |entries| Checkpoint::save_streamed(&mut chunks, &secret, &stored, frontier, entries)).unwrap().unwrap();
    assert!(old.state.is_some());
    assert!(made.encode() == old.encode(), "the checkpoint differs from the whole state's");
    assert!(chunks.0 == old_chunks.0, "the trees differ");
}

/// A stream stops at an entry that won't decode, and says which.
#[test]
fn a_damaged_entry_stops_the_stream() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let commits = history(15, 100, 20, 3, T0);
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &commits);
    let victim = st.records("lib").unwrap()[2].id;
    st.damage_state_entry("lib", &victim).unwrap();
    let mut seen = 0;
    let out = st.stream_state("lib", |entries| entries.for_each(|_| seen += 1));
    assert!(matches!(out, Err(vork_store::StoreError::Damaged { id, .. }) if id == victim), "{out:?}");
    assert!(seen < st.records("lib").unwrap().len());
}

/// ADR-0042 §13: a leaf fetched late (older than a commit applied since)
/// joins field by field: the commit's fields stay, the leaf's others come.
#[test]
fn late_leaves_join_without_losing_newer_fields() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let c = WriterCommit { seq: 1, time_ms: T0 + 200, ops: vec![Op::Set(id(1), "a".into(), Value::Int(1))] };
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &[(CREATOR, Arc::new(c), Cid::of(b"1"))]);
    let old = (T0 + 100, CREATOR, 9, 0);
    let leaf = StampedRecord {
        fields: BTreeMap::from([("a".to_string(), (old, Some(Value::Int(0)))), ("b".to_string(), (old, Some(Value::Int(2))))]),
        live: Some(old),
        ..Default::default()
    };
    st.join_state("lib", [(id(1), leaf)].into_iter()).unwrap();
    let r = st.get_record("lib", &id(1)).unwrap().unwrap();
    assert_eq!(r.attrs["a"], Value::Int(1), "the commit's field stays");
    assert_eq!(r.attrs["b"], Value::Int(2), "the leaf's other field comes");
    assert_eq!(st.state_record("lib", &id(1)).unwrap().unwrap().fields["a"].0 .0, T0 + 200);
}

/// A lazily held library's state set to a newer checkpoint's point: its
/// control part and applied points, in one transaction, nothing else.
#[test]
fn a_merge_point_is_set_with_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let commits = history(16, 50, 10, 3, T0);
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &commits[..20]);
    let (records, generation) = (st.records("lib").unwrap(), st.merge_meta("lib").unwrap().unwrap().generation);
    let all: Vec<(WriterKey, &WriterCommit)> = commits.iter().map(|(w, c, _)| (*w, &**c)).collect();
    let newer = Control::new(&CREATOR, vork_core::merge::split_commits(&all).0, None);
    let accepted = BTreeMap::from([(WRITER, (1, T0))]);
    st.set_merge_point("lib", &newer, applied_points(&commits), accepted.clone()).unwrap();
    let meta = st.merge_meta("lib").unwrap().unwrap();
    assert_eq!(meta.control, newer.encode());
    assert_eq!(meta.applied, applied_points(&commits));
    assert_eq!(meta.accepted, accepted);
    assert_eq!(meta.generation, generation);
    assert_eq!(st.records("lib").unwrap(), records);
}

/// A lazily held library's swap from a checkpoint's leaves held here
/// (`refresh_held`): the records whose state is held are brought in line,
/// the others' view (leaves not held) is kept.
#[test]
fn a_lazy_swap_brings_held_records_in_line() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let c = WriterCommit { seq: 1, time_ms: T0, ops: vec![Op::Set(id(1), "a".into(), Value::Int(1)), Op::Set(id(2), "a".into(), Value::Int(2))] };
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &[(CREATOR, Arc::new(c), Cid::of(b"1"))]);
    let count = st.change_count("lib").unwrap();
    let newer = (T0 + 50, CREATOR, 2, 0);
    let leaf = StampedRecord { fields: BTreeMap::from([("a".to_string(), (newer, Some(Value::Int(10))))]), live: Some(newer), ..Default::default() };
    let generation = st.begin_shadow("lib").unwrap();
    st.join_into_shadow("lib", generation, [(id(1), leaf), (id(3), StampedRecord { live: Some(newer), ..Default::default() })].into_iter()).unwrap();
    let swap = vork_store::Swap { keep_view: true, refresh_held: true, ..Default::default() };
    st.swap_in_as("lib", generation, &control, swap).unwrap();
    while st.reconcile_view("lib", 1).unwrap() > 0 {}
    assert_eq!(st.get_record("lib", &id(1)).unwrap().unwrap().attrs["a"], Value::Int(10), "a held record is in line");
    assert!(st.get_record("lib", &id(3)).unwrap().is_some(), "a held record new to the view comes");
    assert_eq!(st.get_record("lib", &id(2)).unwrap().unwrap().attrs["a"], Value::Int(2), "one not held keeps its view");
    let (_, logged) = st.changes_since("lib", count).unwrap();
    assert_eq!(logged, Some(vec![id(1), id(3)]));
}

/// A lazily held library's view within a held leaf's span (its first to
/// its last ID) shows only what the state has: a record the leaf lacks
/// (deleted and pruned) goes; one outside every span stays.
#[test]
fn the_view_without_state_goes_within_held_spans() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let ops = (1..=5).map(|n| Op::Set(id(n), "a".into(), Value::Int(n as i64))).collect();
    let mut control = new_control();
    apply_all(&st, "lib", &mut control, &[(CREATOR, Arc::new(WriterCommit { seq: 1, time_ms: T0, ops }), Cid::of(b"1"))]);
    // A new generation holding records 1 and 3 only, the view kept.
    let held: Vec<(RecordId, StampedRecord)> = [1, 3].iter().map(|n| (id(*n), st.state_record("lib", &id(*n)).unwrap().unwrap())).collect();
    let generation = st.begin_shadow("lib").unwrap();
    st.join_into_shadow("lib", generation, held.into_iter()).unwrap();
    st.swap_in_as("lib", generation, &control, vork_store::Swap { keep_view: true, refresh_held: true, ..Default::default() }).unwrap();
    while st.reconcile_view("lib", 1000).unwrap() > 0 {}
    assert_eq!(st.records("lib").unwrap().len(), 5, "the view is kept");
    let count = st.change_count("lib").unwrap();
    let after = st.drop_view_without_state("lib", &[(id(1), id(3))]).unwrap();
    let ids: Vec<RecordId> = st.records("lib").unwrap().iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![id(1), id(3), id(4), id(5)], "record 2 is gone, 4 and 5 (outside) stay");
    assert_eq!(st.changes_since("lib", count).unwrap(), (after, Some(vec![id(2)])));
}

#[test]
fn needs_history_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    st.set_needs_history("lib", true).unwrap();
    assert!(st.merge_meta("lib").unwrap().unwrap().needs_history);
    st.set_needs_history("lib", false).unwrap();
    assert!(!st.merge_meta("lib").unwrap().unwrap().needs_history);
    assert_eq!(st.merge_meta("other").unwrap(), None);
}

/// Peak resident memory (Linux `VmHWM`), in bytes.
fn peak_rss() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = s.lines().find(|l| l.starts_with("VmHWM:"))?;
    Some(line.split_whitespace().nth(1)?.parse::<u64>().ok()? * 1024)
}

#[test]
#[ignore = "slow: run by hand (ADR-0042, Task 7)"]
fn memory_stays_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let st = store(dir.path());
    let mut control = new_control();
    // 300 000 operations over 100 000 records, generated and applied a
    // batch at a time so the test itself holds no more than one.
    let per_commit = 30;
    let total_commits = 300_000 / per_commit;
    let mut seq = 0;
    for start in (0..total_commits).step_by(BATCH_COMMITS / 4) {
        let batch: Vec<Commit> = (start..(start + BATCH_COMMITS / 4).min(total_commits))
            .map(|i| {
                seq += 1;
                let ops = (0..per_commit as u64)
                    .map(|j| Op::Set(id((i as u64 * per_commit as u64 + j) % 100_000), format!("k{}", j % 20), Value::Str("v".repeat(40))))
                    .collect();
                let c = WriterCommit { seq, time_ms: T0 + i as u64, ops };
                (CREATOR, Arc::new(c), Cid::of(&seq.to_be_bytes()))
            })
            .collect();
        apply_all(&st, "big", &mut control, &batch);
    }
    assert_eq!(st.record_count("big").unwrap(), 100_000);
    if let Some(peak) = peak_rss() {
        assert!(peak < 300 << 20, "peak resident memory {} MB", peak >> 20);
    }
}
